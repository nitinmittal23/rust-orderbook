use sqlx::{PgPool, Postgres, pool::PoolConnection};
use std::sync::Arc;
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{
    application::{
        admin::AdminService,
        market_data::MarketDataService,
        trading::{TradingService, TradingServiceError},
        user::UserService,
    },
    exchange::Exchange,
    persistence::postgres::command_journal,
};

#[derive(Clone)]
pub struct AppState {
    pub(crate) exchange: Arc<Mutex<Exchange>>,
    pub(crate) db: PgPool,
    pub(crate) trading_service: TradingService,
    pub(crate) admin_service: AdminService,
    pub(crate) user_service: UserService,
    pub(crate) market_data_service: MarketDataService,
}

impl AppState {
    pub async fn new(
        exchange: Exchange,
        db: PgPool,
        matcher_connection: PoolConnection<Postgres>,
    ) -> Result<(Self, JoinHandle<Result<(), TradingServiceError>>), TradingServiceError> {
        let exchange = Arc::new(Mutex::new(exchange));
        let writer_connection = command_journal::open_writer(&db)
            .await
            .map_err(TradingServiceError::Database)?;
        let (trading_service, worker) =
            TradingService::start(exchange.clone(), matcher_connection, writer_connection).await?;
        let admin_service = AdminService::new(exchange.clone(), db.clone());
        let user_service = UserService::new(db.clone());
        let market_data_service = MarketDataService::new(db.clone());
        Ok((
            Self {
                exchange,
                db,
                trading_service,
                admin_service,
                user_service,
                market_data_service,
            },
            worker,
        ))
    }
}
