use orderbook::{
    api::{self, AppState},
    application::loader::load_exchange,
    observability::install_metrics_recorder,
    persistence::postgres::{command_journal, create_pool},
};

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    let metrics_handle = install_metrics_recorder();

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");

    let db = create_pool(&database_url)
        .await
        .expect("failed to connect to PostgreSQL");
    let matcher = command_journal::open_matcher(&db)
        .await
        .expect("failed to acquire the trading matcher connection");
    let exchange = load_exchange(&db)
        .await
        .expect("failed to restore exchange");

    let (state, worker) = AppState::new(exchange, db, matcher)
        .await
        .expect("failed to recover trading commands");
    let app = api::router(state, metrics_handle);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .expect("failed to bind server address");

    tokio::select! {
        result = axum::serve(listener, app) => result.expect("server failed"),
        result = worker => {
            result.expect("trading worker panicked").expect("trading worker failed");
        }
    }
}
