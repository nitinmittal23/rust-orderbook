//! The saved outcome of an order, stored alongside its input command and optional HTTP receipt.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::exchange::{OrderCancellationResult, OrderPlacementResult};

use super::trading::{EngineResult, TradingServiceError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradingContext {
    pub user_id: i64,
    pub base_asset_id: i64,
    pub quote_asset_id: i64,
    pub market_id: i64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderEffects<Placement, Cancellation> {
    Placed(Placement),
    Cancelled(Cancellation),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementRecord<Placement = OrderPlacementResult, Cancellation = OrderCancellationResult>
{
    V1 {
        context: TradingContext,
        operation_id: Uuid,
        recorded_at_micros: i64,
        effects: OrderEffects<Placement, Cancellation>,
    },
}

pub(crate) fn encode_settlement(
    context: TradingContext,
    operation_id: Uuid,
    recorded_at: DateTime<Utc>,
    result: &EngineResult,
) -> Result<String, TradingServiceError> {
    let effects = match result {
        EngineResult::Placed(placement) => OrderEffects::Placed(placement),
        EngineResult::Cancelled(cancellation) => OrderEffects::Cancelled(cancellation),
        _ => return Err(TradingServiceError::UnexpectedEngineOutput),
    };
    serde_json::to_string(&SettlementRecord::V1 {
        context,
        operation_id,
        recorded_at_micros: recorded_at.timestamp_micros(),
        effects,
    })
    .map_err(TradingServiceError::JournalEncode)
}

pub fn decode_settlement(json: &str) -> Result<SettlementRecord, serde_json::Error> {
    serde_json::from_str(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            asset::{Asset, AssetSymbol},
            order::Side,
            pair::TradingPair,
            primitives::{AssetAmount, Price, Quantity, UserId},
        },
        exchange::Exchange,
    };

    #[test]
    fn round_trips_fills_and_cancellation_with_large_atomic_amounts() {
        let mut exchange = Exchange::new();
        let base = AssetSymbol::new("BTC").unwrap();
        let quote = AssetSymbol::new("USDT").unwrap();
        for symbol in [&base, &quote] {
            exchange
                .register_asset(Asset::new(symbol.clone(), 0).unwrap())
                .unwrap();
        }
        let pair = TradingPair::new(base.clone(), quote.clone()).unwrap();
        let price = Price::new(u128::from(u64::MAX) + 1).unwrap();
        let quantity = Quantity::new(1);
        exchange
            .create_market(pair.clone(), Price::new(1).unwrap(), quantity)
            .unwrap();
        let buyer = UserId::new(1);
        let seller = UserId::new(2);
        exchange
            .deposit(seller, &base, AssetAmount::new(1))
            .unwrap();
        exchange
            .deposit(buyer, &quote, AssetAmount::new(price.value() * 2))
            .unwrap();

        exchange
            .place_limit_order(seller, &pair, Side::Sell, price, quantity)
            .unwrap();
        let filled = exchange
            .place_limit_order(buyer, &pair, Side::Buy, price, quantity)
            .unwrap();
        assert_eq!(filled.trades().len(), 1);
        let open = exchange
            .place_limit_order(buyer, &pair, Side::Buy, price, quantity)
            .unwrap();
        let cancelled = exchange
            .cancel_order(buyer, &pair, open.order_id())
            .unwrap();

        let context = TradingContext {
            user_id: 1,
            base_asset_id: 2,
            quote_asset_id: 3,
            market_id: 4,
        };
        let recorded_at = DateTime::from_timestamp(5, 0).unwrap();
        let operation_id = Uuid::new_v4();
        for result in [
            EngineResult::Placed(filled),
            EngineResult::Cancelled(cancelled),
        ] {
            let encoded = encode_settlement(context, operation_id, recorded_at, &result).unwrap();
            let effects = match result {
                EngineResult::Placed(filled) => OrderEffects::Placed(filled),
                EngineResult::Cancelled(cancelled) => OrderEffects::Cancelled(cancelled),
                _ => unreachable!(),
            };
            assert_eq!(
                decode_settlement(&encoded).unwrap(),
                SettlementRecord::V1 {
                    context,
                    operation_id,
                    recorded_at_micros: 5_000_000,
                    effects
                },
            );
        }
    }
}
