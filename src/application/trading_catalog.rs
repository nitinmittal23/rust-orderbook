use std::collections::HashMap;

use sqlx::PgPool;

use crate::domain::{pair::TradingPair, primitives::UserId};

use super::{settlement_record::TradingContext, trading::TradingServiceError};

pub(super) struct TradingCatalog {
    pub(super) revision: i64,
    users: HashMap<i64, bool>,
    assets: HashMap<String, (i64, bool)>,
    markets: HashMap<(i64, i64), (i64, bool)>,
}

impl TradingCatalog {
    pub(super) async fn load(db: &PgPool) -> Result<Self, sqlx::Error> {
        let mut snapshot = db.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(snapshot.as_mut())
            .await?;
        let revision = sqlx::query_scalar("SELECT revision FROM trading_catalog_revision")
            .fetch_one(snapshot.as_mut())
            .await?;
        let users: Vec<(i64, bool)> = sqlx::query_as("SELECT id, enabled FROM users")
            .fetch_all(snapshot.as_mut())
            .await?;
        let assets: Vec<(String, i64, bool)> =
            sqlx::query_as("SELECT symbol, id, enabled FROM assets")
                .fetch_all(snapshot.as_mut())
                .await?;
        let markets: Vec<(i64, i64, i64, bool)> =
            sqlx::query_as("SELECT base_asset_id, quote_asset_id, id, enabled FROM markets")
                .fetch_all(snapshot.as_mut())
                .await?;
        snapshot.commit().await?;
        Ok(Self {
            revision,
            users: users.into_iter().collect(),
            assets: assets
                .into_iter()
                .map(|(symbol, id, enabled)| (symbol, (id, enabled)))
                .collect(),
            markets: markets
                .into_iter()
                .map(|(base, quote, id, enabled)| ((base, quote), (id, enabled)))
                .collect(),
        })
    }

    pub(super) fn order_context(
        &self,
        user: UserId,
        pair: &TradingPair,
    ) -> Result<TradingContext, TradingServiceError> {
        use TradingServiceError::*;

        let user_id = i64::try_from(user.value()).map_err(|_| IdentifierOutOfRange)?;
        if !self.users.get(&user_id).copied().ok_or(UnknownUser)? {
            return Err(UserDisabled);
        }
        let (base_asset_id, base_enabled) = self
            .assets
            .get(pair.base().as_str())
            .copied()
            .ok_or(UnknownBaseAsset)?;
        if !base_enabled {
            return Err(BaseAssetDisabled);
        }
        let (quote_asset_id, quote_enabled) = self
            .assets
            .get(pair.quote().as_str())
            .copied()
            .ok_or(UnknownQuoteAsset)?;
        if !quote_enabled {
            return Err(QuoteAssetDisabled);
        }
        let (market_id, market_enabled) = self
            .markets
            .get(&(base_asset_id, quote_asset_id))
            .copied()
            .ok_or(UnknownMarket)?;
        if !market_enabled {
            return Err(MarketDisabled);
        }
        Ok(TradingContext {
            user_id,
            base_asset_id,
            quote_asset_id,
            market_id,
        })
    }
}
