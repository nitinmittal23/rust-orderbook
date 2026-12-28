use sqlx::{FromRow, PgConnection, types::BigDecimal};

use crate::domain::primitives::AssetAmount;

#[derive(Debug, FromRow)]
pub struct BalanceRecord {
    pub user_id: i64,
    pub asset_id: i64,
    pub available_atomic: BigDecimal,
    pub locked_atomic: BigDecimal,
}

pub async fn upsert(
    connection: &mut PgConnection,
    user_id: i64,
    asset_id: i64,
    available: AssetAmount,
    locked: AssetAmount,
) -> Result<BalanceRecord, sqlx::Error> {
    sqlx::query_as::<_, BalanceRecord>(
        r#"
        INSERT into balances (user_id, asset_id, available_atomic, locked_atomic)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (user_id, asset_id)
        DO UPDATE SET
            available_atomic = EXCLUDED.available_atomic,
            locked_atomic = EXCLUDED.locked_atomic,
            updated_at = NOW()
        RETURNING user_id, asset_id, available_atomic, locked_atomic
        "#,
    )
    .bind(user_id)
    .bind(asset_id)
    .bind(BigDecimal::from(available.value()))
    .bind(BigDecimal::from(locked.value()))
    .fetch_one(connection)
    .await
}

pub(crate) struct BalanceWrite {
    pub user_id: i64,
    pub asset_id: i64,
    pub available: AssetAmount,
    pub locked: AssetAmount,
}

pub(crate) async fn upsert_batch(
    connection: &mut PgConnection,
    balances: &[BalanceWrite],
) -> Result<(), sqlx::Error> {
    if balances.is_empty() {
        return Ok(());
    }

    let mut user_ids = Vec::with_capacity(balances.len());
    let mut asset_ids = Vec::with_capacity(balances.len());
    let mut available = Vec::with_capacity(balances.len());
    let mut locked = Vec::with_capacity(balances.len());
    for balance in balances {
        user_ids.push(balance.user_id);
        asset_ids.push(balance.asset_id);
        available.push(BigDecimal::from(balance.available.value()));
        locked.push(BigDecimal::from(balance.locked.value()));
    }

    sqlx::query(
        r#"
        INSERT INTO balances (user_id, asset_id, available_atomic, locked_atomic)
        SELECT user_id, asset_id, available_atomic, locked_atomic
        FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::NUMERIC[], $4::NUMERIC[])
            AS updates(user_id, asset_id, available_atomic, locked_atomic)
        ON CONFLICT (user_id, asset_id)
        DO UPDATE SET
            available_atomic = EXCLUDED.available_atomic,
            locked_atomic = EXCLUDED.locked_atomic,
            updated_at = NOW()
        "#,
    )
    .bind(user_ids)
    .bind(asset_ids)
    .bind(available)
    .bind(locked)
    .execute(connection)
    .await?;
    Ok(())
}

pub async fn list_all(connection: &mut PgConnection) -> Result<Vec<BalanceRecord>, sqlx::Error> {
    sqlx::query_as::<_, BalanceRecord>(
        r#"
        SELECT
            user_id, asset_id, available_atomic, locked_atomic
        FROM balances
        ORDER BY user_id ASC, asset_id ASC
        "#,
    )
    .fetch_all(connection)
    .await
}
