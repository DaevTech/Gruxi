#[allow(dead_code)]
mod request_processing;

use criterion::{criterion_group, criterion_main};

criterion_group!(benches, request_processing::request_processing_100000_sites);
criterion_main!(benches);
