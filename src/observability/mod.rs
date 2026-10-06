use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
mod http_metrics;
pub use http_metrics::track_http_requests;

pub fn install_metrics_recorder() -> PrometheusHandle {
    PrometheusBuilder::new()
        .install_recorder()
        .expect("failed to install Prometheus metrics recorder")
}
