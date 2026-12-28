use sqlx::{PgConnection, PgPool, Postgres, pool::PoolConnection};

// A new instance must hold both locks before it recovers or starts processing.
const TRADING_WORKER_LOCK: i64 = 0x41535452415f4f42;
const JOURNAL_WRITER_LOCK: i64 = 0x41535452415f4f43;

pub async fn open_matcher(db: &PgPool) -> Result<PoolConnection<Postgres>, sqlx::Error> {
    open_locked(db, TRADING_WORKER_LOCK).await
}

pub async fn open_writer(db: &PgPool) -> Result<PoolConnection<Postgres>, sqlx::Error> {
    open_locked(db, JOURNAL_WRITER_LOCK).await
}

async fn open_locked(db: &PgPool, lock: i64) -> Result<PoolConnection<Postgres>, sqlx::Error> {
    let mut connection = db.acquire().await?;
    // The lock belongs to this connection. Close it instead of returning it to the pool.
    connection.close_on_drop();
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(lock)
        .fetch_one(&mut *connection)
        .await?;
    if !acquired {
        return Err(sqlx::Error::Protocol(
            "another trading instance holds the database lock".into(),
        ));
    }
    sqlx::query("SET synchronous_commit = on")
        .execute(&mut *connection)
        .await?;
    Ok(connection)
}

pub async fn append_batch(
    connection: &mut PgConnection,
    sequences: &[i64],
    records: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO trading_command_journal (sequence, command_json)
         SELECT sequence, record FROM UNNEST($1::BIGINT[], $2::TEXT[]) AS batch(sequence, record)",
    )
    .bind(sequences)
    .bind(records)
    .execute(connection)
    .await?;
    Ok(())
}

pub async fn pending(connection: &mut PgConnection) -> Result<Vec<(i64, String)>, sqlx::Error> {
    sqlx::query_as("SELECT sequence, command_json FROM trading_command_journal WHERE outcome IS NULL ORDER BY sequence")
        .fetch_all(connection)
        .await
}

pub async fn last_sequence(connection: &mut PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COALESCE(MAX(sequence), 0) FROM trading_command_journal")
        .fetch_one(connection)
        .await
}

pub async fn finish(
    connection: &mut PgConnection,
    sequence: i64,
    applied: bool,
) -> Result<(), sqlx::Error> {
    let outcome = if applied { "applied" } else { "rejected" };
    let result = sqlx::query(
        "UPDATE trading_command_journal SET outcome = $2 WHERE sequence = $1 AND outcome IS NULL",
    )
    .bind(sequence)
    .bind(outcome)
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(sqlx::Error::Protocol(
            "expected one pending trading command".into(),
        ));
    }
    Ok(())
}
