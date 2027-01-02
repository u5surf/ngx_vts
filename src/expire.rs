//! Removes the counters of upstream peers and servers that are gone for good.
//!
//! With `resolve` the addresses of a group change, and each one that was used
//! has an entry in the zone. Where every deployment brings new addresses, as in
//! Kubernetes, these would fill the zone, and new peers would not be counted.
//!
//! An address can also come back: the resolver may leave it out of one answer,
//! or its server may fail a health check for a while. So an entry stays until
//! its peer has been out of the group, and unused, for [`KEEP`].
//!
//! The same goes for a server that a reload takes out of the configuration.

use core::time::Duration;

use ngx::async_::{sleep, spawn};
use ngx::core::{ngx_process, NgxProcess};
use ngx::ffi::{ngx_cycle, ngx_exiting, ngx_msec_t};

/// How often the peers and servers are compared with the entries.
const INTERVAL: Duration = Duration::from_secs(60);

/// How long an entry outlives its peer or server. Long enough for a scraper that
/// is restarted to read the last values, and for a peer that is only away for a
/// moment. Short enough that a zone holds those of the last hour only.
const KEEP: Duration = Duration::from_secs(60 * 60);

/// Starts the task in one worker, for `init_process` of the module, which
/// every process calls. The worker that replaces it when it dies has
/// the same number, and goes on with the work.
///
/// With `master_process off` the only process does it. nginx calls this once
/// there, and not again on a reload, so there is never more than one task.
pub fn start() {
    if matches!(ngx_process(), NgxProcess::Worker(0) | NgxProcess::Single) {
        spawn(run()).detach();
    }
}

async fn run() {
    loop {
        sleep(INTERVAL).await;

        // SAFETY: only this process writes it, between events.
        if unsafe { ngx_exiting } != 0 {
            // The workers of the next cycle have taken over. The groups of this
            // one are out of date, and would keep peers that are gone.
            return;
        }

        expire();
    }
}

fn expire() {
    // SAFETY: a worker has one cycle, which lives as long as the worker, and
    // whose zones are initialized before it starts.
    let (cycle, zone) = unsafe {
        let cycle = &*ngx_cycle;
        (cycle, crate::module::shared_zone_of_cycle(cycle))
    };

    if let Some(zone) = zone {
        // This takes the locks of the groups. They are released again before
        // that of `zone` is taken.
        let peers = crate::peers::collect(cycle);
        let keep_ms = KEEP.as_millis() as ngx_msec_t;
        zone.expire_upstreams(&peers, keep_ms);
        zone.expire_servers(&crate::log_handler::server_zones(cycle), keep_ms);
    }
}
