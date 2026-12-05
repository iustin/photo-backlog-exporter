use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use prometheus_client::registry::Registry;
use tokio::net::TcpListener;

use crate::{cli, prometheus};

pub fn build_app(opts: cli::CliOptions) -> (SocketAddr, Router) {
    let addr = SocketAddr::from((opts.listen, opts.port));
    let r2 = Arc::new(prometheus::registry_for(cli::collector_from_args(opts)));

    // build our application with a route
    let app = Router::new().route(
        "/metrics",
        get({
            let req_registry = Arc::clone(&r2);
            move || metrics(req_registry)
        }),
    );
    (addr, app)
}

pub async fn run_daemon(addr: SocketAddr, app: Router) -> Result<(), String> {
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("Failed to bind to {addr}: {e}"))?;
    axum::serve(listener, app)
        .await
        .map_err(|e| format!("Server error: {e}"))
}

// metrics handler
async fn metrics(registry: Arc<Registry>) -> Response {
    match prometheus::encode_registry(&registry) {
        Ok(buffer) => ([(header::CONTENT_TYPE, prometheus::CONTENT_TYPE)], buffer).into_response(),
        Err(e) => {
            log::error!("Failed to encode metrics: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to encode metrics\n",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use ::axum_test::TestServer;
    use speculoos::prelude::*;

    use tempfile::tempdir;
    use tokio::net::TcpListener;

    use crate::{cli, daemon::run_daemon};

    /// A collector that always fails to encode.
    #[derive(Debug)]
    struct FailingCollector;

    impl prometheus_client::collector::Collector for FailingCollector {
        fn encode(
            &self,
            _encoder: prometheus_client::encoding::DescriptorEncoder,
        ) -> Result<(), std::fmt::Error> {
            Err(std::fmt::Error)
        }
    }

    #[tokio::test]
    async fn test_metrics_encode_error() {
        let mut registry = prometheus_client::registry::Registry::default();
        registry.register_collector(Box::new(FailingCollector));
        let response = super::metrics(std::sync::Arc::new(registry)).await;
        assert_that!(response.status()).is_equal_to(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_metrics() {
        let temp_dir = tempdir().unwrap();
        let temp_dir_str = temp_dir.path().to_str().expect("convert tempdir to str");
        std::fs::File::create(temp_dir.path().join("test1.nef")).unwrap();
        std::fs::File::create(temp_dir.path().join("test2.nef")).unwrap();

        let opts = cli::parse_args_from(&["--path", temp_dir_str]).expect("parse_args");
        let (_addr, app) = super::build_app(opts);
        let server = TestServer::new(app);
        let response = server.get("/metrics").await;
        response.assert_status_ok();
        response.assert_header("content-type", "text/plain; version=0.0.4; charset=utf-8");
        let raw_text = response.text();
        assert_that!(raw_text).contains("photo_backlog_counts{kind=\"folders\"} 1");
        assert_that!(raw_text).contains("photo_backlog_counts{kind=\"photos\"} 2");
        assert_that!(raw_text).contains("photo_backlog_ages_count 2");
        assert_that!(raw_text).contains("photo_backlog_processing_time_seconds ");
        // OpenMetrics-only marker, must not be in the Prometheus text format.
        assert_that!(raw_text).does_not_contain("# EOF");
    }

    #[tokio::test]
    async fn test_bind_conflict() {
        // First, create and initialize app.
        let temp_dir = tempdir().unwrap();
        let temp_dir_str = temp_dir.path().to_str().expect("convert tempdir to str");
        let opts = cli::parse_args_from(&["--path", temp_dir_str]).expect("parse_args");
        let (_addr, app) = super::build_app(opts);

        // Bind to a random localhost port, and remember the full address,
        // including port.
        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0);
        let listener = TcpListener::bind(&socket).await;
        let ok_listener = assert_that!(listener).is_ok().subject;
        let local_addr = ok_listener.local_addr();
        let addr_with_port = assert_that!(local_addr).is_ok().subject;

        // Now try to run a demon against the same address/port combination,
        // which should fail.
        let result = run_daemon(*addr_with_port, app).await;
        assert_that!(result).is_err().contains("Failed to bind to");
    }
}
