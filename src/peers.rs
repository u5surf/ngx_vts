//! Reading the peers an upstream group holds.
//!
//! The counters elsewhere come from `r->upstream_states`, which only says what
//! a request did. It cannot say whether a peer is currently taken out of
//! rotation, and it never mentions a peer that has served nothing. Both of
//! those come from the group itself, so this walks `uscf->peer.data`.
//!
//! This is what `nginx_vts_upstream_server_up` needs. Before it existed the
//! gauge read 1 for every peer including ones nothing was listening on, since
//! nothing ever set the flag it was derived from.

#[cfg(not(test))]
use std::collections::HashMap;

#[cfg(not(test))]
use ngx::core::SlabPool;
#[cfg(not(test))]
use ngx::ffi::{ngx_http_upstream_rr_peers_t, ngx_http_upstream_srv_conf_t};
#[cfg(not(test))]
use ngx::http::{HttpModuleConfExt, HttpModuleMainConf, NgxHttpUpstreamModule};

/// What the group says about one of its peers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerState {
    /// Out of rotation: either configured `down`, or failed often enough that
    /// nginx has taken it out for now.
    pub down: bool,
    /// Declared with the `backup` parameter.
    pub backup: bool,
    /// The `weight` parameter.
    pub weight: i64,
    /// The `max_fails` parameter. Zero turns failure counting off.
    pub max_fails: u64,
    /// Failures counted within the current `fail_timeout`.
    pub fails: u64,
}

impl PeerState {
    /// Adds another entry of the same group with the same address. They share
    /// a series, which is up if nginx can pick either of them. The rest stays
    /// that of the first.
    pub fn merge(&mut self, other: &PeerState) {
        self.down &= other.down;
    }
}

/// Every peer of every upstream group, keyed by `(group, peer address)`.
///
/// `conf` is a request or a cycle. Returns an empty map when the upstream
/// module is not configured, which is the case for a server that proxies
/// nothing.
#[cfg(not(test))]
pub fn collect(conf: &impl HttpModuleConfExt) -> HashMap<(String, String), PeerState> {
    let mut out = HashMap::new();

    let Some(umcf) = NgxHttpUpstreamModule::main_conf(conf) else {
        return out;
    };

    // SAFETY: `upstreams` is an array of `ngx_http_upstream_srv_conf_t *`
    // built during configuration and not written again.
    let uscfp: &[*mut ngx_http_upstream_srv_conf_t] = unsafe { umcf.upstreams.as_slice() };

    for &uscf in uscfp {
        // SAFETY: the array holds valid pointers for the life of the cycle.
        let Some(uscf) = (unsafe { uscf.as_ref() }) else {
            continue;
        };

        let group = String::from_utf8_lossy(uscf.host.as_bytes()).into_owned();

        let peers = uscf.peer.data as *mut ngx_http_upstream_rr_peers_t;
        // Set by `ngx_http_upstream_init_round_robin`, which every balancer of
        // nginx itself builds on.
        if peers.is_null() {
            continue;
        }

        // The peers of a group with a `zone` are in shared memory, where
        // another worker can remove one while this reads it. That worker would
        // hold `peers->rwlock`, but nginx does not release a rwlock when its
        // holder dies: every worker that then picks a peer of the group would
        // wait for good. It does release the mutex of the zone's slab pool,
        // and that is enough to read the list:
        //
        // - A peer is freed under the mutex, after it is unlinked, so one that
        //   is reached here stays valid until the mutex is released.
        // - A new peer is linked after its name is written, and nginx takes
        //   the mutex in between, to allocate `peer->server`. So a peer that
        //   is reached here has its name.
        //
        // The numbers can change meanwhile, as they do under a read lock.
        //
        // SAFETY: nginx maps the zone before it starts the workers, and keeps
        // it for as long as the configuration of the request.
        let pool = unsafe {
            uscf.shm_zone
                .as_ref()
                .and_then(|z| SlabPool::from_shm_zone(z))
        };
        let lock = pool.as_ref().map(SlabPool::lock);

        // SAFETY: the mutex is held if the peers are in shared memory.
        unsafe { collect_group(&group, peers, &mut out) };

        drop(lock);
    }

    out
}

/// Walks one group's primary list and then its backup list.
///
/// # Safety
///
/// For peers in shared memory, the caller holds the mutex of their slab pool.
#[cfg(not(test))]
unsafe fn collect_group(
    group: &str,
    peers: *const ngx_http_upstream_rr_peers_t,
    out: &mut HashMap<(String, String), PeerState>,
) {
    let mut list = peers;
    let mut backup = false;

    // Raw pointers and volatile reads, because other workers write to all of
    // this meanwhile.
    while !list.is_null() {
        let mut peer = (&raw const (*list).peer).read_volatile();

        while !peer.is_null() {
            let name = ngx::core::NgxStr::from_ngx_str((*peer).name)
                .to_string_lossy()
                .into_owned();
            let max_fails = (&raw const (*peer).max_fails).read_volatile();
            let fails = (&raw const (*peer).fails).read_volatile();

            // What the original module derives, and for the same reason: a
            // peer is out either because the configuration says so, or because
            // nginx has counted enough failures to take it out. max_fails 0
            // turns the counting off, so the comparison has to be guarded --
            // without it `0 >= 0` holds from the first request and every such
            // peer reads as down.
            let down = (&raw const (*peer).down).read_volatile() != 0
                || (max_fails != 0 && fails >= max_fails);

            let state = PeerState {
                down,
                backup,
                weight: (&raw const (*peer).weight).read_volatile() as i64,
                max_fails: max_fails as u64,
                fails: fails as u64,
            };
            out.entry((group.to_owned(), name))
                .and_modify(|first| first.merge(&state))
                .or_insert(state);

            peer = (&raw const (*peer).next).read_volatile();
        }

        // The backup list, or null. Set once, before the workers start.
        list = (*list).next;
        backup = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_listed_twice_is_up_if_either_is() {
        for (first, second, down) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let peer = |down| PeerState {
                down,
                backup: false,
                weight: 1,
                max_fails: 1,
                fails: 0,
            };
            let mut state = peer(first);
            state.merge(&peer(second));
            assert_eq!(state, peer(down), "{first} and {second}");
        }
    }
}
