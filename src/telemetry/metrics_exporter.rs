use std::sync::OnceLock;

use crate::core::monitoring::{connection_snapshot, get_monitoring_state};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{AsyncInstrument, MeterProvider};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{Encoder, TextEncoder};

struct MetricsExporter {
    registry: prometheus::Registry,
    // Hold the provider to keep instruments alive
    _provider: SdkMeterProvider,
}

impl MetricsExporter {
    fn new() -> Self {
        let registry = prometheus::Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .build()
            .expect("Failed to build Prometheus exporter");

        let provider = SdkMeterProvider::builder().with_reader(exporter).build();

        let meter = provider.meter("gruxi");

        // Register observable instruments that read from MonitoringState on each scrape

        let _requests_served = meter
            .u64_observable_gauge("gruxi_requests_served_total")
            .with_description("Total number of HTTP requests served")
            .with_callback(|observer: &dyn AsyncInstrument<u64>| {
                let monitoring = get_monitoring_state();
                observer.observe(monitoring.get_requests_served() as u64, &[]);
            })
            .build();

        let _requests_per_sec = meter
            .u64_observable_gauge("gruxi_requests_per_second")
            .with_description("Current requests per second")
            .with_callback(|observer: &dyn AsyncInstrument<u64>| {
                let monitoring = get_monitoring_state();
                observer.observe(monitoring.get_requests_per_sec() as u64, &[]);
            })
            .build();

        let _active_connections = meter
            .u64_observable_gauge("gruxi_active_connections")
            .with_description("Number of admitted client connections across all bindings")
            .with_callback(|observer: &dyn AsyncInstrument<u64>| {
                let monitoring = get_monitoring_state();
                observer.observe(monitoring.get_active_connections() as u64, &[]);
            })
            .build();

        let _max_connections = meter
            .u64_observable_gauge("gruxi_max_connections")
            .with_description("Configured global client connection limit")
            .with_callback(|observer| observer.observe(u64::from(connection_snapshot().global.limit), &[]))
            .build();

        let _binding_active_connections = meter
            .u64_observable_gauge("gruxi_binding_active_connections")
            .with_description("Number of admitted client connections per public binding")
            .with_callback(|observer| {
                for (id, usage) in connection_snapshot().bindings {
                    observer.observe(u64::from(usage.active), &[KeyValue::new("binding_id", id)]);
                }
            })
            .build();

        let _binding_max_connections = meter
            .u64_observable_gauge("gruxi_binding_max_connections")
            .with_description("Configured client connection limit per public binding")
            .with_callback(|observer| {
                for (id, usage) in connection_snapshot().bindings {
                    observer.observe(u64::from(usage.limit), &[KeyValue::new("binding_id", id)]);
                }
            })
            .build();

        let _uptime_seconds = meter
            .u64_observable_gauge("gruxi_uptime_seconds")
            .with_description("Server uptime in seconds")
            .with_callback(|observer: &dyn AsyncInstrument<u64>| {
                let monitoring = get_monitoring_state();
                observer.observe(monitoring.get_uptime_seconds(), &[]);
            })
            .build();

        MetricsExporter { registry, _provider: provider }
    }
}

static METRICS_EXPORTER: OnceLock<MetricsExporter> = OnceLock::new();

pub fn render_metrics() -> String {
    let exporter = METRICS_EXPORTER.get_or_init(MetricsExporter::new);

    let encoder = TextEncoder::new();
    let metric_families = exporter.registry.gather();
    let mut buffer = Vec::new();
    encoder.encode(&metric_families, &mut buffer).unwrap_or_default();
    String::from_utf8(buffer).unwrap_or_default()
}
