use super::{
    decimal::format_decimal,
    dto::{
        CancelOrderResponse, OrderPlacementResponse, PlaceStopLimitOrderResponse, TradeResponse,
    },
    error::ApiError,
};
use crate::{
    application::trading::{EngineCommand, EngineResult, TradingServiceError},
    domain::order::Side,
    exchange::{Exchange, OrderCancellationResult, OrderPlacementResult},
};

pub(crate) fn format_amount(value: u128, decimals: u8) -> Result<String, ApiError> {
    format_decimal(value, decimals).map_err(|_| {
        ApiError::internal(
            "DECIMAL_FORMAT_ERROR",
            "response amount could not be formatted",
        )
    })
}

pub(crate) fn placement(
    result: &OrderPlacementResult,
    client_order_id: String,
    base_decimals: u8,
    quote_decimals: u8,
) -> Result<OrderPlacementResponse, ApiError> {
    let trades = result
        .trades()
        .iter()
        .map(|trade| {
            Ok(TradeResponse {
                maker_order_id: trade.maker_order_id().value().to_string(),
                taker_order_id: trade.taker_order_id().value().to_string(),
                taker_side: side_name(trade.taker_side()).to_owned(),
                price: format_amount(trade.price().value(), quote_decimals)?,
                quantity: format_amount(trade.quantity().value(), base_decimals)?,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    Ok(OrderPlacementResponse {
        order_id: result.order_id().value().to_string(),
        trades,
        unfilled_quantity: format_amount(result.unfilled_quantity().value(), base_decimals)?,
        client_order_id,
    })
}

pub(crate) fn cancellation(
    result: &OrderCancellationResult,
    base_decimals: u8,
    quote_decimals: u8,
) -> Result<CancelOrderResponse, ApiError> {
    let order = result.cancelled_order();
    let price = order.limit_price().ok_or_else(|| {
        ApiError::internal(
            "ORDER_CONFIGURATION_ERROR",
            "cancelled limit order has no price",
        )
    })?;
    Ok(CancelOrderResponse {
        order_id: order.id().value().to_string(),
        price: format_amount(price.value(), quote_decimals)?,
        original_quantity: format_amount(order.original_quantity().value(), base_decimals)?,
        remaining_quantity: format_amount(order.remaining_quantity().value(), base_decimals)?,
        side: side_name(order.side()).to_owned(),
    })
}

pub(crate) fn stop_limit(
    result: &OrderPlacementResult,
    client_order_id: String,
) -> PlaceStopLimitOrderResponse {
    PlaceStopLimitOrderResponse {
        order_id: result.order_id().value().to_string(),
        client_order_id,
    }
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

pub(crate) struct ReceiptContext {
    kind: ReceiptKind,
    decimals: Option<(u8, u8)>,
}

enum ReceiptKind {
    Placement(String),
    StopLimit(String),
    Cancellation,
}

impl ReceiptContext {
    pub(crate) fn capture(command: &EngineCommand, exchange: &Exchange) -> Option<Self> {
        let (kind, pair) = match command {
            EngineCommand::Limit(order) => (
                ReceiptKind::Placement(order.client_order_id.clone()),
                &order.pair,
            ),
            EngineCommand::Market(order) => (
                ReceiptKind::Placement(order.client_order_id.clone()),
                &order.pair,
            ),
            EngineCommand::StopLimit(order) => (
                ReceiptKind::StopLimit(order.client_order_id.clone()),
                &order.pair,
            ),
            EngineCommand::Cancel(order) => (ReceiptKind::Cancellation, &order.pair),
            _ => return None,
        };
        let base = exchange.asset(pair.base());
        let quote = exchange.asset(pair.quote());
        let decimals = base
            .zip(quote)
            .map(|(base, quote)| (base.decimals(), quote.decimals()));
        Some(Self { kind, decimals })
    }

    pub(crate) fn render(
        self,
        result: Result<&EngineResult, &TradingServiceError>,
    ) -> (i32, String) {
        let result = match result {
            Ok(result) => result,
            Err(error) => return ApiError::from(error).receipt(),
        };

        let body = match (self.kind, self.decimals, result) {
            (ReceiptKind::Placement(id), Some((base, quote)), EngineResult::Placed(result)) => {
                placement(result, id, base, quote).map(|body| (201, serde_json::to_string(&body)))
            }
            (ReceiptKind::StopLimit(id), _, EngineResult::Placed(result)) => {
                Ok((201, serde_json::to_string(&stop_limit(result, id))))
            }
            (ReceiptKind::Cancellation, Some((base, quote)), EngineResult::Cancelled(result)) => {
                cancellation(result, base, quote).map(|body| (200, serde_json::to_string(&body)))
            }
            _ => Err(ApiError::internal(
                "TRADING_SERVICE_ERROR",
                "order could not be processed",
            )),
        };

        match body {
            Ok((status, Ok(json))) => (status, json),
            Ok((_, Err(_))) => ApiError::internal(
                "TRADING_SERVICE_ERROR",
                "order response could not be encoded",
            )
            .receipt(),
            Err(error) => error.receipt(),
        }
    }
}
