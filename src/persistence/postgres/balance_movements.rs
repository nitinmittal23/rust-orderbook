use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgConnection, types::BigDecimal};
use uuid::Uuid;

#[derive(Debug)]
pub struct BalanceMovementInsert {
    pub operation_id: Uuid,
    pub user_id: i64,
    pub asset_id: i64,
    pub available_delta_atomic: BigDecimal,
    pub locked_delta_atomic: BigDecimal,
    pub movement_type: String,
    pub order_id: Option<i64>,
    pub trade_id: Option<i64>,
}

#[derive(Debug, FromRow)]
pub struct BalanceMovementRecord {
    pub id: i64,
    pub operation_id: Uuid,
    pub user_id: i64,
    pub asset_id: i64,
    pub available_delta_atomic: BigDecimal,
    pub locked_delta_atomic: BigDecimal,
    pub movement_type: String,
    pub order_id: Option<i64>,
    pub trade_id: Option<i64>,
}

pub async fn insert(
    connection: &mut PgConnection,
    movement: &BalanceMovementInsert,
) -> Result<BalanceMovementRecord, sqlx::Error> {
    sqlx::query_as::<_, BalanceMovementRecord>(
        r#"
        INSERT INTO balance_movements (
            operation_id,
            user_id,
            asset_id,
            available_delta_atomic,
            locked_delta_atomic,
            movement_type,
            order_id,
            trade_id
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        RETURNING
            id,
            operation_id,
            user_id,
            asset_id,
            available_delta_atomic,
            locked_delta_atomic,
            movement_type,
            order_id,
            trade_id
        "#,
    )
    .bind(movement.operation_id)
    .bind(movement.user_id)
    .bind(movement.asset_id)
    .bind(&movement.available_delta_atomic)
    .bind(&movement.locked_delta_atomic)
    .bind(&movement.movement_type)
    .bind(movement.order_id)
    .bind(movement.trade_id)
    .fetch_one(connection)
    .await
}

pub(crate) async fn insert_batch(
    connection: &mut PgConnection,
    movements: Vec<BalanceMovementInsert>,
    recorded_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if movements.is_empty() {
        return Ok(());
    }

    let count = movements.len();
    let mut operation_ids = Vec::with_capacity(count);
    let mut user_ids = Vec::with_capacity(count);
    let mut asset_ids = Vec::with_capacity(count);
    let mut available_deltas = Vec::with_capacity(count);
    let mut locked_deltas = Vec::with_capacity(count);
    let mut movement_types = Vec::with_capacity(count);
    let mut order_ids = Vec::with_capacity(count);
    let mut trade_ids = Vec::with_capacity(count);
    for movement in movements {
        operation_ids.push(movement.operation_id);
        user_ids.push(movement.user_id);
        asset_ids.push(movement.asset_id);
        available_deltas.push(movement.available_delta_atomic);
        locked_deltas.push(movement.locked_delta_atomic);
        movement_types.push(movement.movement_type);
        order_ids.push(movement.order_id);
        trade_ids.push(movement.trade_id);
    }

    sqlx::query(
        r#"
        INSERT INTO balance_movements (
            operation_id, user_id, asset_id, available_delta_atomic,
            locked_delta_atomic, movement_type, order_id, trade_id, created_at
        )
        SELECT operation_id, user_id, asset_id, available_delta_atomic,
            locked_delta_atomic, movement_type, order_id, trade_id, $9
        FROM UNNEST(
            $1::UUID[], $2::BIGINT[], $3::BIGINT[], $4::NUMERIC[],
            $5::NUMERIC[], $6::TEXT[], $7::BIGINT[], $8::BIGINT[]
        ) WITH ORDINALITY AS movements(
            operation_id, user_id, asset_id, available_delta_atomic,
            locked_delta_atomic, movement_type, order_id, trade_id, position
        )
        ORDER BY position
        "#,
    )
    .bind(operation_ids)
    .bind(user_ids)
    .bind(asset_ids)
    .bind(available_deltas)
    .bind(locked_deltas)
    .bind(movement_types)
    .bind(order_ids)
    .bind(trade_ids)
    .bind(recorded_at)
    .execute(connection)
    .await?;
    Ok(())
}
