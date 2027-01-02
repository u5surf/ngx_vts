//! Shared-memory backing store for VTS counters.
//!
//! The aggregation state is a handful of `RbTreeMap`s — keyed by
//! `server_name`, by `"upstream\0server"`, by cache zone and by
//! `"server\0status code"` — allocated inside the nginx slab pool attached
//! to the `vts_zone` directive.  Capacity scales with the
//! configured zone size: a larger `vts_zone` holds proportionally more
//! distinct keys.
//!
//! Keys come from nginx configuration (the matched server block's first
//! `server_name`, the upstream name from config) — never from the raw
//! `Host` header — so attacker-controlled values cannot expand the key
//! space.
//!
//! When no `vts_zone` is configured (e.g. during unit tests, or when the
//! user just hasn't declared one yet) there is no [`SharedZone`] to pass
//! around, and the callers in `lib.rs` use the process-local `VTS_MANAGER`
//! defined there.

#[cfg(not(test))]
use ngx::allocator::{allocate, AllocError, Allocator};
#[cfg(not(test))]
use ngx::collections::RbTreeMap;
#[cfg(not(test))]
use ngx::core::{slab::LockedSlabPool, NgxString, SlabPool};
use ngx::ffi::*;
#[cfg(not(test))]
use ngx::log::ngx_cycle_log;
#[cfg(not(test))]
use ngx::ngx_log_error;
#[cfg(not(test))]
use std::alloc::Layout;
#[cfg(not(test))]
use std::cell::UnsafeCell;
use std::collections::HashMap;
#[cfg(not(test))]
use std::collections::HashSet;
#[cfg(not(test))]
use std::ops::{Deref, DerefMut};
use std::os::raw::c_void;
#[cfg(not(test))]
use std::ptr::NonNull;

use crate::cache_stats::{CacheZoneStats, VtsCacheStats};
#[cfg(not(test))]
use crate::peers::PeerState;
#[cfg(not(test))]
use crate::stats::SUM_KEY;
use crate::stats::{VtsRequestTimes, VtsResponseStats, VtsServerStats};
#[cfg(not(test))]
use crate::status_codes::MeasureStatusCodes;
use crate::status_codes::StatusCodeSlot;
use crate::upstream_stats::{
    count_in_buckets, UpstreamServerStats, UpstreamZone, RESPONSE_TIME_BUCKET_COUNT,
};

/// Sanity upper bound on the byte length of a single key.  The matched
/// `server_name` and upstream/server values come from nginx config rather
/// than attacker input, so this is a defensive cap against misconfiguration
/// (typo, accidental huge value) rather than a security boundary.
#[cfg_attr(test, allow(dead_code))]
pub const VTS_MAX_KEY_BYTES: usize = 256;

/// Sentinel placed in `request_time_min_ms` for an entry that has never
/// recorded a request.  Any real measurement compares less than this.
const TIME_MIN_UNSET: u64 = u64::MAX;

/// Per server-zone counters stored as the value in the `servers` map.
#[derive(Clone, Copy, Debug)]
pub struct ServerCounters {
    pub requests: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub status_1xx: u64,
    pub status_2xx: u64,
    pub status_3xx: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,
    pub request_time_total_ms: u64,
    pub request_time_max_ms: u64,
    pub request_time_min_ms: u64,
    /// Cumulative counts of request-time samples whose value in
    /// milliseconds is `<= RESPONSE_TIME_BUCKET_BOUNDS_MS[i]`.  Reuses
    /// the same bucket bounds as the upstream histogram so both
    /// p50/p99 panels share a single layout.  The implicit `+Inf`
    /// bucket equals `requests` (every sample is counted).
    pub request_buckets: [u64; RESPONSE_TIME_BUCKET_COUNT],
    /// When the zone was last in the configuration or used, as
    /// `UpstreamCounters::last_seen_ms`.
    #[cfg_attr(test, allow(dead_code))]
    pub last_seen_ms: ngx_msec_t,
}

impl ServerCounters {
    pub(crate) fn new() -> Self {
        Self {
            requests: 0,
            bytes_in: 0,
            bytes_out: 0,
            status_1xx: 0,
            status_2xx: 0,
            status_3xx: 0,
            status_4xx: 0,
            status_5xx: 0,
            request_time_total_ms: 0,
            request_time_max_ms: 0,
            request_time_min_ms: TIME_MIN_UNSET,
            request_buckets: [0; RESPONSE_TIME_BUCKET_COUNT],
            last_seen_ms: 0,
        }
    }

    /// Adds what another zone has counted.
    #[cfg_attr(test, allow(dead_code))]
    fn merge(&mut self, other: &Self) {
        self.requests += other.requests;
        self.bytes_in += other.bytes_in;
        self.bytes_out += other.bytes_out;
        self.status_1xx += other.status_1xx;
        self.status_2xx += other.status_2xx;
        self.status_3xx += other.status_3xx;
        self.status_4xx += other.status_4xx;
        self.status_5xx += other.status_5xx;
        self.request_time_total_ms += other.request_time_total_ms;
        self.request_time_max_ms = self.request_time_max_ms.max(other.request_time_max_ms);
        self.request_time_min_ms = self.request_time_min_ms.min(other.request_time_min_ms);
        for (total, bucket) in self.request_buckets.iter_mut().zip(other.request_buckets) {
            *total += bucket;
        }
    }

    /// Convert into the output-side struct that the Prometheus formatter
    /// consumes.
    pub(crate) fn into_stats(self) -> VtsServerStats {
        let total_sec = self.request_time_total_ms as f64 / 1000.0;
        let avg_sec = if self.requests > 0 {
            total_sec / self.requests as f64
        } else {
            0.0
        };
        let min_sec = if self.request_time_min_ms == TIME_MIN_UNSET {
            0.0
        } else {
            self.request_time_min_ms as f64 / 1000.0
        };
        VtsServerStats {
            requests: self.requests,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            responses: VtsResponseStats {
                status_1xx: self.status_1xx,
                status_2xx: self.status_2xx,
                status_3xx: self.status_3xx,
                status_4xx: self.status_4xx,
                status_5xx: self.status_5xx,
            },
            request_times: VtsRequestTimes {
                total_sec,
                min_sec,
                max_sec: self.request_time_max_ms as f64 / 1000.0,
                avg_sec,
            },
            request_buckets: self.request_buckets,
            status_codes: Default::default(),
        }
    }

    pub(crate) fn update(
        &mut self,
        status: u16,
        bytes_in: u64,
        bytes_out: u64,
        request_time_ms: u64,
    ) {
        self.requests += 1;
        self.bytes_in += bytes_in;
        self.bytes_out += bytes_out;
        self.request_time_total_ms += request_time_ms;
        self.request_time_max_ms = self.request_time_max_ms.max(request_time_ms);
        self.request_time_min_ms = self.request_time_min_ms.min(request_time_ms);
        // Histogram: every sample lands somewhere (sub-ms requests
        // count in `le=0.005` and above).  `_count` is `requests` and
        // `_sum` is `request_time_total_ms / 1000`.
        count_in_buckets(&mut self.request_buckets, request_time_ms);
        match status {
            100..=199 => self.status_1xx += 1,
            200..=299 => self.status_2xx += 1,
            300..=399 => self.status_3xx += 1,
            400..=499 => self.status_4xx += 1,
            500..=599 => self.status_5xx += 1,
            _ => {}
        }
    }
}

/// Per (upstream, server) counters stored as the value in the
/// `upstreams` map.
#[derive(Clone, Copy)]
pub struct UpstreamCounters {
    pub request_counter: u64,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub status_1xx: u64,
    pub status_2xx: u64,
    pub status_3xx: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,
    pub request_time_total_ms: u64,
    pub request_time_counter: u64,
    pub response_time_total_ms: u64,
    pub response_time_counter: u64,
    /// See [`UpstreamServerStats::response_buckets`].
    pub response_buckets: [u64; RESPONSE_TIME_BUCKET_COUNT],
    /// See [`UpstreamServerStats::request_buckets`].
    pub request_buckets: [u64; RESPONSE_TIME_BUCKET_COUNT],
    /// When the peer was last used or seen in its group, as
    /// `ngx_current_msec`.  See [`SharedZone::expire_upstreams`].
    pub last_seen_ms: ngx_msec_t,
}

impl UpstreamCounters {
    fn new() -> Self {
        Self {
            request_counter: 0,
            bytes_received: 0,
            bytes_sent: 0,
            status_1xx: 0,
            status_2xx: 0,
            status_3xx: 0,
            status_4xx: 0,
            status_5xx: 0,
            request_time_total_ms: 0,
            request_time_counter: 0,
            response_time_total_ms: 0,
            response_time_counter: 0,
            response_buckets: [0; RESPONSE_TIME_BUCKET_COUNT],
            request_buckets: [0; RESPONSE_TIME_BUCKET_COUNT],
            last_seen_ms: 0,
        }
    }

    /// Populate the output-side `UpstreamServerStats` consumed by the
    /// Prometheus formatter.
    fn into_stats(self, server: &str) -> UpstreamServerStats {
        let mut stats = UpstreamServerStats::new(server);
        stats.request_counter = self.request_counter;
        stats.bytes_received = self.bytes_received;
        stats.bytes_sent = self.bytes_sent;
        stats.responses = VtsResponseStats {
            status_1xx: self.status_1xx,
            status_2xx: self.status_2xx,
            status_3xx: self.status_3xx,
            status_4xx: self.status_4xx,
            status_5xx: self.status_5xx,
        };
        stats.request_time_total_ms = self.request_time_total_ms;
        stats.request_time_counter = self.request_time_counter;
        stats.response_time_total_ms = self.response_time_total_ms;
        stats.response_time_counter = self.response_time_counter;
        stats.response_buckets = self.response_buckets;
        stats.request_buckets = self.request_buckets;
        stats
    }

    fn update(
        &mut self,
        request_time_ms: u64,
        upstream_response_time_ms: u64,
        bytes_sent: u64,
        bytes_received: u64,
        status: u16,
    ) {
        self.request_counter += 1;
        self.bytes_received += bytes_received;
        self.bytes_sent += bytes_sent;
        // A time of 0 is a request that took less than a millisecond, not a
        // missing measurement, here and for the response below.
        self.request_time_total_ms += request_time_ms;
        self.request_time_counter += 1;
        count_in_buckets(&mut self.request_buckets, request_time_ms);
        self.response_time_total_ms += upstream_response_time_ms;
        self.response_time_counter += 1;
        count_in_buckets(&mut self.response_buckets, upstream_response_time_ms);
        match status {
            100..=199 => self.status_1xx += 1,
            200..=299 => self.status_2xx += 1,
            300..=399 => self.status_3xx += 1,
            400..=499 => self.status_4xx += 1,
            500..=599 => self.status_5xx += 1,
            _ => {}
        }
    }
}

/// Per cache-zone counters stored as the value in the `caches` map.
///
/// Status counters mirror the variants nginx exposes via
/// `$upstream_cache_status` (1=MISS .. 8=SCARCE).
#[derive(Clone, Copy)]
pub struct CacheCounters {
    pub miss: u64,
    pub bypass: u64,
    pub expired: u64,
    pub stale: u64,
    pub updating: u64,
    pub revalidated: u64,
    pub hit: u64,
    pub scarce: u64,
}

impl CacheCounters {
    fn new() -> Self {
        Self {
            miss: 0,
            bypass: 0,
            expired: 0,
            stale: 0,
            updating: 0,
            revalidated: 0,
            hit: 0,
            scarce: 0,
        }
    }

    /// Apply one cache-status observation.  `status` is the raw
    /// `ngx_uint_t` from `r->upstream->cache_status` (the same numeric
    /// scheme `$upstream_cache_status` is derived from).  Unknown
    /// status values are ignored.
    fn update(&mut self, status: u8) {
        match status {
            1 => self.miss += 1,
            2 => self.bypass += 1,
            3 => self.expired += 1,
            4 => self.stale += 1,
            5 => self.updating += 1,
            6 => self.revalidated += 1,
            7 => self.hit += 1,
            8 => self.scarce += 1,
            _ => {}
        }
    }

    /// Convert into the output-side struct that the Prometheus formatter
    /// consumes.
    fn into_stats(self, zone: &str) -> CacheZoneStats {
        let mut out = CacheZoneStats::new(zone);
        out.cache = VtsCacheStats {
            miss: self.miss,
            bypass: self.bypass,
            expired: self.expired,
            stale: self.stale,
            updating: self.updating,
            revalidated: self.revalidated,
            hit: self.hit,
            scarce: self.scarce,
        };
        out
    }
}

/// The monotonic clock of nginx, the one of `last_seen_ms`.
#[cfg(not(test))]
fn now_ms() -> ngx_msec_t {
    // SAFETY: only this process writes it, between events.
    unsafe { ngx_current_msec }
}

/// Whether an entry has been gone for `keep_ms`.  Another worker's clock can be
/// slightly ahead of `now_ms`, which counts as no time at all.
fn is_expired(last_seen_ms: ngx_msec_t, now_ms: ngx_msec_t, keep_ms: ngx_msec_t) -> bool {
    let idle_ms = now_ms.wrapping_sub(last_seen_ms) as ngx_msec_int_t;
    idle_ms >= 0 && idle_ms as ngx_msec_t >= keep_ms
}

/// Joins two names to one key, as in `"upstream\0server"`.  Names from the
/// nginx configuration never contain a NUL byte, so the separator is
/// unambiguous.
fn join_key(first: &str, second: &str) -> Vec<u8> {
    [first.as_bytes(), second.as_bytes()].join(&0)
}

/// Inverse of `join_key`: split on the first NUL byte.
fn split_key(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let nul = bytes.iter().position(|&b| b == 0)?;
    Some((&bytes[..nul], &bytes[nul + 1..]))
}

/// Allocates from the slab pool of a zone whose mutex the caller holds.
///
/// The maps live under that same mutex, which is not recursive, so they
/// cannot use [`SlabPool`]: it takes the mutex for each allocation.
#[cfg(not(test))]
#[derive(Clone, Debug)]
pub struct HeldSlabPool(NonNull<ngx_slab_pool_t>);

#[cfg(not(test))]
impl HeldSlabPool {
    /// # Safety
    ///
    /// The pool must be mapped, and its mutex held, whenever the result or
    /// a clone of it allocates or frees.
    unsafe fn new(pool: &SlabPool) -> Self {
        Self(NonNull::from(pool.clone().as_mut()))
    }
}

// SAFETY: the memory comes from the slab pool, which hands out a block once
// until it is freed.  Clones refer to the same pool.
#[cfg(not(test))]
unsafe impl Allocator for HeldSlabPool {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        // The slab aligns a block to its size rounded up to a power of two,
        // up to a page.
        let size = layout.size().max(layout.align());
        // SAFETY: `new` requires the pool to be mapped and locked.
        let ptr = unsafe { ngx_slab_alloc_locked(self.0.as_ptr(), size) };
        let ptr = NonNull::new(ptr.cast::<u8>()).ok_or(AllocError)?;
        if ptr.align_offset(layout.align()) != 0 {
            // SAFETY: just allocated from this pool.
            unsafe { ngx_slab_free_locked(self.0.as_ptr(), ptr.as_ptr().cast()) };
            return Err(AllocError);
        }
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, _layout: Layout) {
        // SAFETY: the caller passes a block of this pool, and `new` requires
        // the pool to be mapped and locked.
        unsafe { ngx_slab_free_locked(self.0.as_ptr(), ptr.as_ptr().cast()) }
    }
}

/// A map in the slab pool of the zone.
#[cfg(not(test))]
type ZoneMap<V> = RbTreeMap<NgxString<HeldSlabPool>, V, HeldSlabPool>;

/// The counters of the zone.  Reached only through [`SharedZone::lock`].
#[cfg(not(test))]
struct VtsMaps {
    /// Keyed by server-zone name.
    servers: ZoneMap<ServerCounters>,
    /// Keyed by `"upstream\0server"`.
    upstreams: ZoneMap<UpstreamCounters>,
    /// Keyed by cache-zone name.
    caches: ZoneMap<CacheCounters>,
    /// Keyed by `"server\0code"`, where `code` is the label of a
    /// [`StatusCodeSlot`].  Only filled when `vts_measure_status_codes` is
    /// set, and only with codes that occurred, so it costs nothing when the
    /// directive is absent.
    status_codes: ZoneMap<u64>,
    /// [`MeasureStatusCodes::fingerprint`] of the configuration
    /// `status_codes` was counted under.  A reload that changes it empties
    /// the map, since its counts are classified the old way.
    status_codes_config: u64,
    /// Whether the log says that the zone is full.  A reload clears it, so
    /// that a zone which is still full is reported again.
    full_logged: bool,
}

/// Root of the shared-memory state, allocated once from the slab pool.
#[cfg(not(test))]
pub struct VtsShared {
    /// Guarded by the mutex of the slab pool.  A lock of our own would stay
    /// taken when a worker dies with it, and every other worker would spin
    /// on it for good.  nginx knows the mutex of each slab pool, and
    /// releases it when the worker that held it exits.
    maps: UnsafeCell<VtsMaps>,
    /// When the counters started from zero, in seconds since the epoch.
    /// Set once when the zone is built, so it survives a reload that
    /// reuses the zone and moves forward whenever the counters reset.
    start_time_sec: u64,
}

/// The maps of a zone, locked until this is dropped.
///
/// The mutex is not recursive: a second one in the same process while the
/// first is alive never returns.
#[cfg(not(test))]
struct LockedMaps<'z> {
    maps: &'z UnsafeCell<VtsMaps>,
    _lock: LockedSlabPool,
}

#[cfg(not(test))]
impl<'z> LockedMaps<'z> {
    /// # Safety
    ///
    /// `pool` must be the slab pool that `shared` was allocated from.
    unsafe fn new(pool: &SlabPool, shared: &'z VtsShared) -> Self {
        Self {
            _lock: pool.lock(),
            maps: &shared.maps,
        }
    }
}

#[cfg(not(test))]
impl Deref for LockedMaps<'_> {
    type Target = VtsMaps;

    fn deref(&self) -> &VtsMaps {
        // SAFETY: the mutex is held, so nothing else has a reference.
        unsafe { &*self.maps.get() }
    }
}

#[cfg(not(test))]
impl DerefMut for LockedMaps<'_> {
    fn deref_mut(&mut self) -> &mut VtsMaps {
        // SAFETY: the mutex is held, so nothing else has a reference.
        unsafe { &mut *self.maps.get() }
    }
}

/// Add `value` under `key`, or nothing at all when the zone is full.
#[cfg(not(test))]
fn insert<V>(map: &mut ZoneMap<V>, key: &[u8], value: V) -> bool {
    let alloc = map.allocator().clone();
    let Ok(key) = NgxString::try_from_bytes_in(key, alloc) else {
        return false;
    };
    map.try_insert(key, value).is_ok()
}

/// The `vts_zone` of one request's configuration, with the state in it.
///
/// It is borrowed from the request, so it cannot be kept for a later one.
/// The memory can be gone by then: nginx unmaps a zone when a reload drops
/// it, and also when the reload that made it fails.
#[cfg(not(test))]
#[derive(Clone, Copy)]
pub struct SharedZone<'r> {
    zone: &'r ngx_shm_zone_t,
    shared: &'r VtsShared,
}

/// Unit tests have no nginx to map a zone, so there this type has no values:
/// callers can only pass `None`, and take their process-local path.  That
/// keeps the slab pool, and the nginx symbols it needs, out of the test
/// binary.
#[cfg(test)]
#[derive(Clone, Copy)]
pub struct SharedZone<'r>(std::convert::Infallible, std::marker::PhantomData<&'r ()>);

/// What the shared zone is holding.
///
/// There is no `used_size` field. The original module sums the sizes of its
/// nodes, which is not what the zone has spent: the slab hands out a whole
/// page or a whole slot per node, so that figure can read well below the
/// maximum while the zone is already refusing inserts. The formatter reports
/// `max_size - free_size` under that label instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShmInfo {
    /// The configured size of the zone.
    pub max_size: u64,
    /// What the slab has left, as whole free pages.
    pub free_size: u64,
    /// Entries currently held across the server, upstream, cache and
    /// status code maps.
    pub used_node: u64,
}

#[cfg(not(test))]
impl<'r> SharedZone<'r> {
    /// `None` when the zone holds no state.
    ///
    /// # Safety
    ///
    /// `zone` must have been initialized by [`vts_init_shm_zone`], which is
    /// what makes its `data` a `VtsShared`.  It must stay mapped for `'r`.
    pub unsafe fn from_shm_zone(zone: &'r ngx_shm_zone_t) -> Option<Self> {
        let shared = zone.data.cast::<VtsShared>().as_ref()?;
        Some(Self { zone, shared })
    }

    /// The slab pool of the zone.
    fn pool(self) -> SlabPool {
        // SAFETY: a zone that `from_shm_zone` accepted is mapped for `'r`.
        let pool = unsafe { SlabPool::from_shm_zone(self.zone) };
        pool.expect("an initialized zone is mapped")
    }

    /// Takes the lock of the zone.  See [`LockedMaps`] for what not to do
    /// while it is held.
    fn lock(self) -> LockedMaps<'r> {
        // SAFETY: `vts_init_shm_zone` allocates `shared` from this pool.
        unsafe { LockedMaps::new(&self.pool(), self.shared) }
    }

    /// Reports that something was not counted for lack of memory, once: every
    /// request to the same server fails the same way.
    fn log_full(self, mut maps: LockedMaps<'r>) {
        if std::mem::replace(&mut maps.full_logged, true) {
            return;
        }
        drop(maps);

        let log = ngx_cycle_log().as_ptr();
        let name = self.zone.shm.name;
        ngx_log_error!(
            NGX_LOG_ERR,
            log,
            "vts_zone \"{name}\" is full, new servers, upstream peers, caches \
             and status codes are not counted; increase its size"
        );
    }

    /// Reads the zone's usage.
    pub fn info(self) -> ShmInfo {
        let maps = self.lock();
        let used_node = maps.servers.iter().count()
            + maps.upstreams.iter().count()
            + maps.caches.iter().count()
            + maps.status_codes.iter().count();
        let pfree = self.pool().as_ref().pfree as u64;
        drop(maps);

        // SAFETY: nginx sets ngx_pagesize during startup and never changes it.
        let pagesize = unsafe { ngx_pagesize } as u64;

        ShmInfo {
            max_size: self.zone.shm.size as u64,
            free_size: pfree * pagesize,
            used_node: used_node as u64,
        }
    }

    /// Empties the status code counters unless they were counted under
    /// `measure`: they are classified by the codes it measures.
    pub fn clear_outdated_status_codes(self, measure: &MeasureStatusCodes) {
        let config = measure.fingerprint();
        let mut maps = self.lock();
        if maps.status_codes_config != config {
            maps.status_codes.clear();
            maps.status_codes_config = config;
        }
    }

    /// When the zone's counters started from zero.
    pub fn start_time_sec(self) -> u64 {
        self.shared.start_time_sec
    }

    /// Record one server-zone request, and with `slot` its status code as
    /// well.  Oversized keys (> `VTS_MAX_KEY_BYTES`) and out-of-memory
    /// inserts are dropped; the log says once that the zone is full.
    ///
    /// Both are counted under one lock, and [`Self::snapshot_servers`] reads
    /// both under one, so a scrape never sees a request in one map and not
    /// yet in the other.
    pub fn record_server(
        self,
        name: &str,
        status: u16,
        bytes_in: u64,
        bytes_out: u64,
        request_time_ms: u64,
        slot: Option<StatusCodeSlot>,
    ) {
        if name.is_empty() || name.len() > VTS_MAX_KEY_BYTES {
            return;
        }

        // Made before the lock is taken, to hold it for less long.
        let code_key = slot.map(|slot| join_key(name, &slot.label()));
        let now_ms = now_ms();

        let mut maps = self.lock();

        if let Some(entry) = maps.servers.get_mut(name.as_bytes()) {
            entry.last_seen_ms = now_ms;
            entry.update(status, bytes_in, bytes_out, request_time_ms);
        } else {
            let mut counters = ServerCounters::new();
            counters.last_seen_ms = now_ms;
            counters.update(status, bytes_in, bytes_out, request_time_ms);
            if !insert(&mut maps.servers, name.as_bytes(), counters) {
                return self.log_full(maps);
            }
        }

        if let Some(key) = code_key {
            if let Some(count) = maps.status_codes.get_mut(key.as_slice()) {
                *count += 1;
            } else if !insert(&mut maps.status_codes, &key, 1) {
                self.log_full(maps);
            }
        }
    }

    /// Record one upstream-server request.  Drops what
    /// [`Self::record_server`] drops.
    #[allow(clippy::too_many_arguments)]
    pub fn record_upstream(
        self,
        upstream: &str,
        server: &str,
        request_time_ms: u64,
        upstream_response_time_ms: u64,
        bytes_sent: u64,
        bytes_received: u64,
        status: u16,
    ) {
        if upstream.is_empty()
            || server.is_empty()
            || upstream.len() > VTS_MAX_KEY_BYTES
            || server.len() > VTS_MAX_KEY_BYTES
        {
            return;
        }

        let key = join_key(upstream, server);
        let now_ms = now_ms();
        let mut maps = self.lock();

        if let Some(entry) = maps.upstreams.get_mut(key.as_slice()) {
            entry.last_seen_ms = now_ms;
            entry.update(
                request_time_ms,
                upstream_response_time_ms,
                bytes_sent,
                bytes_received,
                status,
            );
            return;
        }

        let mut counters = UpstreamCounters::new();
        counters.last_seen_ms = now_ms;
        counters.update(
            request_time_ms,
            upstream_response_time_ms,
            bytes_sent,
            bytes_received,
            status,
        );
        if !insert(&mut maps.upstreams, &key, counters) {
            self.log_full(maps);
        }
    }

    /// Removes the counters of the server zones that are not in `present`, those
    /// of the configuration, and have neither been there nor been used for
    /// `keep_ms`.
    ///
    /// What they counted moves to [`SUM_KEY`], so that the sum of all zones does
    /// not go down.  Prometheus would take that for a restart, and add the whole
    /// sum to its rate.
    pub fn expire_servers(self, present: &HashSet<&str>, keep_ms: ngx_msec_t) {
        let now_ms = now_ms();

        let mut maps = self.lock();
        let mut expired = HashSet::new();

        for (key, entry) in maps.servers.iter_mut() {
            let is_present =
                std::str::from_utf8(key.as_bytes()).is_ok_and(|name| present.contains(name));
            if is_present {
                entry.last_seen_ms = now_ms;
            } else if key.as_bytes() != SUM_KEY.as_bytes()
                && is_expired(entry.last_seen_ms, now_ms, keep_ms)
            {
                expired.insert(key.as_bytes().to_vec());
            }
        }

        if expired.is_empty() {
            return;
        }

        let code_keys: Vec<Vec<u8>> = maps
            .status_codes
            .iter()
            .map(|(key, _)| key.as_bytes())
            .filter(|key| split_key(key).is_some_and(|(server, _)| expired.contains(server)))
            .map(<[u8]>::to_vec)
            .collect();

        // Everything is removed before anything is added, so that there is room
        // for the sum in a zone that was full.
        let mut removed = ServerCounters::new();
        for key in &expired {
            if let Some(counters) = maps.servers.remove(key.as_slice()) {
                removed.merge(&counters);
            }
        }
        let mut removed_codes: HashMap<Vec<u8>, u64> = HashMap::new();
        for key in &code_keys {
            if let (Some((_, code)), Some(count)) =
                (split_key(key), maps.status_codes.remove(key.as_slice()))
            {
                let sum_key = [SUM_KEY.as_bytes(), code].join(&0);
                *removed_codes.entry(sum_key).or_insert(0) += count;
            }
        }

        // There is room again: if the zone fills up once more, say so.
        maps.full_logged = false;

        if let Some(sum) = maps.servers.get_mut(SUM_KEY.as_bytes()) {
            sum.merge(&removed);
        } else if !insert(&mut maps.servers, SUM_KEY.as_bytes(), removed) {
            return self.log_full(maps);
        }
        for (key, count) in removed_codes {
            if let Some(sum) = maps.status_codes.get_mut(key.as_slice()) {
                *sum += count;
            } else if !insert(&mut maps.status_codes, &key, count) {
                return self.log_full(maps);
            }
        }
    }

    /// Removes the counters of the peers that are not in `peers`, the peers of
    /// all groups, and have neither been there nor been used for `keep_ms`.
    pub fn expire_upstreams(
        self,
        peers: &HashMap<(String, String), PeerState>,
        keep_ms: ngx_msec_t,
    ) {
        // Made before the lock is taken, to hold it for less long.
        let present: HashSet<Vec<u8>> = peers
            .keys()
            .map(|(upstream, server)| join_key(upstream, server))
            .collect();
        let now_ms = now_ms();

        let mut maps = self.lock();
        let mut expired = Vec::new();

        for (key, entry) in maps.upstreams.iter_mut() {
            if present.contains(key.as_bytes()) {
                entry.last_seen_ms = now_ms;
            } else if is_expired(entry.last_seen_ms, now_ms, keep_ms) {
                expired.push(key.as_bytes().to_vec());
            }
        }

        for key in &expired {
            maps.upstreams.remove(key.as_slice());
        }

        if !expired.is_empty() {
            // There is room again: if the zone fills up once more, say so.
            maps.full_logged = false;
        }
    }

    /// Record one cache-status observation.  Drops what
    /// [`Self::record_server`] drops.
    pub fn record_cache(self, cache: &str, status: u8) {
        if cache.is_empty() || cache.len() > VTS_MAX_KEY_BYTES {
            return;
        }

        let mut maps = self.lock();

        if let Some(entry) = maps.caches.get_mut(cache.as_bytes()) {
            entry.update(status);
            return;
        }

        let mut counters = CacheCounters::new();
        counters.update(status);
        if !insert(&mut maps.caches, cache.as_bytes(), counters) {
            self.log_full(maps);
        }
    }

    /// Materialize all server-zone counters into the format the Prometheus
    /// formatter expects.
    pub fn snapshot_servers(self) -> HashMap<String, VtsServerStats> {
        let maps = self.lock();
        let mut servers =
            build_server_snapshot(maps.servers.iter().map(|(k, v)| (k.as_bytes(), v)));
        merge_status_code_snapshot(
            &mut servers,
            maps.status_codes.iter().map(|(k, v)| (k.as_bytes(), *v)),
        );
        servers
    }

    /// Materialize upstream counters grouped by upstream name.
    pub fn snapshot_upstreams(self) -> HashMap<String, UpstreamZone> {
        let maps = self.lock();
        build_upstream_snapshot(maps.upstreams.iter().map(|(k, v)| (k.as_bytes(), v)))
    }

    /// Materialize all cache-zone counters into the format the Prometheus
    /// formatter expects.
    pub fn snapshot_caches(self) -> HashMap<String, CacheZoneStats> {
        let maps = self.lock();
        build_cache_snapshot(maps.caches.iter().map(|(k, v)| (k.as_bytes(), v)))
    }
}

/// The same methods for the unit tests, where nothing can call them.
#[cfg(test)]
impl SharedZone<'_> {
    pub fn info(self) -> ShmInfo {
        match self.0 {}
    }

    pub fn start_time_sec(self) -> u64 {
        match self.0 {}
    }

    pub fn record_server(self, _: &str, _: u16, _: u64, _: u64, _: u64, _: Option<StatusCodeSlot>) {
        match self.0 {}
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_upstream(self, _: &str, _: &str, _: u64, _: u64, _: u64, _: u64, _: u16) {
        match self.0 {}
    }

    pub fn record_cache(self, _: &str, _: u8) {
        match self.0 {}
    }

    pub fn snapshot_servers(self) -> HashMap<String, VtsServerStats> {
        match self.0 {}
    }

    pub fn snapshot_upstreams(self) -> HashMap<String, UpstreamZone> {
        match self.0 {}
    }

    pub fn snapshot_caches(self) -> HashMap<String, CacheZoneStats> {
        match self.0 {}
    }
}

/// Build the Prometheus-side server map from any iterator of
/// `(key_bytes, counters)` pairs.  Used by both the production slab path
/// and the unit tests (with plain heap-allocated maps).
fn build_server_snapshot<'a, I>(entries: I) -> HashMap<String, VtsServerStats>
where
    I: IntoIterator<Item = (&'a [u8], &'a ServerCounters)>,
{
    let mut out = HashMap::new();
    for (key_bytes, counters) in entries {
        if let Ok(name) = std::str::from_utf8(key_bytes) {
            out.insert(name.to_string(), (*counters).into_stats());
        }
    }
    out
}

/// Attach the per-code counts to the zones `build_server_snapshot` built,
/// from any iterator of `("server\0code" bytes, count)` pairs.  A count
/// whose zone is missing (its insert failed for lack of room) is dropped
/// rather than reported against a zone with no requests.
fn merge_status_code_snapshot<'a, I>(servers: &mut HashMap<String, VtsServerStats>, entries: I)
where
    I: IntoIterator<Item = (&'a [u8], u64)>,
{
    for (key_bytes, count) in entries {
        let Some((server_bytes, label_bytes)) = split_key(key_bytes) else {
            continue;
        };
        let (Ok(server), Ok(label)) = (
            std::str::from_utf8(server_bytes),
            std::str::from_utf8(label_bytes),
        ) else {
            continue;
        };
        let (Some(stats), Some(slot)) =
            (servers.get_mut(server), StatusCodeSlot::from_label(label))
        else {
            continue;
        };
        stats.status_codes.insert(slot, count);
    }
}

/// Build the Prometheus-side upstream map from any iterator of
/// `(key_bytes, counters)` pairs.  See [`build_server_snapshot`].
fn build_upstream_snapshot<'a, I>(entries: I) -> HashMap<String, UpstreamZone>
where
    I: IntoIterator<Item = (&'a [u8], &'a UpstreamCounters)>,
{
    let mut out: HashMap<String, UpstreamZone> = HashMap::new();
    for (key_bytes, counters) in entries {
        let Some((upstream_bytes, server_bytes)) = split_key(key_bytes) else {
            continue;
        };
        let Ok(upstream) = std::str::from_utf8(upstream_bytes) else {
            continue;
        };
        let Ok(server) = std::str::from_utf8(server_bytes) else {
            continue;
        };
        let zone = out
            .entry(upstream.to_string())
            .or_insert_with(|| UpstreamZone::new(upstream));
        zone.servers
            .insert(server.to_string(), (*counters).into_stats(server));
    }
    out
}

/// Build the Prometheus-side cache map from any iterator of
/// `(zone_name_bytes, counters)` pairs.
fn build_cache_snapshot<'a, I>(entries: I) -> HashMap<String, CacheZoneStats>
where
    I: IntoIterator<Item = (&'a [u8], &'a CacheCounters)>,
{
    let mut out = HashMap::new();
    for (key_bytes, counters) in entries {
        if let Ok(zone) = std::str::from_utf8(key_bytes) {
            out.insert(zone.to_string(), (*counters).into_stats(zone));
        }
    }
    out
}

/// Builds the empty state of a new zone in its slab pool.
#[cfg(not(test))]
fn new_shared(pool: &SlabPool) -> Result<NonNull<VtsShared>, AllocError> {
    let _lock = pool.lock();
    // SAFETY: the mutex is held until this returns, and from then on the maps
    // are reached only through `LockedMaps`, which holds it as well.
    let held = unsafe { HeldSlabPool::new(pool) };
    let maps = VtsMaps {
        servers: RbTreeMap::try_new_in(held.clone())?,
        upstreams: RbTreeMap::try_new_in(held.clone())?,
        caches: RbTreeMap::try_new_in(held.clone())?,
        status_codes: RbTreeMap::try_new_in(held.clone())?,
        status_codes_config: MeasureStatusCodes::Off.fingerprint(),
        full_logged: false,
    };
    let shared = VtsShared {
        maps: UnsafeCell::new(maps),
        start_time_sec: ngx_time() as u64,
    };
    allocate(shared, &held)
}

/// Shared-memory zone initialization callback.
///
/// Called by nginx exactly once per cycle (in the master, before workers
/// fork).  On reload the slab pool's `data` field still points at the
/// previous cycle's `VtsShared`, so we hand that pointer on;
/// otherwise we allocate empty `RbTreeMap`s and a fresh `VtsShared`
/// from the slab pool itself.
///
/// # Safety
///
/// Invoked by nginx via the function pointer stored in `shm_zone->init`.
/// `shm_zone` is a valid pointer; `data` is either NULL on initial start
/// or a pointer carried over from the previous cycle (we re-discover the
/// shared state from the slab pool either way, so we don't need it).
#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn vts_init_shm_zone(
    shm_zone: *mut ngx_shm_zone_t,
    _data: *mut c_void,
) -> ngx_int_t {
    if shm_zone.is_null() {
        return NGX_ERROR;
    }
    let shm_zone_ref = &mut *shm_zone;

    let Some(mut alloc) = SlabPool::from_shm_zone(shm_zone_ref) else {
        return NGX_ERROR;
    };

    // The slab pool's `data` field lives in the shared memory itself, so
    // it survives a reload as long as nginx reuses the zone (same name,
    // size and tag).  Non-null means a previous cycle already built the
    // shared state — hand the pointer on.  A binary upgrade does
    // not get here: the zone is an anonymous mapping that the exec'd
    // master does not inherit, so counters start from zero.
    let existing = alloc.as_mut().data as *mut VtsShared;
    if !existing.is_null() {
        // Workers of the previous cycle are still counting, and go on with
        // that if this reload fails, so the counters have to stay.
        LockedMaps::new(&alloc, &*existing).full_logged = false;
        shm_zone_ref.data = existing as *mut c_void;
        return NGX_OK;
    }

    // By default the slab logs each allocation that fails, which would be a
    // line for every request that a full zone cannot count.  `log_full`
    // reports it instead.
    alloc.as_mut().set_log_nomem(0);

    // First time: create empty maps inside the slab pool and store them
    // inside a `VtsShared` allocated from the same pool.
    let Ok(shared) = new_shared(&alloc) else {
        return NGX_ERROR;
    };

    shm_zone_ref.data = shared.as_ptr().cast();
    alloc.as_mut().data = shared.as_ptr().cast();

    NGX_OK
}

/// Test-only stub.  Tests never invoke this; provided so the symbol
/// exists if anything else in the build references it.
#[cfg(test)]
#[no_mangle]
pub unsafe extern "C" fn vts_init_shm_zone(
    _shm_zone: *mut ngx_shm_zone_t,
    _data: *mut c_void,
) -> ngx_int_t {
    NGX_ERROR
}

#[cfg(test)]
mod tests {
    //! Unit tests exercise the pieces that don't require nginx's C-side
    //! rbtree symbols: counter accumulation, key encoding, and the
    //! snapshot conversion from `(&[u8], &Counters)` pairs into the
    //! Prometheus-side structs.  The full slab-pool + `RbTreeMap` path is
    //! covered by integration tests run against an actual nginx process.

    use super::*;

    #[test]
    fn merging_servers_gives_what_one_would_have_counted() {
        let samples = [(200, 30), (404, 7), (101, 2_000), (302, 0), (500, 60_000)];
        let count = |samples: &[(u16, u64)]| {
            let mut counters = ServerCounters::new();
            for &(status, time_ms) in samples {
                counters.update(status, 10, 20, time_ms);
            }
            counters
        };
        let mut first = count(&samples[..2]);
        let second = count(&samples[2..]);
        let both = count(&samples);

        first.merge(&second);
        assert_eq!(format!("{first:?}"), format!("{both:?}"));

        // Nothing was counted, so there is no shortest request either.
        first.merge(&ServerCounters::new());
        assert_eq!(format!("{first:?}"), format!("{both:?}"));
    }

    #[test]
    fn server_counters_accumulate_correctly() {
        let mut c = ServerCounters::new();
        c.update(200, 100, 1000, 50);
        c.update(200, 200, 2000, 70);
        c.update(404, 50, 80, 10);

        assert_eq!(c.requests, 3);
        assert_eq!(c.bytes_in, 350);
        assert_eq!(c.bytes_out, 3080);
        assert_eq!(c.status_2xx, 2);
        assert_eq!(c.status_4xx, 1);
        assert_eq!(c.request_time_max_ms, 70);
        assert_eq!(c.request_time_min_ms, 10);
        assert_eq!(c.request_time_total_ms, 130);
    }

    #[test]
    fn server_counters_status_buckets_cover_all_classes() {
        let mut c = ServerCounters::new();
        for status in [101u16, 204, 304, 404, 503, 600] {
            c.update(status, 0, 0, 0);
        }
        assert_eq!(c.status_1xx, 1);
        assert_eq!(c.status_2xx, 1);
        assert_eq!(c.status_3xx, 1);
        assert_eq!(c.status_4xx, 1);
        assert_eq!(c.status_5xx, 1);
        // 600 is outside the documented range and is ignored.
        assert_eq!(c.requests, 6);
    }

    #[test]
    fn server_counters_into_stats_handles_unset_min() {
        let c = ServerCounters::new();
        let stats = c.into_stats();
        assert_eq!(stats.requests, 0);
        // Unset sentinel must surface as 0.0, not the f64 of u64::MAX.
        assert_eq!(stats.request_times.min_sec, 0.0);
        assert_eq!(stats.request_times.avg_sec, 0.0);
    }

    #[test]
    fn server_counters_request_buckets_track_distribution() {
        let mut c = ServerCounters::new();
        // Samples (ms): 3, 7, 30, 75, 600, 50_000 — same distribution
        // as the upstream histogram test, so we exercise the same
        // bucket layout from the server side.
        for sample in [3u64, 7, 30, 75, 600, 50_000] {
            c.update(200, 0, 0, sample);
        }

        assert_eq!(c.requests, 6); // all 6 user requests counted
        assert_eq!(c.request_buckets[0], 1); // le=5    → {3}
        assert_eq!(c.request_buckets[1], 2); // le=10   → {3,7}
        assert_eq!(c.request_buckets[2], 2); // le=25   → {3,7}
        assert_eq!(c.request_buckets[3], 3); // le=50   → {3,7,30}
        assert_eq!(c.request_buckets[4], 4); // le=100  → {3,7,30,75}
        assert_eq!(c.request_buckets[5], 4); // le=250
        assert_eq!(c.request_buckets[6], 4); // le=500
        assert_eq!(c.request_buckets[7], 5); // le=1000 → +600
        assert_eq!(c.request_buckets[8], 5); // le=2500
        assert_eq!(c.request_buckets[9], 5); // le=5000
        assert_eq!(c.request_buckets[10], 5); // le=10000
                                              // 50_000 only shows up in the implicit +Inf bucket (= requests = 6).
    }

    #[test]
    fn upstream_counters_expire_after_the_peer_was_last_seen() {
        let mut c = UpstreamCounters::new();
        c.last_seen_ms = 1_000;
        assert!(!is_expired(c.last_seen_ms, 5_999, 5_000));
        assert!(is_expired(c.last_seen_ms, 6_000, 5_000));
        // Seen by a worker whose clock is ahead.
        assert!(!is_expired(c.last_seen_ms, 999, 5_000));
        // `ngx_current_msec` wraps around.
        c.last_seen_ms = ngx_msec_t::MAX - 99;
        assert!(!is_expired(c.last_seen_ms, 4_899, 5_000));
        assert!(is_expired(c.last_seen_ms, 4_900, 5_000));
    }

    #[test]
    fn upstream_counters_accumulate_correctly() {
        let mut c = UpstreamCounters::new();
        c.update(100, 50, 1000, 500, 200);
        c.update(120, 60, 1200, 600, 200);
        c.update(150, 70, 1500, 700, 404);

        assert_eq!(c.request_counter, 3);
        assert_eq!(c.bytes_received, 1800);
        assert_eq!(c.bytes_sent, 3700);
        assert_eq!(c.status_2xx, 2);
        assert_eq!(c.status_4xx, 1);
        assert_eq!(c.request_time_total_ms, 370);
        assert_eq!(c.request_time_counter, 3);
        assert_eq!(c.response_time_total_ms, 180);
        assert_eq!(c.response_time_counter, 3);
    }

    #[test]
    fn upstream_counters_average_counts_0_ms() {
        let mut c = UpstreamCounters::new();
        c.update(0, 0, 100, 50, 200);
        c.update(50, 0, 100, 50, 200);
        c.update(0, 30, 100, 50, 200);

        assert_eq!(c.request_counter, 3);
        assert_eq!(c.request_time_counter, 3);
        assert_eq!(c.request_time_total_ms, 50);
        // response_time counts every sample including 0 (sub-ms is a
        // real measurement on fast upstreams).
        assert_eq!(c.response_time_counter, 3);
        assert_eq!(c.response_time_total_ms, 30);
        // The two 0ms samples land in every bucket starting at le=5,
        // the 30ms sample lands in le=50 and above.
        assert_eq!(c.response_buckets[0], 2); // le=5    → two 0ms
        assert_eq!(c.response_buckets[2], 2); // le=25   → still two
        assert_eq!(c.response_buckets[3], 3); // le=50   → +30ms
        assert_eq!(c.response_buckets[10], 3); // le=10000
    }

    #[test]
    fn upstream_counters_request_buckets_track_distribution() {
        let mut c = UpstreamCounters::new();
        // Same samples as the response-side test below, plus a 0 ms one.
        for sample in [0u64, 3, 7, 30, 75, 600, 50_000] {
            c.update(sample, 0, 0, 0, 200);
        }

        assert_eq!(c.request_counter, 7);
        assert_eq!(c.request_time_counter, 7);
        assert_eq!(c.request_buckets[0], 2); // le=5    → {0,3}
        assert_eq!(c.request_buckets[1], 3); // le=10   → {0,3,7}
        assert_eq!(c.request_buckets[3], 4); // le=50   → +30
        assert_eq!(c.request_buckets[4], 5); // le=100  → +75
        assert_eq!(c.request_buckets[7], 6); // le=1000 → +600
        assert_eq!(c.request_buckets[10], 6); // le=10000; 50_000 only in +Inf
        assert_eq!(c.into_stats("s").request_buckets, c.request_buckets);
    }

    #[test]
    fn upstream_counters_response_buckets_track_distribution() {
        let mut c = UpstreamCounters::new();
        // Samples (ms): 3, 7, 30, 75, 600, 50_000
        //   - 3      ≤ 5     → all 11 buckets
        //   - 7      ≤ 10    → buckets 1..=10
        //   - 30     ≤ 50    → buckets 3..=10
        //   - 75     ≤ 100   → buckets 4..=10
        //   - 600    ≤ 1000  → buckets 7..=10
        //   - 50_000 > 10000 → no bucket (only +Inf/count)
        for sample in [3u64, 7, 30, 75, 600, 50_000] {
            c.update(0, sample, 0, 0, 200);
        }

        assert_eq!(c.response_time_counter, 6); // all samples counted
        assert_eq!(c.response_buckets[0], 1); // le=5    → {3}
        assert_eq!(c.response_buckets[1], 2); // le=10   → {3,7}
        assert_eq!(c.response_buckets[2], 2); // le=25   → {3,7}
        assert_eq!(c.response_buckets[3], 3); // le=50   → {3,7,30}
        assert_eq!(c.response_buckets[4], 4); // le=100  → {3,7,30,75}
        assert_eq!(c.response_buckets[5], 4); // le=250
        assert_eq!(c.response_buckets[6], 4); // le=500
        assert_eq!(c.response_buckets[7], 5); // le=1000 → +600
        assert_eq!(c.response_buckets[8], 5); // le=2500
        assert_eq!(c.response_buckets[9], 5); // le=5000
        assert_eq!(c.response_buckets[10], 5); // le=10000
                                               // 50_000 only shows up in +Inf (== response_time_counter == 6).
    }

    #[test]
    fn upstream_key_round_trip() {
        let key = join_key("backend", "10.0.0.1:80");
        let (u, s) = split_key(&key).unwrap();
        assert_eq!(u, b"backend");
        assert_eq!(s, b"10.0.0.1:80");
    }

    #[test]
    fn split_upstream_key_rejects_missing_separator() {
        // No NUL byte — caller should reject.
        assert!(split_key(b"no-nul-here").is_none());
    }

    #[test]
    fn build_server_snapshot_converts_entries() {
        let mut c1 = ServerCounters::new();
        c1.update(200, 100, 1000, 50);
        c1.update(200, 200, 2000, 70);
        c1.update(404, 50, 80, 10);
        let mut c2 = ServerCounters::new();
        c2.update(200, 300, 4000, 30);

        let entries: Vec<(&[u8], &ServerCounters)> = vec![
            (b"example.com".as_ref(), &c1),
            (b"api.example.com".as_ref(), &c2),
        ];
        let snap = build_server_snapshot(entries);
        assert_eq!(snap.len(), 2);

        let s = snap.get("example.com").unwrap();
        assert_eq!(s.requests, 3);
        assert_eq!(s.bytes_in, 350);
        assert_eq!(s.bytes_out, 3080);
        assert_eq!(s.responses.status_2xx, 2);
        assert_eq!(s.responses.status_4xx, 1);
        assert_eq!(s.request_times.max_sec, 0.070);
        assert_eq!(s.request_times.min_sec, 0.010);
        assert!((s.request_times.avg_sec - (130.0 / 3.0 / 1000.0)).abs() < 1e-9);

        let api = snap.get("api.example.com").unwrap();
        assert_eq!(api.requests, 1);
    }

    #[test]
    fn merge_status_code_snapshot_attaches_codes_to_their_zone() {
        let mut c = ServerCounters::new();
        c.update(200, 0, 0, 0);
        let mut snap = build_server_snapshot(vec![(b"example.com".as_ref(), &c)]);

        let k404 = join_key("example.com", "404");
        let kother = join_key("example.com", "other");
        let kgone = join_key("gone.example.com", "200");
        let entries: Vec<(&[u8], u64)> = vec![
            (k404.as_slice(), 3),
            (kother.as_slice(), 2),
            (kgone.as_slice(), 9),
            (b"no-separator".as_ref(), 1),
        ];
        merge_status_code_snapshot(&mut snap, entries);

        assert_eq!(snap.len(), 1, "a code does not create a zone");
        let codes = &snap["example.com"].status_codes;
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[&StatusCodeSlot::Code(404)], 3);
        assert_eq!(codes[&StatusCodeSlot::Other], 2);
    }

    #[test]
    fn build_upstream_snapshot_groups_by_upstream_name() {
        let mut c_be1 = UpstreamCounters::new();
        c_be1.update(100, 50, 1000, 500, 200);
        c_be1.update(120, 60, 1200, 600, 200);
        c_be1.update(150, 70, 1500, 700, 404);
        let mut c_be2 = UpstreamCounters::new();
        c_be2.update(200, 80, 2000, 800, 500);
        let mut c_api = UpstreamCounters::new();
        c_api.update(80, 40, 800, 400, 200);

        let k_be1 = join_key("backend", "10.0.0.1:80");
        let k_be2 = join_key("backend", "10.0.0.2:80");
        let k_api = join_key("api", "10.0.1.1:8080");

        let entries: Vec<(&[u8], &UpstreamCounters)> = vec![
            (k_be1.as_slice(), &c_be1),
            (k_be2.as_slice(), &c_be2),
            (k_api.as_slice(), &c_api),
        ];
        let snap = build_upstream_snapshot(entries);
        assert_eq!(snap.len(), 2);

        let backend = snap.get("backend").unwrap();
        assert_eq!(backend.servers.len(), 2);

        let s1 = backend.servers.get("10.0.0.1:80").unwrap();
        assert_eq!(s1.request_counter, 3);
        assert_eq!(s1.bytes_received, 1800);
        assert_eq!(s1.bytes_sent, 3700);
        assert_eq!(s1.responses.status_2xx, 2);
        assert_eq!(s1.responses.status_4xx, 1);
        assert_eq!(s1.request_time_total_ms, 370);
        assert_eq!(s1.request_time_counter, 3);
        // 50, 60, 70 ms — all fall under le=100 (idx 4) and above.
        assert_eq!(s1.response_buckets[3], 1); // le=50  → {50}
        assert_eq!(s1.response_buckets[4], 3); // le=100 → {50,60,70}

        let s2 = backend.servers.get("10.0.0.2:80").unwrap();
        assert_eq!(s2.request_counter, 1);
        assert_eq!(s2.responses.status_5xx, 1);

        let api = snap.get("api").unwrap();
        assert_eq!(api.servers.len(), 1);
    }

    #[test]
    fn build_upstream_snapshot_skips_malformed_keys() {
        let counters = UpstreamCounters::new();
        let entries: Vec<(&[u8], &UpstreamCounters)> = vec![(b"no-nul".as_ref(), &counters)];
        let snap = build_upstream_snapshot(entries);
        assert!(snap.is_empty());
    }

    #[test]
    fn cache_counters_accumulate_correctly() {
        let mut c = CacheCounters::new();
        // Two HITs, one MISS, one BYPASS, one EXPIRED.
        c.update(7);
        c.update(7);
        c.update(1);
        c.update(2);
        c.update(3);

        assert_eq!(c.hit, 2);
        assert_eq!(c.miss, 1);
        assert_eq!(c.bypass, 1);
        assert_eq!(c.expired, 1);
        assert_eq!(c.stale, 0);
        assert_eq!(c.updating, 0);
        assert_eq!(c.revalidated, 0);
        assert_eq!(c.scarce, 0);
    }

    #[test]
    fn cache_counters_cover_all_variants() {
        let mut c = CacheCounters::new();
        for status in 1u8..=8 {
            c.update(status);
        }
        assert_eq!(c.miss, 1);
        assert_eq!(c.bypass, 1);
        assert_eq!(c.expired, 1);
        assert_eq!(c.stale, 1);
        assert_eq!(c.updating, 1);
        assert_eq!(c.revalidated, 1);
        assert_eq!(c.hit, 1);
        assert_eq!(c.scarce, 1);
    }

    #[test]
    fn cache_counters_ignore_unknown_status() {
        let mut c = CacheCounters::new();
        c.update(0); // "no cache" sentinel
        c.update(9); // out-of-range
        c.update(7); // HIT
        assert_eq!(c.hit, 1);
        // No other counter incremented.
        assert_eq!(
            c.miss + c.bypass + c.expired + c.stale + c.updating + c.revalidated + c.scarce,
            0
        );
    }

    #[test]
    fn cache_counters_into_stats() {
        let mut c = CacheCounters::new();
        c.update(7);
        c.update(7);
        c.update(1);
        c.update(2);

        let stats = c.into_stats("my_cache");
        assert_eq!(stats.name, "my_cache");
        assert_eq!(stats.cache.hit, 2);
        assert_eq!(stats.cache.miss, 1);
        assert_eq!(stats.cache.bypass, 1);
        assert_eq!(stats.cache.total_requests(), 4);
        assert_eq!(stats.cache.hit_ratio(), 50.0);
    }

    #[test]
    fn build_cache_snapshot_converts_entries() {
        let mut c1 = CacheCounters::new();
        c1.update(7);
        c1.update(7);
        c1.update(1);
        let mut c2 = CacheCounters::new();
        c2.update(2);
        c2.update(2);

        let entries: Vec<(&[u8], &CacheCounters)> =
            vec![(b"static".as_ref(), &c1), (b"api".as_ref(), &c2)];
        let snap = build_cache_snapshot(entries);
        assert_eq!(snap.len(), 2);

        let s = snap.get("static").unwrap();
        assert_eq!(s.name, "static");
        assert_eq!(s.cache.hit, 2);
        assert_eq!(s.cache.miss, 1);

        let a = snap.get("api").unwrap();
        assert_eq!(a.cache.bypass, 2);
        assert_eq!(a.cache.hit, 0);
    }

    #[test]
    fn build_cache_snapshot_skips_non_utf8_keys() {
        let counters = CacheCounters::new();
        let bad: Vec<(&[u8], &CacheCounters)> = vec![(&[0xFF, 0xFE][..], &counters)];
        let snap = build_cache_snapshot(bad);
        assert!(snap.is_empty());
    }
}
