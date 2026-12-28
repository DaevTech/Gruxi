use std::{hint::black_box, sync::Arc};

use arc_swap::ArcSwap;
use criterion::Criterion;
use gruxi::{
    config::site::Site,
    http::site_match::site_matcher::SiteIndex,
    runtime::site_manager::SiteRuntime,
};

fn benchmark_site_lookup(c: &mut Criterion, site_count: usize) {
    let sites: Vec<_> = (0..site_count)
        .map(|index| {
            let mut site = Site::new();
            site.hostnames = vec![format!("site-{index}.example.test")];
            Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site)))
        })
        .collect();
    let hostnames = [0, site_count / 2, site_count - 1].map(|index| format!("site-{index}.example.test"));
    let index = SiteIndex::new(sites);

    for hostname in &hostnames {
        assert_eq!(index.find(hostname).unwrap().site.hostnames, vec![hostname.clone()]);
    }

    c.bench_function(&format!("site_lookup_{site_count}_sites"), |b| {
        b.iter(|| {
            for hostname in &hostnames {
                black_box(black_box(&index).find(black_box(hostname)).unwrap());
            }
        });
    });
}

pub fn site_lookup_1000(c: &mut Criterion) {
    benchmark_site_lookup(c, 1_000);
}

pub fn site_lookup_10000(c: &mut Criterion) {
    benchmark_site_lookup(c, 10_000);
}

pub fn site_lookup_100000(c: &mut Criterion) {
    benchmark_site_lookup(c, 100_000);
}
