use std::collections::HashMap;

use chrono::{DateTime, Utc};
use num_traits::ToPrimitive;
use sqlx::{FromRow, PgConnection, types::BigDecimal};

use crate::{
    application::{
        command_record::decode_command,
        settlement_record::{OrderEffects, SettlementRecord, decode_settlement},
        trading::EngineCommand,
    },
    domain::{
        order::{OrderStateChange, OrderStatus, Side},
        pair::TradingPair,
        primitives::{Price, Quantity},
    },
    exchange::{MarketOrderRequest, OrderPlacementResult},
    persistence::postgres::command_journal,
};

use super::{
    dto::AccountOrderResponse, error::ApiError, order_receipt::format_amount, state::AppState,
};

#[derive(FromRow)]
struct AccountOrderRecord {
    id: i64,
    base: String,
    quote: String,
    side: String,
    kind: String,
    status: String,
    original_quantity_atomic: BigDecimal,
    remaining_quantity_atomic: BigDecimal,
    limit_price_atomic: Option<BigDecimal>,
    base_decimals: i16,
    quote_decimals: i16,
    created_at: DateTime<Utc>,
}

fn unavailable() -> ApiError {
    ApiError::internal("ORDERS_UNAVAILABLE", "account orders could not be loaded")
}

fn as_response(record: AccountOrderRecord) -> Result<AccountOrderResponse, ApiError> {
    let base_decimals = u8::try_from(record.base_decimals).map_err(|_| unavailable())?;
    let quote_decimals = u8::try_from(record.quote_decimals).map_err(|_| unavailable())?;
    let amount = |value: &BigDecimal, decimals| {
        format_amount(value.to_u128().ok_or_else(unavailable)?, decimals)
    };
    Ok(AccountOrderResponse {
        order_id: record.id.to_string(),
        base: record.base,
        quote: record.quote,
        side: record.side.to_ascii_lowercase(),
        kind: record.kind.to_ascii_lowercase().replace('_', "-"),
        status: record.status.to_ascii_lowercase().replace('_', "-"),
        original_quantity: amount(&record.original_quantity_atomic, base_decimals)?,
        remaining_quantity: amount(&record.remaining_quantity_atomic, base_decimals)?,
        price: record
            .limit_price_atomic
            .as_ref()
            .map(|value| amount(value, quote_decimals))
            .transpose()?,
        created_at: record.created_at.to_rfc3339(),
    })
}

fn status_name(status: OrderStatus) -> &'static str {
    match status {
        OrderStatus::PendingTrigger => "PENDING_TRIGGER",
        OrderStatus::Open => "OPEN",
        OrderStatus::PartiallyFilled => "PARTIALLY_FILLED",
        OrderStatus::Filled => "FILLED",
        OrderStatus::Cancelled => "CANCELLED",
        OrderStatus::Expired => "EXPIRED",
    }
}

fn is_open(status: &str) -> bool {
    matches!(status, "PENDING_TRIGGER" | "OPEN" | "PARTIALLY_FILLED")
}

async fn stored_orders(
    connection: &mut PgConnection,
    user: i64,
    market: Option<(&str, &str)>,
    limit: i64,
) -> Result<Vec<AccountOrderRecord>, ApiError> {
    sqlx::query_as(
        "SELECT o.id, b.symbol AS base, q.symbol AS quote, o.side, o.kind, o.status,
                o.original_quantity_atomic, o.remaining_quantity_atomic, o.limit_price_atomic,
                b.decimals AS base_decimals, q.decimals AS quote_decimals, o.created_at
         FROM orders o JOIN markets m ON m.id = o.market_id
         JOIN assets b ON b.id = m.base_asset_id JOIN assets q ON q.id = m.quote_asset_id
         WHERE o.user_id = $1 AND ($2::TEXT IS NULL OR
           (b.symbol = $2 AND q.symbol = $3 AND o.status IN ('PENDING_TRIGGER','OPEN','PARTIALLY_FILLED')))
         ORDER BY o.created_at DESC, o.id DESC LIMIT $4",
    )
    .bind(user)
    .bind(market.map(|(base, _)| base))
    .bind(market.map(|(_, quote)| quote))
    .bind(limit)
    .fetch_all(connection)
    .await
    .map_err(|_| unavailable())
}

fn placement_fields(
    command: &EngineCommand,
) -> Option<(&TradingPair, Side, &'static str, Quantity, Option<Price>)> {
    Some(match command {
        EngineCommand::Limit(order) => (
            &order.pair,
            order.side,
            "LIMIT",
            order.quantity,
            Some(order.price),
        ),
        EngineCommand::StopLimit(order) => (
            &order.pair,
            order.side,
            "STOP_LIMIT",
            order.quantity,
            Some(order.limit_price),
        ),
        EngineCommand::Market(order) => match order.request {
            MarketOrderRequest::Buy { quantity, .. } => {
                (&order.pair, Side::Buy, "MARKET", quantity, None)
            }
            MarketOrderRequest::Sell { quantity } => {
                (&order.pair, Side::Sell, "MARKET", quantity, None)
            }
        },
        _ => return None,
    })
}

fn pending_placement(
    command: &EngineCommand,
    order: &OrderPlacementResult,
    created_at: DateTime<Utc>,
    decimals: &HashMap<String, i16>,
    market: Option<(&str, &str)>,
) -> Result<Option<AccountOrderRecord>, ApiError> {
    let (pair, side, kind, quantity, price) = placement_fields(command).ok_or_else(unavailable)?;
    let base = pair.base().as_str();
    let quote = pair.quote().as_str();
    if market.is_some_and(|pair| pair != (base, quote)) {
        return Ok(None);
    }
    let change = order
        .order_changes()
        .iter()
        .find(|change| change.order_id() == order.order_id())
        .ok_or_else(unavailable)?;
    Ok(Some(AccountOrderRecord {
        id: i64::try_from(order.order_id().value()).map_err(|_| unavailable())?,
        base: base.to_owned(),
        quote: quote.to_owned(),
        side: match side {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        }
        .to_owned(),
        kind: kind.to_owned(),
        status: status_name(change.status()).to_owned(),
        original_quantity_atomic: BigDecimal::from(quantity.value()),
        remaining_quantity_atomic: BigDecimal::from(change.remaining_quantity().value()),
        limit_price_atomic: price.map(|price| BigDecimal::from(price.value())),
        base_decimals: *decimals.get(base).ok_or_else(unavailable)?,
        quote_decimals: *decimals.get(quote).ok_or_else(unavailable)?,
        created_at,
    }))
}

pub(super) async fn read_orders(
    state: &AppState,
    user: i64,
    market: Option<(&str, &str)>,
) -> Result<Vec<AccountOrderResponse>, ApiError> {
    let limit = if market.is_some() { 100 } else { 200 };
    if !state.defer_accounting {
        let mut connection = state.db.acquire().await.map_err(|_| unavailable())?;
        return stored_orders(&mut connection, user, market, limit)
            .await?
            .into_iter()
            .map(as_response)
            .collect();
    }

    // Read the persisted rows and journal overlay from the same snapshot so each
    // change is visible on one side even if the writer commits during this request.
    let mut snapshot = state.db.begin().await.map_err(|_| unavailable())?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(snapshot.as_mut())
        .await
        .map_err(|_| unavailable())?;
    let pending = command_journal::unwritten_settlements(snapshot.as_mut())
        .await
        .map_err(|_| unavailable())?;
    let mut added = Vec::new();
    let mut changes = HashMap::<i64, OrderStateChange>::new();
    if !pending.is_empty() {
        let decimals: Vec<(String, i16)> = sqlx::query_as("SELECT symbol, decimals FROM assets")
            .fetch_all(snapshot.as_mut())
            .await
            .map_err(|_| unavailable())?;
        let decimals = decimals.into_iter().collect();
        for entry in pending {
            let SettlementRecord::V1 {
                context,
                recorded_at_micros,
                effects,
                ..
            } = decode_settlement(&entry.settlement_json).map_err(|_| unavailable())?;
            let updates = match &effects {
                OrderEffects::Placed(order) => {
                    if context.user_id == user {
                        let (sequence, command) =
                            decode_command(&entry.command_json).map_err(|_| unavailable())?;
                        if i64::try_from(sequence.get()) != Ok(entry.sequence) {
                            return Err(unavailable());
                        }
                        let recorded_at = DateTime::from_timestamp_micros(recorded_at_micros)
                            .ok_or_else(unavailable)?;
                        if let Some(row) =
                            pending_placement(&command, order, recorded_at, &decimals, market)?
                        {
                            added.push(row);
                        }
                    }
                    order.order_changes()
                }
                OrderEffects::Cancelled(order) => std::slice::from_ref(order.order_change()),
            };
            for change in updates {
                let id = i64::try_from(change.order_id().value()).map_err(|_| unavailable())?;
                changes.insert(id, *change);
            }
        }
    }
    // A journaled cancellation can remove a row from the top 100 open orders.
    let extra = if market.is_some() {
        i64::try_from(changes.len()).map_err(|_| unavailable())?
    } else {
        0
    };
    let mut rows = stored_orders(snapshot.as_mut(), user, market, limit + extra).await?;
    snapshot.commit().await.map_err(|_| unavailable())?;
    rows.extend(added);
    for row in &mut rows {
        if let Some(change) = changes.get(&row.id) {
            row.status = status_name(change.status()).to_owned();
            row.remaining_quantity_atomic = BigDecimal::from(change.remaining_quantity().value());
        }
    }
    if market.is_some() {
        rows.retain(|row| is_open(&row.status));
    }
    rows.sort_unstable_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    rows.truncate(limit as usize);
    rows.into_iter().map(as_response).collect()
}
