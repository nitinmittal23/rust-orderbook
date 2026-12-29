use sqlx::{PgConnection, PgPool, Postgres, pool::PoolConnection};
use uuid::Uuid;

// A new instance must hold both locks before it recovers or starts processing.
const TRADING_WORKER_LOCK: i64 = 0x41535452415f4f42;
const JOURNAL_WRITER_LOCK: i64 = 0x41535452415f4f43;

pub struct TradingConnections {
    pub(crate) matcher: PoolConnection<Postgres>,
    pub(crate) writer: PoolConnection<Postgres>,
}

pub async fn try_open_trading(db: &PgPool) -> Result<Option<TradingConnections>, sqlx::Error> {
    let Some(matcher) = try_open_locked(db, TRADING_WORKER_LOCK).await? else {
        return Ok(None);
    };
    let Some(writer) = try_open_locked(db, JOURNAL_WRITER_LOCK).await? else {
        // Dropping the matcher connection also releases its lock.
        return Ok(None);
    };
    Ok(Some(TradingConnections { matcher, writer }))
}

async fn try_open_locked(
    db: &PgPool,
    lock: i64,
) -> Result<Option<PoolConnection<Postgres>>, sqlx::Error> {
    let mut connection = db.acquire().await?;
    // The lock belongs to this connection. Close it instead of returning it to the pool.
    connection.close_on_drop();
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(lock)
        .fetch_one(&mut *connection)
        .await?;
    if !acquired {
        return Ok(None);
    }
    sqlx::query("SET synchronous_commit = on")
        .execute(&mut *connection)
        .await?;
    Ok(Some(connection))
}

pub async fn append_batch(
    connection: &mut PgConnection,
    sequences: &[i64],
    records: &[String],
    user_ids: &[Option<i64>],
    request_ids: &[Option<Uuid>],
) -> Result<Vec<(i64, i64)>, sqlx::Error> {
    sqlx::query_as(
        "INSERT INTO trading_command_journal (sequence, command_json, request_user_id, request_id)
         SELECT sequence, record, user_id, request_id
         FROM UNNEST($1::BIGINT[], $2::TEXT[], $3::BIGINT[], $4::UUID[])
              WITH ORDINALITY AS batch(sequence, record, user_id, request_id, position)
         ORDER BY position
         ON CONFLICT (request_user_id, request_id) DO NOTHING
         RETURNING sequence, (SELECT revision FROM trading_catalog_revision)",
    )
    .bind(sequences)
    .bind(records)
    .bind(user_ids)
    .bind(request_ids)
    .fetch_all(connection)
    .await
}

pub async fn pending(
    connection: &mut PgConnection,
) -> Result<Vec<(i64, String, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT sequence, command_json, request_id IS NOT NULL
         FROM trading_command_journal WHERE outcome IS NULL ORDER BY sequence",
    )
    .fetch_all(connection)
    .await
}

#[derive(sqlx::FromRow)]
pub(crate) struct OrderRequestReceipt {
    pub outcome: Option<String>,
    pub response_status: Option<i32>,
    pub response_json: Option<String>,
}

pub(crate) async fn find_receipt(
    db: &PgPool,
    user_id: i64,
    request_id: Uuid,
) -> Result<Option<OrderRequestReceipt>, sqlx::Error> {
    sqlx::query_as(
        "SELECT outcome, response_status, response_json FROM trading_command_journal
         WHERE request_user_id = $1 AND request_id = $2",
    )
    .bind(user_id)
    .bind(request_id)
    .fetch_optional(db)
    .await
}

pub async fn last_sequence(connection: &mut PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COALESCE(MAX(sequence), 0) FROM trading_command_journal")
        .fetch_one(connection)
        .await
}

pub(crate) async fn last_accounted_sequence(
    connection: &mut PgConnection,
) -> Result<i64, sqlx::Error> {
    // A later rejection can be complete while an older order still needs accounting.
    // The restored exchange must replay from before that older order.
    sqlx::query_scalar(
        "SELECT COALESCE(MAX(sequence), 0) FROM trading_command_journal
         WHERE outcome IS NOT NULL AND sequence <= COALESCE(
             (SELECT MIN(sequence)-1 FROM trading_command_journal WHERE NOT accounting_written),
             9223372036854775807::BIGINT
         )",
    )
    .fetch_one(connection)
    .await
}

#[derive(sqlx::FromRow)]
pub struct CompletedCommand {
    pub sequence: i64,
    pub command_json: String,
    pub applied: bool,
}

/// Read the next journal entry when its outcome is visible.
pub async fn next_completed(
    db: &PgPool,
    after_sequence: i64,
) -> Result<Option<CompletedCommand>, sqlx::Error> {
    // Pick the next entry before checking its outcome so a pending entry is never skipped.
    sqlx::query_as(
        "SELECT sequence, command_json, outcome = 'applied' AS applied
         FROM (
             SELECT sequence, command_json, outcome
             FROM trading_command_journal
             WHERE sequence > $1
             ORDER BY sequence
             LIMIT 1
         ) AS next_command
         WHERE outcome IS NOT NULL",
    )
    .bind(after_sequence)
    .fetch_optional(db)
    .await
}

pub async fn finish(
    connection: &mut PgConnection,
    sequence: i64,
    applied: bool,
    receipt: Option<(i32, String)>,
    settlement_json: Option<&str>,
    accounting_written: bool,
) -> Result<(), sqlx::Error> {
    let outcome = if applied { "applied" } else { "rejected" };
    let (response_status, response_json) = receipt
        .map(|(status, json)| (Some(status), Some(json)))
        .unwrap_or_default();
    let result = sqlx::query(
        "UPDATE trading_command_journal
         SET outcome = $2, response_status = $3, response_json = $4, settlement_json = $5, accounting_written = $6
         WHERE sequence = $1 AND outcome IS NULL",
    )
    .bind(sequence)
    .bind(outcome)
    .bind(response_status)
    .bind(response_json)
    .bind(settlement_json)
    .bind(accounting_written)
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(sqlx::Error::Protocol(
            "expected one pending trading command".into(),
        ));
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(crate) struct UnwrittenSettlement {
    pub sequence: i64,
    pub command_json: String,
    pub settlement_json: String,
}

pub(crate) async fn unwritten_settlements(
    connection: &mut PgConnection,
) -> Result<Vec<UnwrittenSettlement>, sqlx::Error> {
    sqlx::query_as(
        "SELECT sequence, command_json, settlement_json FROM trading_command_journal
         WHERE NOT accounting_written ORDER BY sequence",
    )
    .fetch_all(connection)
    .await
}

pub(crate) async fn lock_next_unwritten(
    connection: &mut PgConnection,
) -> Result<Option<UnwrittenSettlement>, sqlx::Error> {
    sqlx::query_as(
        "SELECT sequence, command_json, settlement_json
         FROM trading_command_journal
         WHERE NOT accounting_written
         ORDER BY sequence LIMIT 1 FOR UPDATE",
    )
    .fetch_optional(connection)
    .await
}

pub(crate) async fn mark_accounting_written(
    connection: &mut PgConnection,
    sequence: i64,
) -> Result<(), sqlx::Error> {
    let result = sqlx::query(
        "UPDATE trading_command_journal SET accounting_written = TRUE
         WHERE sequence = $1 AND NOT accounting_written",
    )
    .bind(sequence)
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(sqlx::Error::Protocol(
            "expected one unwritten settlement".into(),
        ));
    }
    Ok(())
}
