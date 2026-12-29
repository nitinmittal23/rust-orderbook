use crate::observability::track_http_requests;
use axum::{
    Extension, Router, middleware,
    routing::{delete, get, post},
};
use metrics_exporter_prometheus::PrometheusHandle;
pub use state::AppState;

mod account_orders;
mod book_events;
mod decimal;
mod dto;
mod error;
mod handlers;
pub(crate) mod order_receipt;
mod state;

pub fn router(state: AppState, metrics_handle: PrometheusHandle) -> Router {
    Router::new()
        .route("/health", get(handlers::health))
        .route("/metrics", get(handlers::metrics))
        .route(
            "/markets/{base}/{quote}/book-ticker",
            get(handlers::book_ticker),
        )
        .route("/markets/{base}/{quote}/stats", get(handlers::market_stats))
        .route("/orders/limit", post(handlers::place_limit_order))
        .route("/markets/{base}/{quote}/orders", get(handlers::open_orders))
        .route("/account/orders", get(handlers::account_orders))
        .route(
            "/account/order-requests/{request_id}",
            get(handlers::order_request_receipt),
        )
        .route("/account/trades", get(handlers::account_trades))
        .route("/account/balances", get(handlers::account_balances))
        .route("/orders/market", post(handlers::place_market_order))
        .route("/orders/stop-limit", post(handlers::place_stop_limit_order))
        .route("/balances/{asset}", get(handlers::get_balance))
        .route(
            "/markets/{base}/{quote}/orders/{order_id}",
            delete(handlers::cancel_limit_order),
        )
        .route("/admin/assets", post(handlers::create_asset))
        .route("/admin/markets", post(handlers::create_market))
        .route("/users", post(handlers::create_user))
        .route(
            "/admin/users/{user_id}/deposits",
            post(handlers::deposit_asset),
        )
        .route("/markets", get(handlers::list_markets))
        .route("/markets/{base}/{quote}/depth", get(handlers::market_depth))
        .route(
            "/markets/{base}/{quote}/book-events",
            get(book_events::stream),
        )
        .route(
            "/markets/{base}/{quote}/trades",
            get(handlers::recent_trades),
        )
        .route(
            "/markets/{base}/{quote}/candles",
            get(handlers::get_candles),
        )
        .layer(middleware::from_fn(track_http_requests))
        .layer(Extension(metrics_handle))
        .with_state(state)
}
