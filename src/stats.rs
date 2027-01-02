//! Per-server-zone view types shared by the shared-memory backend
//! (`shm.rs`), the process-local fallback (`vts_node.rs`), and the
//! Prometheus formatter (`prometheus/`).
//!
//! Storage layers populate these structs at snapshot time; the
//! formatter reads them.  Field shapes match what
//! `nginx_vts_server_*` metrics need.

use std::collections::BTreeMap;

use crate::status_codes::StatusCodeSlot;
use crate::upstream_stats::RESPONSE_TIME_BUCKET_COUNT;

/// The `host` the original module gives the row that sums every server zone
/// (`vhost_traffic_status_display_sum_key`'s default).
///
/// nginx refuses it as a `server_name`, so no zone has it. In the stats of the
/// server zones it stands for those that were removed: they are in the sum, and
/// have no row of their own.
pub const SUM_KEY: &str = "*";

/// Per-status-class response counters.
#[derive(Debug, Clone, Default)]
pub struct VtsResponseStats {
    /// 1xx responses.
    pub status_1xx: u64,
    /// 2xx responses.
    pub status_2xx: u64,
    /// 3xx responses.
    pub status_3xx: u64,
    /// 4xx responses.
    pub status_4xx: u64,
    /// 5xx responses.
    pub status_5xx: u64,
}

impl VtsResponseStats {
    /// Counts one response.  A status outside of 100 to 599 has no class: nginx
    /// has 0 for a request that ended before it got one.
    pub fn count(&mut self, status: u16) {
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

/// Request-time aggregate (in seconds).
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(test), allow(dead_code))] // Only tests read the minimum and the maximum.
pub struct VtsRequestTimes {
    /// Sum of all observed request times.
    pub total_sec: f64,
    /// Minimum observed request time (`0.0` if no requests yet).
    pub min_sec: f64,
    /// Maximum observed request time.
    pub max_sec: f64,
    /// Arithmetic mean (`total_sec / count`).
    pub avg_sec: f64,
}

/// Snapshot of one server zone (`server_name` from the matched
/// server block).  Aggregates everything the formatter needs to
/// render `nginx_vts_server_*` metrics for a single zone.
#[derive(Debug, Clone, Default)]
pub struct VtsServerStats {
    /// Total requests served by this zone.
    pub requests: u64,
    /// Bytes received from clients.
    pub bytes_in: u64,
    /// Bytes sent to clients.
    pub bytes_out: u64,
    /// Per-status-class response breakdown.
    pub responses: VtsResponseStats,
    /// Request-time aggregate.
    pub request_times: VtsRequestTimes,
    /// Cumulative request-time bucket counts for the
    /// `nginx_vts_server_request_duration_seconds` histogram.  Bound
    /// `i` corresponds to
    /// `upstream_stats::RESPONSE_TIME_BUCKET_BOUNDS_MS[i]`.
    pub request_buckets: [u64; RESPONSE_TIME_BUCKET_COUNT],
    /// Requests per status code for `nginx_vts_status_code_requests_total`.
    /// Empty unless `vts_measure_status_codes` is set, and only holds the
    /// codes that have been seen.
    pub status_codes: BTreeMap<StatusCodeSlot, u64>,
}

/// Connection-state snapshot used by the Prometheus
/// `nginx_vts_main_connections` series.
#[derive(Debug, Clone, Default)]
pub struct VtsConnectionStats {
    /// Currently active connections.
    pub active: u64,
    /// Connections reading request headers.
    pub reading: u64,
    /// Connections writing response data.
    pub writing: u64,
    /// Idle connections waiting for requests.
    pub waiting: u64,
    /// Total accepted connections.
    pub accepted: u64,
    /// Total handled connections.
    pub handled: u64,
    /// Total client requests.
    pub requests: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_is_counted_in_its_class_only() {
        let mut responses = VtsResponseStats::default();
        for status in [0, 99, 100, 200, 299, 302, 404, 499, 500, 599, 600] {
            responses.count(status);
        }
        assert_eq!(responses.status_1xx, 1);
        assert_eq!(responses.status_2xx, 2);
        assert_eq!(responses.status_3xx, 1);
        assert_eq!(responses.status_4xx, 2);
        assert_eq!(responses.status_5xx, 2);
    }
}
