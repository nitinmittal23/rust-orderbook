use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use metrics::counter;

pub async fn track_http_requests(request: Request, next: Next) -> Response {
    let method = request.method().to_string();

    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("unmatched")
        .to_owned();

    let response = next.run(request).await;

    let status = response.status().as_u16().to_string();

    counter!(
        "orderbook_http_requests_total",
        "method" => method,
        "route" => route,
        "status" => status,
    )
    .increment(1);

    response
}
