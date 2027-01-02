//! Prometheus metrics formatter for VTS statistics.
//!
//! The formatter is split by metric family across submodules:
//!
//!   - [`connections`] — `nginx_vts_main_connections`
//!   - [`shm`]         — `nginx_vts_main_shm_usage_bytes`
//!   - [`server`]      — `nginx_vts_server_*` and
//!     `nginx_vts_status_code_requests_total`
//!   - [`upstream`]    — `nginx_vts_upstream_*` (counters + histogram)
//!   - [`cache`]       — `nginx_vts_cache_*`
//!
//! [`PrometheusFormatter::format_nginx_info`] and the top-level
//! [`generate_vts_status_content`] entry point live in this module
//! because they orchestrate the others.

use std::collections::HashMap;

use crate::shm::SharedZone;
use crate::upstream_stats::UpstreamZone;

#[cfg(not(test))]
use ngx::ffi::ngx_time;

mod cache;
mod connections;
mod label;
mod server;
mod shm;
mod upstream;

/// Prometheus metrics formatter for VTS statistics.
///
/// Carries the metric-name prefix and provides a `format_*` method
/// per metric family.  The method bodies live in the submodules
/// listed above; this file holds the type and the `nginx_info`
/// metric (which is the only one that doesn't take a per-zone map).
pub struct PrometheusFormatter {
    /// Optional metric prefix (default: "nginx_vts_")
    pub metric_prefix: String,
}

impl PrometheusFormatter {
    /// Create a new Prometheus formatter with default settings
    pub fn new() -> Self {
        Self {
            metric_prefix: "nginx_vts_".to_string(),
        }
    }

    /// Create a new Prometheus formatter with custom metric prefix
    #[cfg(test)]
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            metric_prefix: prefix.to_string(),
        }
    }

    /// `nginx_vts_info`, labelled as the original module labels it:
    /// `version` is nginx's, `module_version` is this module's.
    pub fn format_nginx_info(
        &self,
        hostname: &str,
        module_version: &str,
        nginx_version: &str,
    ) -> String {
        let prefix = &self.metric_prefix;
        format!(
            "# HELP {prefix}info Nginx info\n\
             # TYPE {prefix}info gauge\n\
             {prefix}info{{hostname=\"{}\",module_version=\"{}\",version=\"{}\"}} 1\n\n",
            label::escape(hostname),
            label::escape(module_version),
            label::escape(nginx_version)
        )
    }

    /// Format the time the counters started from zero, under two names.
    ///
    /// `nginx_vts_start_time_seconds` is the original module's name for
    /// it.  `process_start_time_seconds` is deliberately unprefixed: it is
    /// the name that the OpenTelemetry Collector's `metric_start_time`
    /// processor and Datadog's `use_process_start_time` look for by
    /// default, and both use it to tell a restart from a counter they have
    /// only just started watching.  The value is when the zone was built
    /// rather than when the process started, because that is when the
    /// counters were last zero: a reload keeps them, and so keeps this.
    pub fn format_start_time(&self, start_time_sec: u64) -> String {
        let prefix = &self.metric_prefix;
        format!(
            "# HELP {prefix}start_time_seconds Nginx start time\n\
             # TYPE {prefix}start_time_seconds gauge\n\
             {prefix}start_time_seconds {start_time_sec}\n\n\
             # HELP process_start_time_seconds Time the VTS counters started from zero, in seconds since the epoch\n\
             # TYPE process_start_time_seconds gauge\n\
             process_start_time_seconds {start_time_sec}\n\n"
        )
    }
}

impl Default for PrometheusFormatter {
    fn default() -> Self {
        Self::new()
    }
}

/// Format a histogram `le` bound (in seconds) as Prometheus expects
/// — fixed-point with trailing zeros trimmed: `0.005`, `0.01`,
/// `0.1`, `1`, `2.5`, `10`.  The rendering must be stable across
/// scrapes so the time series doesn't fragment.  Used by both the
/// upstream- and server-zone histogram formatters.
pub(super) fn format_le_bound(seconds: f64) -> String {
    let formatted = format!("{seconds:.3}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Generate VTS status content.
///
/// Creates a comprehensive status report including server
/// information, connection statistics, and request metrics.
///
/// `zone` is the shared zone to report, `None` without a `vts_zone`.
pub fn generate_vts_status_content(
    zone: Option<SharedZone<'_>>,
    peer_states: &std::collections::HashMap<(String, String), crate::peers::PeerState>,
    cache_sizes: &HashMap<String, crate::cache_stats::VtsCacheSizeStats>,
    measure_status_codes: &crate::status_codes::MeasureStatusCodes,
) -> String {
    // Collect current nginx connection statistics only in production
    #[cfg(not(test))]
    crate::vts_collect_nginx_connections();

    let manager = crate::VTS_MANAGER
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let formatter = PrometheusFormatter::new();

    // When `vts_zone` is configured the cross-worker shared table is the
    // authoritative source for server and upstream stats. Otherwise we
    // fall back to the process-local manager (used by unit tests and by
    // single-worker development setups that haven't declared a zone).
    let server_zone_stats = zone.map_or_else(
        || manager.get_all_server_stats(),
        SharedZone::snapshot_servers,
    );
    let upstream_owned = zone.map(SharedZone::snapshot_upstreams);
    let upstream_zones: &HashMap<String, UpstreamZone> = match upstream_owned.as_ref() {
        Some(m) => m,
        None => manager.get_all_upstream_zones(),
    };

    let mut content = String::new();

    // Header information
    content.push_str(&format!(
        "# nginx-vts-rust\n\
         # Version: {}\n\
         # Hostname: {}\n\
         # Current Time: {}\n\
         \n\
         # VTS Status: Active\n\
         # Module: nginx-vts-rust\n\
         \n",
        env!("CARGO_PKG_VERSION"),
        get_hostname(),
        get_current_time()
    ));

    content.push_str("# Prometheus Metrics:\n");

    content.push_str(&formatter.format_nginx_info(
        &get_hostname(),
        env!("CARGO_PKG_VERSION"),
        nginx_version(),
    ));
    content.push_str(&formatter.format_connection_stats(manager.get_connection_stats()));
    if let Some(zone) = zone {
        content.push_str(&formatter.format_start_time(zone.start_time_sec()));
        content.push_str(&formatter.format_shm_info(&zone.info()));
    }
    content.push_str(&formatter.format_server_stats(&server_zone_stats));
    content.push_str(&formatter.format_status_code_stats(&server_zone_stats, measure_status_codes));
    content.push_str(&formatter.format_upstream_stats(upstream_zones, peer_states));

    // Generate cache metrics — prefer the cross-worker shared table
    // when configured, otherwise fall back to the process-local manager.
    let mut cache_zones = zone.map_or_else(crate::get_all_cache_zones, SharedZone::snapshot_caches);
    crate::cache_stats::add_sizes(&mut cache_zones, cache_sizes);
    content.push_str(&formatter.format_cache_stats(&cache_zones));

    content
}

/// The version of the nginx the module was built against.
fn nginx_version() -> &'static str {
    #[cfg(not(test))]
    {
        ngx::ffi::NGINX_VERSION.to_str().unwrap_or("")
    }

    #[cfg(test)]
    {
        "1.0.0"
    }
}

/// Get system hostname (nginx-independent version for testing).
pub fn get_hostname() -> String {
    #[cfg(not(test))]
    {
        let mut buf = [0u8; 256];
        unsafe {
            if libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) == 0 {
                let len = buf.iter().position(|&x| x == 0).unwrap_or(buf.len());
                if let Ok(hostname_str) = std::str::from_utf8(&buf[..len]) {
                    return hostname_str.to_string();
                }
            }
        }
        "localhost".to_string()
    }

    #[cfg(test)]
    {
        "test-hostname".to_string()
    }
}

/// Get current time as string (nginx-independent version for testing).
pub fn get_current_time() -> String {
    #[cfg(not(test))]
    {
        let current_time = ngx_time();
        format!("{current_time}")
    }

    #[cfg(test)]
    {
        "1234567890".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatter_creation_uses_default_prefix() {
        let f = PrometheusFormatter::new();
        assert_eq!(f.metric_prefix, "nginx_vts_");
    }

    #[test]
    fn formatter_with_prefix_overrides_default() {
        let f = PrometheusFormatter::with_prefix("custom_");
        assert_eq!(f.metric_prefix, "custom_");
    }

    #[test]
    fn format_nginx_info_labels_both_versions() {
        let out = PrometheusFormatter::new().format_nginx_info("h.example.test", "0.1.0", "1.27.0");
        assert!(out.contains("# TYPE nginx_vts_info gauge"));
        assert!(out.contains(
            "nginx_vts_info{hostname=\"h.example.test\",module_version=\"0.1.0\",version=\"1.27.0\"} 1"
        ));
    }

    #[test]
    fn format_start_time_reports_both_names() {
        let out = PrometheusFormatter::new().format_start_time(1_700_000_000);
        assert!(out.contains("# TYPE nginx_vts_start_time_seconds gauge"));
        assert!(out.contains("\nnginx_vts_start_time_seconds 1700000000\n"));
        assert!(out.contains("# TYPE process_start_time_seconds gauge"));
        assert!(out.contains("\nprocess_start_time_seconds 1700000000\n"));
    }

    #[test]
    fn process_start_time_ignores_the_prefix() {
        let out = PrometheusFormatter::with_prefix("custom_").format_start_time(1);
        assert!(out.contains("\ncustom_start_time_seconds 1\n"));
        assert!(out.contains("\nprocess_start_time_seconds 1\n"));
    }

    #[test]
    fn format_le_bound_trims_trailing_zeros() {
        assert_eq!(format_le_bound(0.005), "0.005");
        assert_eq!(format_le_bound(0.01), "0.01");
        assert_eq!(format_le_bound(0.1), "0.1");
        assert_eq!(format_le_bound(1.0), "1");
        assert_eq!(format_le_bound(2.5), "2.5");
        assert_eq!(format_le_bound(10.0), "10");
    }
}
