//! Module definition, directives and the status handler.
//!
//! This replaces `src/ngx_http_vts_module.c`. Everything here has an
//! equivalent in ngx-rust, so the C file it stands in for held no logic that
//! needed C - only the boilerplate of declaring a module, which ngx-rust's
//! `HttpModule` trait fills in.
//!
//! Moving the status handler over also removes an awkward FFI hop. The C
//! handler called back into Rust for the body, and the Rust side had to keep
//! the string alive across the return by parking a `CString` in a static
//! `Mutex` for the C code to read. Generating the body on the Rust side of the
//! handler makes that unnecessary.
//!
//! The log-phase handler that feeds the counters lives in
//! `src/log_handler.rs`; it reads `r->upstream_states` and the cache fields
//! off the raw request struct, which leaves the addon with no C sources at
//! all.

use core::ffi::{c_char, c_void};
use core::ptr::{self, NonNull};

use ngx::core::Status;
use ngx::ffi::{
    ngx_command_t, ngx_conf_t, ngx_cycle_t, ngx_http_module_t, ngx_http_request_t, ngx_int_t,
    ngx_module_t, ngx_parse_size, ngx_shared_memory_add, ngx_shm_zone_t, ngx_str_t, NGX_CONF_1MORE,
    NGX_CONF_FLAG, NGX_CONF_NOARGS, NGX_CONF_TAKE2, NGX_HTTP_LOC_CONF, NGX_HTTP_LOC_CONF_OFFSET,
    NGX_HTTP_MAIN_CONF, NGX_HTTP_MAIN_CONF_OFFSET, NGX_HTTP_MODULE, NGX_HTTP_SRV_CONF,
    NGX_LOG_EMERG, NGX_LOG_WARN,
};
use ngx::http::{
    self, HttpModule, HttpModuleConfExt, HttpModuleLocationConf, HttpModuleMainConf,
    NgxHttpCoreModule,
};
use ngx::{http_request_handler, ngx_conf_log_error, ngx_string};

use crate::prometheus::generate_vts_status_content;
use crate::shm::SharedZone;
use crate::status_codes::MeasureStatusCodes;

unsafe extern "C" {
    fn vts_init_shm_zone(shm_zone: *mut ngx_shm_zone_t, data: *mut c_void) -> ngx_int_t;
}

pub(crate) struct Module;

/// The smallest zone worth accepting. A zone this size is 16 slab pages where
/// a page is 4k and only 16 where it is 64k, so the floor is stated in bytes
/// rather than pages deliberately: it is a guard against a typo, not a
/// guarantee that the zone will hold a given number of nodes.
const MIN_ZONE_BYTES: isize = 1024 * 1024;

/// `http`-level configuration.
#[derive(Debug, Default)]
pub struct MainConf {
    /// The codes `vts_measure_status_codes` asked for.
    pub measure_status_codes: MeasureStatusCodes,
    /// The zone `vts_zone` added to this cycle, if any.
    pub shm_zone: Option<NonNull<ngx_shm_zone_t>>,
}

unsafe impl HttpModuleMainConf for Module {
    type MainConf = MainConf;
}

/// The codes `vts_measure_status_codes` asked for, `Off` when the http
/// block did not set it.
pub(crate) fn measure_status_codes(o: &impl HttpModuleConfExt) -> &'static MeasureStatusCodes {
    static OFF: MeasureStatusCodes = MeasureStatusCodes::Off;
    Module::main_conf(o).map_or(&OFF, |mcf| &mcf.measure_status_codes)
}

/// The zone the configuration of `r` names, `None` without a `vts_zone`.
///
/// Takes a request rather than any `HttpModuleConfExt`: while the
/// configuration is still being read, the zone holds no counters yet.
pub(crate) fn shared_zone(r: &ngx_http_request_t) -> Option<SharedZone<'_>> {
    let zone = Module::main_conf(r)?.shm_zone?;
    // SAFETY: nginx serves requests only after `vts_init_shm_zone` has
    // succeeded for every zone of the cycle, and the cycle, with its zones,
    // outlives the request.
    unsafe { SharedZone::from_shm_zone(zone.as_ref()) }
}

/// The zone the configuration of `cycle` names, `None` without a `vts_zone`.
///
/// # Safety
///
/// `cycle` must be the one that a worker runs on: its zones are initialized.
pub(crate) unsafe fn shared_zone_of_cycle(cycle: &ngx_cycle_t) -> Option<SharedZone<'_>> {
    let zone = Module::main_conf(cycle)?.shm_zone?;
    // SAFETY: as in `shared_zone`; the zones live as long as the cycle.
    unsafe { SharedZone::from_shm_zone(zone.as_ref()) }
}

impl HttpModule for Module {
    fn module() -> &'static ngx_module_t {
        // SAFETY: nginx only writes this static during initialization.
        unsafe { &*ptr::addr_of!(ngx_http_vts_module) }
    }

    /// Registers the log-phase handler.
    unsafe extern "C" fn postconfiguration(cf: *mut ngx_conf_t) -> ngx_int_t {
        // SAFETY: nginx passes a valid `cf` to postconfiguration.
        match unsafe { cf.as_mut() } {
            Some(cf) => crate::init_module(cf),
            None => Status::NGX_ERROR.into(),
        }
    }
}

static mut NGX_HTTP_VTS_COMMANDS: [ngx_command_t; 5] = [
    ngx_command_t {
        name: ngx_string!("vts_zone"),
        type_: NGX_HTTP_MAIN_CONF | NGX_CONF_TAKE2,
        set: Some(vts_zone_directive),
        conf: NGX_HTTP_MAIN_CONF_OFFSET,
        offset: 0,
        post: ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("vts_status"),
        type_: NGX_HTTP_LOC_CONF | NGX_CONF_NOARGS,
        set: Some(vts_status_directive),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("vts_upstream_stats"),
        type_: NGX_HTTP_MAIN_CONF | NGX_HTTP_SRV_CONF | NGX_HTTP_LOC_CONF | NGX_CONF_FLAG,
        set: Some(vts_upstream_stats_directive),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("vts_measure_status_codes"),
        type_: NGX_HTTP_MAIN_CONF | NGX_CONF_1MORE,
        set: Some(vts_measure_status_codes_directive),
        conf: NGX_HTTP_MAIN_CONF_OFFSET,
        offset: 0,
        post: ptr::null_mut(),
    },
    ngx_command_t::empty(),
];

static NGX_HTTP_VTS_MODULE_CTX: ngx_http_module_t = ngx_http_module_t {
    preconfiguration: None,
    postconfiguration: Some(Module::postconfiguration),
    create_main_conf: Some(Module::create_main_conf),
    init_main_conf: None,
    create_srv_conf: None,
    merge_srv_conf: None,
    create_loc_conf: None,
    merge_loc_conf: None,
};

/// The module itself.
///
/// nginx's generated `ngx_modules.c` looks this up by name, so the mangling
/// has to be off.
#[used]
#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
pub static mut ngx_http_vts_module: ngx_module_t = ngx_module_t {
    ctx: &raw const NGX_HTTP_VTS_MODULE_CTX as _,
    commands: unsafe { &raw mut NGX_HTTP_VTS_COMMANDS[0] },
    type_: NGX_HTTP_MODULE,
    init_process: Some(init_process),
    ..ngx_module_t::default()
};

/// Prepares the zone in a process of a new cycle.
///
/// The status codes are left until now because a reload can still fail after
/// the zones are initialized. nginx then goes on with the old configuration.
///
/// # Safety
///
/// For nginx to call, as `init_process` of the module.
unsafe extern "C" fn init_process(cycle: *mut ngx_cycle_t) -> ngx_int_t {
    // SAFETY: nginx passes a valid cycle.
    let (cycle, zone) = unsafe {
        let cycle = &*cycle;
        (cycle, shared_zone_of_cycle(cycle))
    };

    if let Some(zone) = zone {
        zone.clear_outdated_status_codes(measure_status_codes(cycle));
        crate::expire::start();
    }

    Status::NGX_OK.into()
}

const PROMETHEUS_CONTENT_TYPE: ngx_str_t = ngx_string!("text/plain; version=0.0.4; charset=utf-8");

http_request_handler!(
    ngx_http_vts_status_handler,
    |request: &mut http::Request| {
        let raw = request.as_ref();

        if raw.method & (ngx::ffi::NGX_HTTP_GET | ngx::ffi::NGX_HTTP_HEAD) == 0 {
            return Status(ngx::ffi::NGX_HTTP_NOT_ALLOWED);
        }

        // The log-phase handler looks for this context and skips the request, so
        // that scraping /status does not inflate the zone that serves it.
        request.set_module_ctx(ngx_http_vts_status_handler as *mut c_void, Module::module());

        let rc = request.discard_request_body();
        if rc != Status::NGX_OK {
            return rc;
        }

        let peer_states = crate::peers::collect(request);
        let cache_sizes = crate::caches::collect();
        let body = generate_vts_status_content(
            shared_zone(request.as_ref()),
            &peer_states,
            &cache_sizes,
            measure_status_codes(request),
        );

        let Some(mut buf) = request.pool().create_buffer_from_str(&body) else {
            return http::HTTPStatus::INTERNAL_SERVER_ERROR.into();
        };

        request.set_status(http::HTTPStatus::OK);
        request.set_content_length_n(buf.len());

        // No accessor for these, so they are set on the raw struct.
        let raw = request.as_mut();
        raw.headers_out.content_type = PROMETHEUS_CONTENT_TYPE;
        raw.headers_out.content_type_len = PROMETHEUS_CONTENT_TYPE.len;
        raw.headers_out.content_type_lowcase = ptr::null_mut();

        use ngx::core::Buffer;
        buf.set_last_buf(request.is_main());
        buf.set_last_in_chain(true);

        let rc = request.send_header();
        if rc == Status::NGX_ERROR || rc > Status::NGX_OK || request.header_only() {
            return rc;
        }

        let mut out = ngx::ffi::ngx_chain_t {
            buf: buf.as_ngx_buf_mut(),
            next: ptr::null_mut(),
        };
        request.output_filter(&mut out)
    }
);

/// `vts_zone <name> <size>`
extern "C" fn vts_zone_directive(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: configuration handlers always receive a valid `cf`.
    let cf = unsafe { cf.as_mut().unwrap() };

    let Some(mcf) = Module::main_conf_mut(cf) else {
        return ngx::core::NGX_CONF_ERROR;
    };
    if mcf.shm_zone.is_some() {
        return c"is duplicate".as_ptr().cast_mut();
    }

    // SAFETY: NGX_CONF_TAKE2 guarantees three elements, allocated from the
    // configuration pool.
    debug_assert!(!cf.args.is_null() && unsafe { (*cf.args).nelts >= 3 });
    let args = unsafe { (*cf.args).as_slice_mut() };

    let mut name: ngx_str_t = args[1];
    if name.is_empty() {
        ngx_conf_log_error!(NGX_LOG_EMERG, cf, "invalid zone name \"{}\"", name);
        return ngx::core::NGX_CONF_ERROR;
    }

    let size = unsafe { ngx_parse_size(&raw mut args[2]) };

    if size == -1 {
        ngx_conf_log_error!(
            NGX_LOG_EMERG,
            cf,
            "invalid size of vts_zone \"{}\"",
            args[2]
        );
        return ngx::core::NGX_CONF_ERROR;
    }

    if size < MIN_ZONE_BYTES {
        ngx_conf_log_error!(
            NGX_LOG_EMERG,
            cf,
            "vts_zone \"{}\" is too small, minimum 1m",
            args[1]
        );
        return ngx::core::NGX_CONF_ERROR;
    }

    // SAFETY: `cf` and `name` are valid; `name` points into the configuration
    // pool and so outlives the cycle.
    let shm_zone = unsafe {
        ngx_shared_memory_add(
            cf,
            &raw mut name,
            size as usize,
            (&raw mut ngx_http_vts_module).cast::<c_void>(),
        )
    };

    let Some(shm_zone) = (unsafe { shm_zone.as_mut() }) else {
        return ngx::core::NGX_CONF_ERROR;
    };

    shm_zone.init = Some(vts_init_shm_zone);
    mcf.shm_zone = Some(NonNull::from(shm_zone));

    ngx::core::NGX_CONF_OK
}

/// `vts_status`
extern "C" fn vts_status_directive(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: configuration handlers always receive a valid `cf`.
    let cf = unsafe { cf.as_mut().unwrap() };

    let Some(clcf) = NgxHttpCoreModule::location_conf_mut(cf) else {
        return ngx::core::NGX_CONF_ERROR;
    };
    clcf.handler = Some(ngx_http_vts_status_handler);

    ngx::core::NGX_CONF_OK
}

/// `vts_upstream_stats on | off`
///
/// Has no effect. `off` gets a warning, as the peers are counted all the same.
extern "C" fn vts_upstream_stats_directive(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: configuration handlers always receive a valid `cf`, and
    // NGX_CONF_FLAG guarantees two elements, allocated from the configuration
    // pool.
    let (cf, args): (_, &[ngx_str_t]) = unsafe { (&mut *cf, (*(*cf).args).as_slice()) };
    let value = args[1].as_bytes();

    if value.eq_ignore_ascii_case(b"off") {
        ngx_conf_log_error!(
            NGX_LOG_WARN,
            cf,
            "\"vts_upstream_stats off\" has no effect, upstream peers are always counted"
        );
    } else if !value.eq_ignore_ascii_case(b"on") {
        ngx_conf_log_error!(
            NGX_LOG_EMERG,
            cf,
            "invalid value \"{}\" in \"vts_upstream_stats\" directive, it must be \"on\" or \"off\"",
            args[1]
        );
        return ngx::core::NGX_CONF_ERROR;
    }

    ngx::core::NGX_CONF_OK
}

/// `vts_measure_status_codes all | <code> ...`
extern "C" fn vts_measure_status_codes_directive(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: configuration handlers always receive a valid `cf`, and
    // NGX_HTTP_MAIN_CONF_OFFSET makes `conf` this module's `MainConf`.
    let cf = unsafe { cf.as_mut().unwrap() };
    let Some(mcf) = (unsafe { conf.cast::<MainConf>().as_mut() }) else {
        return ngx::core::NGX_CONF_ERROR;
    };

    if mcf.measure_status_codes != MeasureStatusCodes::Off {
        return c"is duplicate".as_ptr().cast_mut();
    }

    // SAFETY: NGX_CONF_1MORE guarantees at least two elements, allocated
    // from the configuration pool.
    let args: &[ngx_str_t] = unsafe { (*cf.args).as_slice() };
    let parsed = MeasureStatusCodes::parse(args[1..].iter().map(|arg| arg.to_str().unwrap_or("")));

    match parsed {
        Ok(measure) => {
            mcf.measure_status_codes = measure;
            ngx::core::NGX_CONF_OK
        }
        Err(err) => {
            ngx_conf_log_error!(NGX_LOG_EMERG, cf, "vts_measure_status_codes: {}", err);
            ngx::core::NGX_CONF_ERROR
        }
    }
}
