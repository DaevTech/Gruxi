mod syslog_benchmark;
mod normalized_path;
#[allow(dead_code)]
mod request_processing;
mod site_lookup;
use criterion::{criterion_group, criterion_main};
mod compression;

criterion_group!(
    benches,
    syslog_benchmark::syslog_benchmark_internal,
    syslog_benchmark::syslog_benchmark_without_stdout_single,
    syslog_benchmark::syslog_benchmark_without_stdout_high_concurrency,
    normalized_path::normalized_path_benchmark,
    request_processing::request_processing_benchmark,
    site_lookup::site_lookup_1000,
    site_lookup::site_lookup_10000,
    site_lookup::site_lookup_100000,
    compression::compression_basic
);

criterion_main!(benches);