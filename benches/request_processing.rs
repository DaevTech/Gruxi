use std::{fs, path::PathBuf, sync::Arc};

use criterion::{BenchmarkId, Criterion};
use gruxi::{
    config::binding::Binding,
    core::database_connection::get_database_connection,
    database::database_schema::initialize_database,
    http::{handle_request::handle_request, request_response::gruxi_request::GruxiRequest},
    runtime::{
        binding_manager::{BindingRuntime, get_binding_manager},
        site_manager::get_site_manager,
    },
};
use hyper::body::Bytes;
use tokio::runtime::Runtime;

// Benchmark the full request processing flow, including path normalization and security checks, to see how it performs under realistic conditions.
// This will help identify any bottlenecks in the request handling pipeline and ensure that optimizations in path processing translate to overall performance improvements.
// We hit the handle_request() function
pub fn request_processing_benchmark(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();

    let binding_manager = get_binding_manager().lock().unwrap();
    let bindings = binding_manager.get_configuration_bindings().unwrap();
    let first_binding = bindings.first().unwrap();

    let binding_runtime = BindingRuntime::new(first_binding.clone());

    let arc_binding_runtime = Arc::new(binding_runtime);

    // Bench with a trusted path that does not require decoding, to test the fast path
    c.bench_function("request_basic_processing_200", |b| {
        let request = hyper::Request::builder().method("GET").uri("http://127.0.0.1/").header("HOST", "127.0.0.1").body(Bytes::new()).unwrap();

        b.iter(|| {
            let gruxi_request = GruxiRequest::new(request.clone());
            let response_result = rt.block_on(handle_request(gruxi_request, arc_binding_runtime.clone()));
            match response_result {
                Ok(response) => {
                    // We can do some basic checks on the response if needed, for now we just ensure it was processed
                    assert!(response.get_status() == 200);
                }
                Err(e) => panic!("Error processing request: {:?}", e),
            }
        });
    });

    c.bench_function("request_basic_processing_404", |b| {
        let request = hyper::Request::builder()
            .method("GET")
            .uri("http://127.0.0.1/nonexistent")
            .header("HOST", "127.0.0.1")
            .body(Bytes::new())
            .unwrap();
        b.iter(|| {
            let gruxi_request = GruxiRequest::new(request.clone());
            let response_result = rt.block_on(handle_request(gruxi_request, arc_binding_runtime.clone()));
            match response_result {
                Ok(response) => {
                    // We can do some basic checks on the response if needed, for now we just ensure it was processed
                    assert!(response.get_status() == 404);
                }
                Err(e) => panic!("Error processing request: {:?}", e),
            }
        });
    });
}

const BENCHMARK_BINDING_ID: &str = "benchmark-binding";

struct SiteFixture {
    directory: PathBuf,
    previous_directory: PathBuf,
}

impl SiteFixture {
    fn new(site_count: usize) -> Self {
        let previous_directory = std::env::current_dir().unwrap();
        let directory = std::env::temp_dir().join(format!("gruxi-request-benchmark-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let fixture = Self { directory, previous_directory };
        fs::create_dir(fixture.directory.join("db")).unwrap();
        fs::create_dir(fixture.directory.join("www")).unwrap();
        fs::write(fixture.directory.join("www").join("index.html"), b"benchmark response").unwrap();
        std::env::set_current_dir(&fixture.directory).unwrap();

        initialize_database().unwrap();
        let connection = get_database_connection().unwrap();
        connection.execute("BEGIN").unwrap();
        connection
            .execute(format!("INSERT INTO bindings (id, ip, port) VALUES ('{BENCHMARK_BINDING_ID}', '127.0.0.1', 8080)"))
            .unwrap();
        let mut processor = connection
            .prepare("INSERT INTO static_file_processors (id, web_root, web_root_index_file_list) VALUES ('benchmark-static', ?, 'index.html')")
            .unwrap();
        processor.bind((1, fixture.directory.join("www").to_str().unwrap())).unwrap();
        processor.next().unwrap();
        drop(processor);
        connection
            .execute("INSERT INTO request_handler (id, name, processor_type, processor_id, url_match) VALUES ('benchmark-handler', 'benchmark', 'static', 'benchmark-static', '*')")
            .unwrap();
        connection
            .execute(format!(
                "WITH RECURSIVE site_numbers(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM site_numbers WHERE n < {}) \
                 INSERT INTO sites (id, hostnames, request_handlers, header_is_enabled, extra_headers) \
                 SELECT 'site-' || n, 'site-' || n || '.example.test', 'benchmark-handler', 1, 'x-benchmark-site=site-' || n FROM site_numbers",
                site_count - 1
            ))
            .unwrap();
        connection
            .execute(format!("INSERT INTO binding_sites (binding_id, site_id) SELECT '{BENCHMARK_BINDING_ID}', id FROM sites ORDER BY rowid"))
            .unwrap();
        connection.execute("COMMIT").unwrap();
        fixture
    }
}

impl Drop for SiteFixture {
    fn drop(&mut self) {
        if let Err(error) = std::env::set_current_dir(&self.previous_directory) {
            eprintln!("Failed to restore benchmark working directory: {error}");
        }
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            eprintln!("Failed to remove benchmark fixture {}: {error}", self.directory.display());
        }
    }
}

// Run each site count in a separate process because the site manager and application paths are global.
fn request_processing_with_sites(c: &mut Criterion, site_count: usize) {
    let fixture = SiteFixture::new(site_count);
    let rt = Runtime::new().unwrap();
    let _runtime_guard = rt.enter();
    let binding = Binding {
        id: BENCHMARK_BINDING_ID.into(),
        ip: "127.0.0.1".into(),
        port: 8080,
        ..Binding::new()
    };
    let binding_runtime = Arc::new(BindingRuntime::new(binding));
    assert_eq!(get_site_manager().get_sites_for_binding(BENCHMARK_BINDING_ID).len(), site_count);
    std::env::set_current_dir(&fixture.previous_directory).unwrap();

    let mut group = c.benchmark_group(format!("request_processing_{site_count}_sites"));
    for (position, index) in [("first", 0), ("middle", site_count / 2), ("last", site_count - 1)] {
        let hostname = format!("site-{index}.example.test");
        let expected_site = format!("site-{index}");
        let request = hyper::Request::builder()
            .method("GET")
            .uri("/index.html")
            .header("HOST", hostname)
            .body(Bytes::new())
            .unwrap();
        let response = rt.block_on(handle_request(GruxiRequest::new(request.clone()), Arc::clone(&binding_runtime))).unwrap();
        assert_eq!(response.get_status(), 200);
        assert_eq!(response.get_body_size(), 18);
        assert_eq!(response.get_header("x-benchmark-site").unwrap(), expected_site.as_str());

        group.bench_with_input(BenchmarkId::from_parameter(position), &request, |b, request| {
            b.iter(|| {
                let response = rt.block_on(handle_request(GruxiRequest::new(request.clone()), Arc::clone(&binding_runtime))).unwrap();
                assert_eq!(response.get_status(), 200);
            });
        });
    }
    group.finish();
}

pub fn request_processing_1000_sites(c: &mut Criterion) {
    request_processing_with_sites(c, 1_000);
}

pub fn request_processing_100000_sites(c: &mut Criterion) {
    request_processing_with_sites(c, 100_000);
}
