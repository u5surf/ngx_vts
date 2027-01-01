//! Which upstream the attempts of a request were made for.
//!
//! `error_page` and `X-Accel-Redirect` can send a request on to a location with
//! another `proxy_pass`. nginx then lists the attempts at both upstreams
//! together, but only keeps the name of the last one. So the earlier names are
//! noted here in time, until the request is logged.
//!
//! This is not in the module context of the request, because nginx clears that
//! on every redirect.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// By address of the request. Only requests that were redirected after they had
/// been to an upstream have an entry.
static REDIRECTED: Mutex<BTreeMap<usize, Owners>> = Mutex::new(BTreeMap::new());

/// The upstreams of the attempts made before the last redirect, in order: how
/// many attempts there were when the redirect came, and the upstream of those
/// not covered by the entry before. `None` is one that is not to be counted.
#[derive(Debug, Default, PartialEq)]
pub struct Owners(Vec<(usize, Option<String>)>);

impl Owners {
    /// Notes that the attempts up to `attempts`, as far as they have no
    /// upstream yet, were made for `upstream`.
    fn add(&mut self, attempts: usize, upstream: Option<&str>) {
        if attempts > self.0.last().map_or(0, |(end, _)| *end) {
            self.0.push((attempts, upstream.map(str::to_owned)));
        }
    }

    /// The upstream of the attempt at `index`, or `last`, that of the request
    /// now, if the attempt was made after the last redirect.
    pub fn upstream<'a>(&'a self, index: usize, last: Option<&'a str>) -> Option<&'a str> {
        self.0
            .iter()
            .find(|(end, _)| index < *end)
            .map_or(last, |(_, upstream)| upstream.as_deref())
    }
}

fn redirected() -> MutexGuard<'static, BTreeMap<usize, Owners>> {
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

/// Takes what was noted for `request`. To be called at the end of every request,
/// as the address is used again.
pub fn take(request: usize) -> Owners {
    redirected().remove(&request).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_redirect_every_attempt_is_for_the_last_upstream() {
        let owners = take(1);
        assert_eq!(owners.upstream(0, Some("app")), Some("app"));
        assert_eq!(owners.upstream(1, None), None);
    }

    #[test]
    fn attempts_keep_the_upstream_they_were_made_for() {
        note_redirect(2, 2, Some("a"));
        note_redirect(2, 4, None);
        let owners = take(2);

        let upstreams: Vec<_> = (0..5).map(|i| owners.upstream(i, Some("c"))).collect();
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
        assert_eq!(take(4), Owners::default());
    }
}
