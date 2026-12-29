use orderbook::{
    api::{self, AppState},
    application::{
        loader::load_exchange,
        order_projection::{finish_outstanding_orders, run_order_projector},
        standby::run_standby,
    },
    observability::install_metrics_recorder,
    persistence::postgres::{command_journal, create_pool},
};

enum StartupMode {
    Active,
    Standby { auto_promote: bool },
    OrderProjector,
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    let args: Vec<_> = std::env::args().skip(1).collect();
    let mode = match args.as_slice() {
        [] => StartupMode::Active,
        [project] if project == "--project-orders" => StartupMode::OrderProjector,
        [standby] if standby == "--standby" => StartupMode::Standby {
            auto_promote: false,
        },
        [standby, promote] if standby == "--standby" && promote == "--auto-promote" => {
            StartupMode::Standby { auto_promote: true }
        }
        _ => {
            eprintln!("Usage: orderbook [--standby [--auto-promote] | --project-orders]");
            std::process::exit(2);
        }
    };

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");

    let db = create_pool(&database_url)
        .await
        .expect("failed to connect to PostgreSQL");
    let connections = match mode {
        StartupMode::OrderProjector => {
            run_order_projector(&db)
                .await
                .expect("order projector failed");
            return;
        }
        StartupMode::Active => command_journal::try_open_trading(&db)
            .await
            .expect("failed to acquire trading locks")
            .expect("another trading instance holds a database lock"),
        StartupMode::Standby { auto_promote } => {
            let connections = run_standby(&db, auto_promote)
                .await
                .expect("standby matcher failed");
            println!("Standby acquired both trading locks. Recovering before serving HTTP.");
            connections
        }
    };

    let metrics_handle = install_metrics_recorder();
    // Restore a complete accounting snapshot before recovering unfinished commands.
    finish_outstanding_orders(&db)
        .await
        .expect("failed to finish outstanding order accounting");
    let exchange = load_exchange(&db)
        .await
        .expect("failed to restore exchange");

    let defer_accounting = std::env::var("ORDERBOOK_ASYNC_ACCOUNTING").as_deref() == Ok("1");
    let (state, worker) = AppState::new(exchange, db, connections, defer_accounting)
        .await
        .expect("failed to recover trading commands");
    let app = api::router(state, metrics_handle);

    let bind_addr =
        std::env::var("ORDERBOOK_BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("failed to bind server address");
    println!(
        "Active matcher serving HTTP at {}",
        listener.local_addr().unwrap()
    );

    tokio::select! {
        result = axum::serve(listener, app) => result.expect("server failed"),
        result = worker => {
            result.expect("trading worker panicked").expect("trading worker failed");
        }
    }
}
