//! Which upstream the attempts of a request were made for, and which caches it
//! has used.
//!
//! `error_page` and `X-Accel-Redirect` can send a request on to a location with
//! another `proxy_pass`. nginx then lists the attempts at both upstreams
//! together, but only keeps the name of the last one, and only the result of the
//! last cache. So the earlier ones are noted here in time, until the request is
//! logged.
//!
//! This is not in the module context of the request, because nginx clears that
//! on every redirect.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// By address of the request. Only requests that were redirected after they had
/// been to an upstream have an entry.
static REDIRECTED: Mutex<BTreeMap<usize, Earlier>> = Mutex::new(BTreeMap::new());

/// What a request did before its last redirect.
#[derive(Debug, Default, PartialEq)]
pub struct Earlier {
    /// The upstreams of the attempts, in order: how many attempts there were
    /// when the redirect came, and the upstream of those not covered by the
    /// entry before. `None` is one that is not to be counted.
    upstreams: Vec<(usize, Option<String>)>,
    /// The caches: the address of the `ngx_http_upstream_t`, which stays the
    /// same until another upstream starts, the name and the cache status.
    caches: Vec<(usize, String, u8)>,
}

impl Earlier {
    /// Notes that the attempts up to `attempts`, as far as they have no
    /// upstream yet, were made for `upstream`.
    fn add(&mut self, attempts: usize, upstream: Option<&str>) {
        if attempts > self.upstreams.last().map_or(0, |(end, _)| *end) {
            self.upstreams.push((attempts, upstream.map(str::to_owned)));
        }
    }

    /// The upstream of the attempt at `index`, or `last`, that of the request
    /// now, if the attempt was made after the last redirect.
    pub fn upstream<'a>(&'a self, index: usize, last: Option<&'a str>) -> Option<&'a str> {
        self.upstreams
            .iter()
            .find(|(end, _)| index < *end)
            .map_or(last, |(_, upstream)| upstream.as_deref())
    }

    /// The name and the cache status of every cache noted.
    pub fn caches(&self) -> impl Iterator<Item = (&str, u8)> {
        self.caches
            .iter()
            .map(|(_, name, status)| (name.as_str(), *status))
    }

    /// Whether the cache that the upstream at `id` used is among them.
    pub fn has_cache_of(&self, id: usize) -> bool {
        self.caches.iter().any(|(noted, ..)| *noted == id)
    }
}

fn redirected() -> MutexGuard<'static, BTreeMap<usize, Earlier>> {
    REDIRECTED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Notes, when `request` was redirected, that it has made `attempts` so far, and
/// those since the redirect before for `upstream`.
pub fn note_redirect(request: usize, attempts: usize, upstream: Option<&str>) {
    redirected()
        .entry(request)
        .or_default()
        .add(attempts, upstream);
}

/// Notes, when `request` was redirected, that the upstream at `id` used the cache
/// `name` with the result `status`. Nothing happens if it has been noted before.
pub fn note_cache(request: usize, id: usize, name: &str, status: u8) {
    let mut redirected = redirected();
    let earlier = redirected.entry(request).or_default();
    if !earlier.has_cache_of(id) {
        earlier.caches.push((id, name.to_owned(), status));
    }
}

/// Takes what was noted for `request`. To be called at the end of every request,
/// as the address is used again.
pub fn take(request: usize) -> Earlier {
    redirected().remove(&request).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_redirect_every_attempt_is_for_the_last_upstream() {
        let earlier = take(1);
        assert_eq!(earlier.upstream(0, Some("app")), Some("app"));
        assert_eq!(earlier.upstream(1, None), None);
    }

    #[test]
    fn attempts_keep_the_upstream_they_were_made_for() {
        note_redirect(2, 2, Some("a"));
        note_redirect(2, 4, None);
        let earlier = take(2);

        let upstreams: Vec<_> = (0..5).map(|i| earlier.upstream(i, Some("c"))).collect();
        assert_eq!(upstreams, [Some("a"), Some("a"), None, None, Some("c")]);
    }

    #[test]
    fn a_redirect_without_new_attempts_changes_nothing() {
        note_redirect(3, 1, Some("a"));
        note_redirect(3, 1, Some("b"));
        assert_eq!(take(3).upstream(0, Some("c")), Some("a"));
    }

    #[test]
    fn a_request_at_the_same_address_starts_afresh() {
        note_redirect(4, 1, Some("a"));
        take(4);
        assert_eq!(take(4), Earlier::default());
    }

    #[test]
    fn every_cache_is_kept_once() {
        note_cache(5, 10, "a", 1);
        note_cache(5, 10, "b", 7);
        note_cache(5, 20, "a", 7);
        let earlier = take(5);

        assert_eq!(earlier.caches().collect::<Vec<_>>(), [("a", 1), ("a", 7)]);
        assert!(earlier.has_cache_of(20));
        assert!(!earlier.has_cache_of(30));
    }
}
