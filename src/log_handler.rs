//! LOG_PHASE request handler.
//!
//! This is the former `src/ngx_vts_wrapper.c`, ported to Rust.  nginx
//! runs this handler once per request after the response has been
//! sent; it reads the request, upstream and cache state straight off
//! `ngx_http_request_t` and feeds the crate's stats tables.
//!
//! The whole module is `cfg(not(test))`: it links against nginx
//! symbols (`ngx_http_core_module`, `ngx_array_push`, …) that don't
//! exist in the unit-test binary.  The arithmetic and recording
//! helpers it calls live in `lib.rs` and are covered there.

use ngx::core::Status;
use ngx::ffi::*;
use ngx::http::{
    add_phase_handler, HttpModule, HttpModuleServerConf, HttpPhase, HttpRequestHandler,
    NgxHttpCoreModule, Request,
};

use crate::attempts::Owners;
use crate::module::Module;
use crate::shm::{SharedZone, VTS_MAX_KEY_BYTES};

/// The zone a request is counted against when its `server_name` cannot
/// be used as a key.
const DEFAULT_SERVER_ZONE: &str = "_";

/// Borrow the bytes of an nginx string as a `&str` usable as a table key.
/// `None` for empty, non-UTF-8, or over-long strings — every caller here
/// treats those as "no value".
///
/// The length check is the same one the shared table applies in
/// `SharedZone::record_*`: a longer key is refused there, so recognising it
/// here lets the caller decide what to do instead of silently dropping
/// the observation. It also keeps the process-local fallback maps from
/// growing keys the shared table would never accept.
fn as_key(s: &[u8]) -> Option<&str> {
    if s.is_empty() || s.len() > VTS_MAX_KEY_BYTES {
        return None;
    }
    std::str::from_utf8(s).ok()
}

/// `off_t` counters are signed; clamp rather than wrap on the
/// (shouldn't-happen) negative case.
fn to_u64(v: off_t) -> u64 {
    v.max(0) as u64
}

/// What [`crate::attempts`] knows a request by.
fn request_id(r: &ngx_http_request_t) -> usize {
    core::ptr::from_ref(r).addr()
}

/// The upstream `r` is at, or was at last.
fn upstream(r: &ngx_http_request_t) -> Option<&ngx_http_upstream_t> {
    // SAFETY: `upstream` is either null or owned by this request.
    unsafe { r.upstream.as_ref() }
}

/// The group nginx picked for this request, rather than the one in the
/// location's configuration (`u->conf->upstream`): with a variable in
/// `proxy_pass` there is none in the configuration.
///
/// `None` if the variable held an address or a name to resolve. Such a request
/// is not counted against any upstream: the client may be able to choose the
/// address, and so could fill the zone.
fn upstream_name(u: &ngx_http_upstream_t) -> Option<&str> {
    // SAFETY: `upstream` is either null or points into the configuration
    // pool, which outlives the request.
    unsafe { u.upstream.as_ref() }.and_then(|uscf| as_key(uscf.host.as_bytes()))
}

/// Notes the upstream of a request that comes by again after a redirect.
///
/// Every redirect passes this phase before the next upstream replaces the one
/// in the request.
pub(crate) struct VtsRedirectHandler;

impl HttpRequestHandler for VtsRedirectHandler {
    const PHASE: HttpPhase = HttpPhase::PreContent;
    type Output = Status;

    fn handler(req: &mut Request) -> Status {
        let r: &ngx_http_request_t = req.as_ref();

        if let Some(u) = upstream(r) {
            if req.is_main() {
                let attempts = req.upstream_states().len();
                crate::attempts::note_redirect(request_id(r), attempts, upstream_name(u));
            }
        }

        Status::NGX_DECLINED
    }

    fn name() -> &'static str {
        "vts redirect"
    }
}

pub(crate) struct VtsLogHandler;

impl HttpRequestHandler for VtsLogHandler {
    const PHASE: HttpPhase = HttpPhase::Log;
    type Output = Status;

    fn handler(req: &mut Request) -> Status {
        // Count each user-facing request exactly once.  nginx fires the
        // LOG_PHASE handler for every subrequest as well as the main
        // request (auth_request, addition, SSI, X-Accel-Redirect, …);
        // letting those through would double-count both server-zone and
        // upstream counters.
        if !req.is_main() {
            return Status::NGX_DECLINED;
        }

        let r: &ngx_http_request_t = req.as_ref();
        let redirected = crate::attempts::take(request_id(r));

        // Skip Prometheus scrapes: the vts_status content handler sets
        // a non-NULL ctx on the request before rendering, which lets us
        // exclude /status from server_zone counters here.  Otherwise
        // every scrape would inflate `nginx_vts_server_requests_total`
        // for whichever vhost hosts /status.  The slot holds a bare
        // sentinel address, so we only test whether it is set;
        // as a `()` there is nothing behind it to read.
        if req.get_module_ctx::<()>(Module::module()).is_some() {
            return Status::NGX_DECLINED;
        }

        // The elapsed request time is the same for the server zone and
        // for every upstream attempt, so read the clock once.
        let request_time = crate::calculate_request_time(r.start_sec as u64, r.start_msec as u64);

        let zone = crate::module::shared_zone(r);

        record_server_zone(zone, r, request_time);
        record_upstream_and_cache(zone, req, request_time, &redirected);

        Status::NGX_DECLINED
    }

    fn name() -> &'static str {
        "vts log"
    }
}

/// Server-zone update, performed for every main request.
fn record_server_zone(zone: Option<SharedZone<'_>>, r: &ngx_http_request_t, request_time: u64) {
    // Key on the matched server block's first `server_name` rather
    // than the raw `Host` header (`r->headers_in.server`): that
    // header is attacker-controlled and has unbounded cardinality,
    // which would let any client trivially blow up the shared table
    // by sending varying Host values.
    //
    // A name too long to be a key falls back to the default zone
    // instead of being dropped: a counter that reads high is easier to
    // notice than one that silently stops. See `t/011.long_names.t`.
    let server_zone = NgxHttpCoreModule::server_conf(r)
        .and_then(|cscf| as_key(cscf.server_name.as_bytes()))
        .unwrap_or(DEFAULT_SERVER_ZONE);

    let status = match r.headers_out.status {
        0 => 200,
        s => s as u16,
    };

    let bytes_in = to_u64(r.request_length);
    // SAFETY: a request being logged still owns its connection.
    let bytes_out = unsafe { r.connection.as_ref() }.map_or(0, |c| to_u64(c.sent));

    let slot = crate::module::measure_status_codes(r).slot(status);

    crate::track_server_request(
        zone,
        server_zone,
        status,
        bytes_in,
        bytes_out,
        request_time,
        slot,
    );
}

/// Upstream and cache updates, performed only when the request went
/// through the upstream framework.
fn record_upstream_and_cache(
    zone: Option<SharedZone<'_>>,
    req: &Request,
    request_time: u64,
    redirected: &Owners,
) {
    let r: &ngx_http_request_t = req.as_ref();
    let Some(u) = upstream(r) else {
        return;
    };

    let upstream_name = upstream_name(u);

    // Walk `r->upstream_states` so each upstream attempt is recorded
    // as its own sample.  For requests with no retry this is one
    // iteration; for retries (e.g. a 502 from peer A followed by a
    // 200 from peer B) we record both attempts instead of only the
    // final one.
    //
    // (`u->state` is just a pointer to the in-progress entry in this
    // same array; the array itself hangs off the request struct.)
    //
    // Entries whose `peer` is NULL or empty are skipped: that's the
    // cache-HIT path where `r->upstream` exists but no peer was ever
    // contacted, plus init-time slots before peer selection.
    //
    // An attempt made before a redirect to another upstream is recorded
    // against the one it was made for.
    for (i, st) in req.upstream_states().iter().enumerate() {
        let Some(upstream_name) = redirected.upstream(i, upstream_name) else {
            continue;
        };
        let Some(peer) = st.peer().and_then(|p| as_key(p.as_bytes())) else {
            continue;
        };

        crate::track_upstream_request(
            zone,
            upstream_name,
            peer,
            request_time,
            st.response_time as u64,
            to_u64(st.bytes_sent),
            to_u64(st.bytes_received),
            st.status as u16,
        );
    }

    #[cfg(ngx_feature = "http_cache")]
    record_cache(zone, u, r);
}

/// Record a `$upstream_cache_status` observation.
///
/// `cache_status == 0` means the request did not consult any cache (no
/// `proxy_cache` configured, or the request bypassed cache lookup
/// before nginx assigned a status).  Cache zone name is the shared
/// memory zone declared by `proxy_cache_path ... keys_zone=NAME:SIZE`.
///
/// We also forward `max_size` and the current `used_size` so
/// `nginx_vts_cache_usage_bytes{cache_size="max"}` / `{cache_size="used"}` reflect
/// reality.  Note that both `fc->max_size` and `fc->sh->size` are kept
/// in **cache blocks** by nginx internally (the file cache manager
/// divides `max_size` by `bsize` during init for direct comparison
/// against `sh->size`), so we multiply each by `bsize` to recover
/// bytes.
///
#[cfg(ngx_feature = "http_cache")]
fn record_cache(zone: Option<SharedZone<'_>>, u: &ngx_http_upstream_t, r: &ngx_http_request_t) {
    let cache_status = u.cache_status();
    if cache_status == 0 {
        return;
    }

    // SAFETY: each hop is null-checked, and the file cache and its zone
    // live for the cycle.
    let Some(fc) = (unsafe { r.cache.as_ref().and_then(|c| c.file_cache.as_ref()) }) else {
        return;
    };
    let Some(cache_name) = (unsafe {
        fc.shm_zone
            .as_ref()
            .and_then(|z| as_key(z.shm.name.as_bytes()))
    }) else {
        return;
    };

    let bsize = fc.bsize as u64;
    let max_size = to_u64(fc.max_size) * bsize;
    // SAFETY: `sh` lives in the shared zone for the life of the cycle.
    let used_size = unsafe { fc.sh.as_ref() }.map_or(0, |sh| to_u64(sh.size) * bsize);

    crate::track_cache_status(zone, cache_name, cache_status as u8, max_size, used_size);
}

/// Register the handlers.  Must be called from the module's
/// `postconfiguration`.
///
pub(crate) fn register(cf: &mut ngx_conf_t) -> bool {
    add_phase_handler::<VtsRedirectHandler>(cf).is_ok()
        && add_phase_handler::<VtsLogHandler>(cf).is_ok()
}
