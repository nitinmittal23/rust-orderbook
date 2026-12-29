use sqlx::PgPool;
use std::sync::Arc;
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{
    application::{
        market_data::MarketDataService,
        trading::{TradingService, TradingServiceError},
    },
    exchange::Exchange,
    persistence::postgres::command_journal::TradingConnections,
};

#[derive(Clone)]
pub struct AppState {
    pub(crate) exchange: Arc<Mutex<Exchange>>,
    pub(crate) db: PgPool,
    pub(crate) trading_service: TradingService,
    pub(crate) market_data_service: MarketDataService,
    pub(crate) defer_accounting: bool,
}

impl AppState {
    pub async fn new(
        exchange: Exchange,
        db: PgPool,
        connections: TradingConnections,
        defer_accounting: bool,
    ) -> Result<(Self, JoinHandle<Result<(), TradingServiceError>>), TradingServiceError> {
        let exchange = Arc::new(Mutex::new(exchange));
        let (trading_service, worker) = TradingService::start(
            exchange.clone(),
            &db,
            connections.matcher,
            connections.writer,
            defer_accounting,
        )
        .await?;
        let market_data_service = MarketDataService::new(db.clone());
        Ok((
            Self {
                exchange,
                db,
                trading_service,
                market_data_service,
                defer_accounting,
            },
            worker,
        ))
    }
}
