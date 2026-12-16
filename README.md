<img src="assets/github-banner.png" alt="Gruxi banner">

# Gruxi

[![GitHub Release](https://img.shields.io/github/v/release/DaevTech/Gruxi)](https://github.com/DaevTech/Gruxi/releases/latest)
[![MIT License](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux-blue)](https://gruxi.org/docs/introduction/getting-started/)
[![Rust](https://img.shields.io/badge/Rust-powered-dea584?logo=rust)](https://www.rust-lang.org/)
[![Docker](https://img.shields.io/badge/Docker-GHCR-2496ED?logo=docker&logoColor=white)](https://github.com/DaevTech/Gruxi/pkgs/container/gruxi)

<img src="assets/admin_portal_monitoring.png" alt="Gruxi Admin Portal Monitoring" width="400" align="right">

Gruxi is a high-performance web server and reverse proxy written in Rust, with a built-in web admin portal, automatic TLS, and support for static sites and PHP applications.

Designed for operational simplicity and predictable behavior, Gruxi runs on Windows and Linux and works out of the box with minimal configuration. It prioritizes sensible defaults over extensive low-level tuning while providing the features needed for real-world production workloads.

**[Website](https://gruxi.org) · [Documentation](https://gruxi.org/docs/introduction/getting-started/) · [Download](https://github.com/DaevTech/Gruxi/releases) · [Changelog](CHANGELOG.md) · [Report an issue](https://github.com/DaevTech/Gruxi/issues)**

<br clear="all">

## Quick start

Start Gruxi with Docker and read the generated admin password from the container output.

```sh
docker run -d --name gruxi -p 80:80 -p 443:443 -p 127.0.0.1:8000:8000 -v gruxi-db:/app/db -v gruxi-certs:/app/certs ghcr.io/daevtech/gruxi:latest

docker logs gruxi
```

Open the default site at [http://localhost](http://localhost) or sign in to the [admin portal](https://localhost:8000) as `admin`. The portal uses a self-signed certificate by default. Gruxi prints the password when it creates the admin account. Use the `--reset-admin-password` command-line flag to generate a new one.

Prefer a native installation? Download the latest Windows or Linux binaries from [GitHub Releases](https://github.com/DaevTech/Gruxi/releases).

See the [getting started guide](https://gruxi.org/docs/introduction/getting-started/) for installation instructions, Docker Compose, and configuration details.


## Features

- **Built-in admin portal** — real-time monitoring and configuration changes without restarting the server.
- **HTTP and automatic HTTPS** — HTTP/1.1 and HTTP/2 support, with automatic TLS certificate issuance and renewal via Let's Encrypt.
- **Static file serving** — per-site file caching, HTTP cache headers, conditional requests, range requests, and gzip compression.
- **Reverse proxy** — TLS termination, load balancing, and upstream health checks.
- **PHP support** — PHP-FPM for Linux and managed PHP-CGI on Windows with easy version switching.
- **Observability** — live metrics, Prometheus integration, system and access logs with built-in rotation.
- **Cross-platform** — native Windows and Linux support, Docker, Windows Services, and systemd integration.

## Screenshots

Gruxi's admin portal provides live monitoring and configuration capabilities. You can view real-time traffic and performance metrics, manage sites and listener bindings, and update settings without restarting the server.

### Monitoring

<img src="assets/admin_portal_monitoring.png" alt="Gruxi admin portal showing live monitoring">

### Configuration

<img src="assets/admin_portal_configuration.png" alt="Gruxi admin portal configuration editor">


## Documentation

See the [Gruxi docs](https://gruxi.org/docs/introduction/getting-started/) for installation and configuration details and the [changelog](CHANGELOG.md) for release history.

## Performance

Gruxi 1.0.0 served **186,918 requests per second** at **25–30% CPU utilization** in a localhost static-file benchmark.

The test environment:

- **CPU:** AMD Ryzen 9 9950X3D
- **Memory:** DDR5-4800
- **Storage:** Samsung 9100 PRO 4 TB SSD
- **OS:** Windows 11
- **Configuration:** Production mode, file cache enabled, TLS disabled, and error-only logging
- **Workload:** Default `index.html`

The benchmark was performed using [Oha](https://github.com/hatoo/oha), with 1,000,000 requests and 100 concurrent clients.

```powershell
.\oha-windows-amd64.exe -c 100 -n 1000000 --no-tui http://127.0.0.1
```

[View benchmark screenshot](assets/performance-test-230426-static-files.png)

Results represent a localhost benchmark with cached static content. Actual performance will vary depending on workload and deployment environment.

## License

Gruxi's source code is licensed under the [MIT License](LICENSE).

The Gruxi name, logos, and branding assets are subject to a separate [trademark and branding policy](TRADEMARK.md).

## Support and contributions

Bug reports, feature requests, and contributions are welcome.

- [Report a bug or request a feature](https://github.com/DaevTech/Gruxi/issues)
- [Submit a pull request](https://github.com/DaevTech/Gruxi/pulls)

Best-effort support is available at [contact@gruxi.org](mailto:contact@gruxi.org).

For commercial support, consulting, or sponsorship opportunities, please contact us by email.
