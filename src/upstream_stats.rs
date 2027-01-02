//! Upstream statistics collection module for VTS
//!
//! This module provides data structures and functionality for collecting
//! and managing upstream server statistics including request counts,
//! byte transfers, response times, and server status information.

use std::collections::HashMap;

use crate::stats::VtsResponseStats;

/// Cumulative bucket upper bounds (in milliseconds) for the upstream
/// response-time histogram.  Mirrors the Prometheus client_golang
/// `DefBuckets` set, just expressed in milliseconds so the on-the-wire
/// representation is `le="0.005", "0.01", ...`.
pub const RESPONSE_TIME_BUCKET_BOUNDS_MS: [u64; 11] =
    [5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 10000];

/// Number of histogram buckets (excluding `+Inf`, which is implicit).
pub const RESPONSE_TIME_BUCKET_COUNT: usize = RESPONSE_TIME_BUCKET_BOUNDS_MS.len();

/// Counts a sample of `time_ms` in every bucket of a histogram that it fits
/// in.  One of 0 ms took less than a millisecond, and is counted like any other.
pub fn count_in_buckets(buckets: &mut [u64; RESPONSE_TIME_BUCKET_COUNT], time_ms: u64) {
    for (count, bound_ms) in buckets.iter_mut().zip(RESPONSE_TIME_BUCKET_BOUNDS_MS) {
        if time_ms <= bound_ms {
            *count += 1;
        }
    }
}

/// Statistics for an individual upstream server
///
/// Only what its requests say: whether it is up comes from [`crate::peers`].
#[derive(Debug, Clone)]
pub struct UpstreamServerStats {
    /// Server address in format "host:port" (e.g., "10.10.10.11:80").
    /// Same value as the parent `UpstreamZone.servers` key; kept here
    /// for symmetry with the JSON output that nginx-module-vts emits.
    #[allow(dead_code)]
    pub server: String,

    /// Total number of requests sent to this server
    pub request_counter: u64,

    /// Total bytes received from this server
    pub bytes_received: u64,

    /// Total bytes sent to this server
    pub bytes_sent: u64,

    /// Response status code statistics
    pub responses: VtsResponseStats,

    /// Total request processing time in milliseconds
    pub request_time_total_ms: u64,

    /// Counter for request time measurements (for average calculation)
    pub request_time_counter: u64,

    /// Total upstream response time in milliseconds
    pub response_time_total_ms: u64,

    /// Counter for response time measurements (for average calculation)
    pub response_time_counter: u64,

    /// Cumulative counts of upstream-response-time samples whose value
    /// in milliseconds is `<= RESPONSE_TIME_BUCKET_BOUNDS_MS[i]`.  The
    /// implicit `+Inf` bucket equals `response_time_counter`.
    pub response_buckets: [u64; RESPONSE_TIME_BUCKET_COUNT],

    /// Cumulative counts of request-time samples whose value in
    /// milliseconds is `<= RESPONSE_TIME_BUCKET_BOUNDS_MS[i]`.  Every
    /// sample is counted, including sub-millisecond ones, so the
    /// implicit `+Inf` bucket equals `request_counter`.
    pub request_buckets: [u64; RESPONSE_TIME_BUCKET_COUNT],
}

/// Statistics container for an upstream group
///
/// Contains all server statistics for a named upstream group,
/// allowing tracking of multiple servers within the same upstream block.
#[derive(Debug, Clone)]
pub struct UpstreamZone {
    /// Name of the upstream group (from nginx configuration).  Same
    /// value as the parent `HashMap` key in `VtsStatsManager`; kept
    /// here so the zone is self-describing for future JSON output.
    #[allow(dead_code)]
    pub name: String,

    /// Map of server address to its statistics
    /// Key: server address (e.g., "10.10.10.11:80")
    /// Value: statistics for that server
    pub servers: HashMap<String, UpstreamServerStats>,
}

impl UpstreamServerStats {
    /// Create new upstream server statistics with default values
    pub fn new(server: &str) -> Self {
        Self {
            server: server.to_string(),
            request_counter: 0,
            bytes_received: 0,
            bytes_sent: 0,
            responses: VtsResponseStats::default(),
            request_time_total_ms: 0,
            request_time_counter: 0,
            response_time_total_ms: 0,
            response_time_counter: 0,
            response_buckets: [0; RESPONSE_TIME_BUCKET_COUNT],
            request_buckets: [0; RESPONSE_TIME_BUCKET_COUNT],
        }
    }

    /// Adds the times of one attempt.
    pub fn update_timing(&mut self, request_time_ms: u64, upstream_response_time_ms: u64) {
        self.request_time_total_ms += request_time_ms;
        self.request_time_counter += 1;
        count_in_buckets(&mut self.request_buckets, request_time_ms);

        self.response_time_total_ms += upstream_response_time_ms;
        self.response_time_counter += 1;
        count_in_buckets(&mut self.response_buckets, upstream_response_time_ms);
    }

    /// Get average request processing time
    pub fn avg_request_time_ms(&self) -> f64 {
        if self.request_time_counter > 0 {
            self.request_time_total_ms as f64 / self.request_time_counter as f64
        } else {
            0.0
        }
    }

    /// Get average upstream response time
    pub fn avg_response_time_ms(&self) -> f64 {
        if self.response_time_counter > 0 {
            self.response_time_total_ms as f64 / self.response_time_counter as f64
        } else {
            0.0
        }
    }
}

impl UpstreamZone {
    /// Create new upstream zone
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            servers: HashMap::new(),
        }
    }

    /// The statistics of a server, added with zeros if it has none yet
    pub fn server_entry(&mut self, server_addr: &str) -> &mut UpstreamServerStats {
        self.servers
            .entry(server_addr.to_string())
            .or_insert_with(|| UpstreamServerStats::new(server_addr))
    }

    /// Get total request count for all servers in this upstream.
    /// Test helper — production aggregation happens in the
    /// Prometheus formatter directly off the per-server counters.
    #[cfg(test)]
    pub fn total_requests(&self) -> u64 {
        self.servers.values().map(|s| s.request_counter).sum()
    }

    /// Get total bytes received from and sent to all servers
    #[cfg(test)]
    pub fn total_bytes(&self) -> (u64, u64) {
        let received = self.servers.values().map(|s| s.bytes_received).sum();
        let sent = self.servers.values().map(|s| s.bytes_sent).sum();
        (received, sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_is_counted_from_its_bucket_upwards() {
        let mut buckets = [0; RESPONSE_TIME_BUCKET_COUNT];
        for time_ms in [0, 5, 6, 10_000, 10_001] {
            count_in_buckets(&mut buckets, time_ms);
        }
        assert_eq!(buckets, [2, 3, 3, 3, 3, 3, 3, 3, 3, 3, 4]);
    }

    #[test]
    fn test_upstream_server_stats_new() {
        let stats = UpstreamServerStats::new("192.168.1.1:80");
        assert_eq!(stats.server, "192.168.1.1:80");
        assert_eq!(stats.request_counter, 0);
        assert_eq!(stats.bytes_received, 0);
        assert_eq!(stats.bytes_sent, 0);
    }

    #[test]
    fn test_update_response_status() {
        let mut stats = UpstreamServerStats::new("test:80");

        stats.responses.count(200);
        stats.responses.count(404);
        stats.responses.count(500);

        assert_eq!(stats.responses.status_2xx, 1);
        assert_eq!(stats.responses.status_4xx, 1);
        assert_eq!(stats.responses.status_5xx, 1);
    }

    #[test]
    fn test_update_timing() {
        let mut stats = UpstreamServerStats::new("test:80");

        stats.update_timing(100, 50);
        stats.update_timing(200, 75);
        stats.update_timing(0, 0);

        assert_eq!(stats.request_time_total_ms, 300);
        assert_eq!(stats.request_time_counter, 3);
        assert_eq!(stats.request_buckets[4], 2); // le=100 → {0,100}
        assert_eq!(stats.request_buckets[5], 3); // le=250 → {0,100,200}
        assert_eq!(stats.response_time_total_ms, 125);
        assert_eq!(stats.response_time_counter, 3);

        assert_eq!(stats.avg_request_time_ms(), 100.0);
        assert_eq!(stats.avg_response_time_ms(), 125.0 / 3.0);

        // 50ms ≤ le=50 (idx 3); 75ms first lands in le=100 (idx 4).
        assert_eq!(stats.response_buckets[3], 2);
        assert_eq!(stats.response_buckets[4], 3);
    }

    #[test]
    fn test_upstream_zone() {
        let mut zone = UpstreamZone::new("backend");
        assert_eq!(zone.name, "backend");
        assert!(zone.servers.is_empty());

        let server1 = zone.server_entry("10.0.0.1:80");
        server1.request_counter = 100;
        server1.bytes_received = 1000;
        server1.bytes_sent = 500;

        let server2 = zone.server_entry("10.0.0.2:80");
        server2.request_counter = 200;
        server2.bytes_received = 2000;
        server2.bytes_sent = 1000;

        assert_eq!(zone.total_requests(), 300);
        assert_eq!(zone.total_bytes(), (3000, 1500));
    }
}
