use std::time::Duration;

use chrono::DateTime;
use sqlx::PgPool;
use tokio::time::sleep;

use crate::persistence::postgres::command_journal;

use super::{
    command_record::{CommandRecordError, decode_command},
    settlement_record::{OrderEffects, SettlementRecord, decode_settlement},
    trading::{EngineResult, TradingServiceError, TradingWorker},
};

#[derive(Debug)]
pub enum OrderProjectionError {
    Database(sqlx::Error),
    Command {
        sequence: i64,
        error: CommandRecordError,
    },
    Settlement {
        sequence: i64,
        error: serde_json::Error,
    },
    InvalidRecord {
        sequence: i64,
    },
    Write {
        sequence: i64,
        error: TradingServiceError,
    },
}

pub async fn finish_outstanding_orders(db: &PgPool) -> Result<(), OrderProjectionError> {
    while project_next(db).await?.is_some() {}
    Ok(())
}

pub async fn run_order_projector(db: &PgPool) -> Result<(), OrderProjectionError> {
    println!("Order accounting writer started.");
    loop {
        let mut latest = None;
        while let Some(sequence) = project_next(db).await? {
            latest = Some(sequence);
        }
        if let Some(sequence) = latest {
            println!("Order accounting written through command {sequence}.");
        }
        sleep(Duration::from_millis(250)).await;
    }
}

/// Write one saved order. The accounting rows and completion flag commit together.
pub async fn project_next(db: &PgPool) -> Result<Option<i64>, OrderProjectionError> {
    let mut transaction = db.begin().await.map_err(OrderProjectionError::Database)?;
    // Keep the row locked until both the writes and the completion flag commit.
    let Some(entry) = command_journal::lock_next_unwritten(transaction.as_mut())
        .await
        .map_err(OrderProjectionError::Database)?
    else {
        return Ok(None);
    };

    let sequence = entry.sequence;
    let (command_sequence, command) = decode_command(&entry.command_json)
        .map_err(|error| OrderProjectionError::Command { sequence, error })?;
    let SettlementRecord::V1 {
        context,
        operation_id,
        recorded_at_micros,
        effects,
    } = decode_settlement(&entry.settlement_json)
        .map_err(|error| OrderProjectionError::Settlement { sequence, error })?;
    if i64::try_from(command_sequence.get()) != Ok(sequence) {
        return Err(OrderProjectionError::InvalidRecord { sequence });
    }
    let recorded_at = DateTime::from_timestamp_micros(recorded_at_micros)
        .ok_or(OrderProjectionError::InvalidRecord { sequence })?;
    let result = match effects {
        OrderEffects::Placed(order) => EngineResult::Placed(order),
        OrderEffects::Cancelled(order) => EngineResult::Cancelled(order),
    };

    TradingWorker::write_order_effects(
        transaction.as_mut(),
        context,
        command,
        &result,
        operation_id,
        recorded_at,
    )
    .await
    .map_err(|error| OrderProjectionError::Write { sequence, error })?;
    command_journal::mark_accounting_written(transaction.as_mut(), sequence)
        .await
        .map_err(OrderProjectionError::Database)?;
    transaction
        .commit()
        .await
        .map_err(OrderProjectionError::Database)?;
    Ok(Some(sequence))
}
