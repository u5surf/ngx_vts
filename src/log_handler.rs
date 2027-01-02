//! LOG_PHASE request handler.
//!
//! nginx runs this handler once per request after the response has been
//! sent; it reads the request, upstream and cache state straight off
//! `ngx_http_request_t` and feeds the crate's stats tables.
//!
//! The whole module is `cfg(not(test))`: it links against nginx
//! symbols (`ngx_http_core_module`, `ngx_array_push`, …) that don't
//! exist in the unit-test binary.  The arithmetic and recording
//! helpers it calls live in `lib.rs` and are covered there.

use std::collections::HashSet;

use ngx::core::Status;
use ngx::ffi::*;
use ngx::http::{
    add_phase_handler, HttpModule, HttpModuleMainConf, HttpModuleServerConf, HttpPhase,
    HttpRequestHandler, NgxHttpCoreModule, Request,
};

use crate::attempts::Earlier;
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

/// What [`crate::attempts`] knows an upstream of a request by.
fn upstream_id(u: &ngx_http_upstream_t) -> usize {
    core::ptr::from_ref(u).addr()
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

/// Notes the upstream and the cache of a request that comes by again after a
/// redirect.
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

                if let Some((cache, status)) = cache_use(u, r) {
                    crate::attempts::note_cache(request_id(r), upstream_id(u), cache, status);
                }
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
        let request_time_ms = crate::request_time_ms_since(r.start_sec, r.start_msec);

        let zone = crate::module::shared_zone(r);

        record_server_zone(zone, r, request_time_ms);
        record_upstream_and_cache(zone, req, request_time_ms, &redirected);

        Status::NGX_DECLINED
    }

    fn name() -> &'static str {
        "vts log"
    }
}

/// The zone that the requests to a server are counted under.
fn server_zone_name(cscf: &ngx_http_core_srv_conf_t) -> &str {
    as_key(cscf.server_name.as_bytes()).unwrap_or(DEFAULT_SERVER_ZONE)
}

/// The zones of all servers in the configuration of `cycle`.
pub(crate) fn server_zones(cycle: &ngx_cycle_t) -> HashSet<&str> {
    let Some(cmcf) = NgxHttpCoreModule::main_conf(cycle) else {
        return HashSet::new();
    };

    // SAFETY: `servers` is an array of valid `ngx_http_core_srv_conf_t *`, built
    // during configuration and not written again.
    let servers: &[&ngx_http_core_srv_conf_t] = unsafe { cmcf.servers.as_slice() };

    servers.iter().map(|cscf| server_zone_name(cscf)).collect()
}

/// Server-zone update, performed for every main request.
fn record_server_zone(zone: Option<SharedZone<'_>>, r: &ngx_http_request_t, request_time_ms: u64) {
    // Key on the matched server block's first `server_name` rather
    // than the raw `Host` header (`r->headers_in.server`): that
    // header is attacker-controlled and has unbounded cardinality,
    // which would let any client trivially blow up the shared table
    // by sending varying Host values.
    //
    // A name too long to be a key falls back to the default zone
    // instead of being dropped: a counter that reads high is easier to
    // notice than one that silently stops. See `t/011.long_names.t`.
    let server_zone =
        NgxHttpCoreModule::server_conf(r).map_or(DEFAULT_SERVER_ZONE, server_zone_name);

    // 0 if the request ended before it had one, as when an HTTP/2 client
    // leaves halfway through its headers. nginx logs that as 000. It counts
    // as a request, but in no class.
    let status = r.headers_out.status as u16;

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
        request_time_ms,
        slot,
    );
}

/// Upstream and cache updates, performed only when the request went
/// through the upstream framework.
fn record_upstream_and_cache(
    zone: Option<SharedZone<'_>>,
    req: &Request,
    request_time_ms: u64,
    redirected: &Earlier,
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
            request_time_ms,
            st.response_time as u64,
            to_u64(st.bytes_sent),
            to_u64(st.bytes_received),
            st.status as u16,
        );
    }

    for (cache, status) in redirected.caches() {
        crate::track_cache_status(zone, cache, status);
    }
    if !redirected.has_cache_of(upstream_id(u)) {
        if let Some((cache, status)) = cache_use(u, r) {
            crate::track_cache_status(zone, cache, status);
        }
    }
}

/// The name of the cache `r` used at `u`, and its `$upstream_cache_status`.
///
/// `None` if it did not consult any cache.  The name is that of the shared
/// memory zone declared by `proxy_cache_path ... keys_zone=NAME:SIZE`.
///
/// A redirect to a URI clears `r->cache`.  The configuration still has the
/// cache then, unless `proxy_cache` holds a variable.
#[cfg(ngx_feature = "http_cache")]
fn cache_use<'a>(u: &'a ngx_http_upstream_t, r: &'a ngx_http_request_t) -> Option<(&'a str, u8)> {
    let status = u.cache_status() as u8;
    if status == 0 {
        return None;
    }

    // SAFETY: each hop is null-checked, and the file cache, the configuration
    // and the zone live for the cycle.  With a status, `cache_zone` is set up.
    let zone = unsafe {
        match r.cache.as_ref().and_then(|c| c.file_cache.as_ref()) {
            Some(file_cache) => file_cache.shm_zone.as_ref(),
            None => u.conf.as_ref().and_then(|conf| conf.cache_zone.as_ref()),
        }
    };

    Some((as_key(zone?.shm.name.as_bytes())?, status))
}

/// An nginx built without the cache has none.
#[cfg(not(ngx_feature = "http_cache"))]
fn cache_use<'a>(_: &'a ngx_http_upstream_t, _: &'a ngx_http_request_t) -> Option<(&'a str, u8)> {
    None
}

/// Register the handlers.  Must be called from the module's
/// `postconfiguration`.
pub(crate) fn register(cf: &mut ngx_conf_t) -> bool {
    add_phase_handler::<VtsRedirectHandler>(cf).is_ok()
        && add_phase_handler::<VtsLogHandler>(cf).is_ok()
}
