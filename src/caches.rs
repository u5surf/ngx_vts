//! Reading how much space each cache uses.
//!
//! The counters come from requests, but the size of a cache also changes
//! without one: the cache manager removes what has expired. So the size is
//! read from the cache itself when the status is rendered, as `peers` does for
//! upstream groups. This also covers a cache that no request has used.

use std::collections::HashMap;
#[cfg(ngx_feature = "http_cache")]
use std::{
    ffi::{c_void, CStr},
    slice,
};

#[cfg(ngx_feature = "http_cache")]
use ngx::ffi::{ngx_cycle, ngx_http_file_cache_t, ngx_shm_zone_t};

use crate::cache_stats::VtsCacheSizeStats;

/// The modules of nginx with a `*_cache_path` directive.
#[cfg(ngx_feature = "http_cache")]
const CACHE_MODULES: [&CStr; 4] = [
    c"ngx_http_proxy_module",
    c"ngx_http_fastcgi_module",
    c"ngx_http_uwsgi_module",
    c"ngx_http_scgi_module",
];

/// The size of every cache of this worker, keyed by the name of its zone.
#[cfg(ngx_feature = "http_cache")]
pub fn collect() -> HashMap<String, VtsCacheSizeStats> {
    let mut out = HashMap::new();

    // SAFETY: a worker has one cycle, which lives as long as the worker, and
    // whose zones are initialized before it starts.
    let cycle = unsafe { &*ngx_cycle };

    // SAFETY: the modules of a cycle, and their names, are set before its
    // configuration is read.
    let is_cache = |tag: *mut c_void| unsafe {
        slice::from_raw_parts(cycle.modules, cycle.modules_n)
            .iter()
            .any(|&m| tag == m.cast() && CACHE_MODULES.contains(&CStr::from_ptr((*m).name)))
    };

    let mut part = Some(&cycle.shared_memory.part);
    while let Some(p) = part {
        // SAFETY: the list holds `ngx_shm_zone_t`. A zone is tagged with the
        // module that added it, and the only zones these modules add are those
        // of their caches, whose `data` is the cache. Other processes write
        // `size` meanwhile, hence the volatile read. nginx leaves the `sync` of a
        // zone uninitialized, so this makes no reference to a whole zone.
        unsafe {
            let zones = p.elts.cast::<ngx_shm_zone_t>();
            for zone in (0..p.nelts).map(|i| zones.add(i)) {
                let (true, Ok(name)) = (
                    is_cache((*zone).tag),
                    std::str::from_utf8((*zone).shm.name.as_bytes()),
                ) else {
                    continue;
                };
                let cache = &*(*zone).data.cast::<ngx_http_file_cache_t>();
                let used = (&raw const (*cache.sh).size).read_volatile();
                out.insert(
                    name.to_owned(),
                    VtsCacheSizeStats::from_blocks(cache.max_size, used, cache.bsize),
                );
            }
            part = p.next.as_ref();
        }
    }

    out
}

/// An nginx built without the cache has none.
#[cfg(not(ngx_feature = "http_cache"))]
pub fn collect() -> HashMap<String, VtsCacheSizeStats> {
    HashMap::new()
}
