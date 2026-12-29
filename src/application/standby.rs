use std::{collections::HashSet, time::Duration};

use sqlx::PgPool;
use tokio::time::sleep;

use crate::{exchange::Exchange, persistence::postgres::command_journal};

use super::{
    command_record::{CommandRecordError, decode_command},
    loader::{ExchangeLoadError, ExchangeSnapshot, load_exchange_snapshot},
    trading::{EngineCommand, TradingServiceError},
};

pub struct StandbyMatcher {
    exchange: Exchange,
    last_completed_sequence: i64,
    deposit_references: HashSet<String>,
}

#[derive(Debug)]
pub enum StandbyError {
    Snapshot(ExchangeLoadError),
    Database(sqlx::Error),
    Decode {
        sequence: i64,
        error: CommandRecordError,
    },
    SequenceMismatch {
        journal: i64,
        record: u64,
    },
    Replay {
        sequence: i64,
        error: TradingServiceError,
    },
}

pub async fn run_standby(
    db: &PgPool,
    auto_promote: bool,
) -> Result<command_journal::TradingConnections, StandbyError> {
    let snapshot = load_exchange_snapshot(db)
        .await
        .map_err(StandbyError::Snapshot)?;
    let mut standby = StandbyMatcher::from_snapshot(snapshot);
    let mut last_reported_sequence = standby.last_completed_sequence();
    println!("Standby loaded snapshot at command {last_reported_sequence}");

    loop {
        if auto_promote
            && let Some(connections) = command_journal::try_open_trading(db)
                .await
                .map_err(StandbyError::Database)?
        {
            return Ok(connections);
        }

        while standby.follow_next(db).await? {}

        let sequence = standby.last_completed_sequence();
        if sequence != last_reported_sequence {
            println!("Standby caught up through command {sequence}");
            last_reported_sequence = sequence;
        }
        sleep(Duration::from_millis(250)).await;
    }
}

impl StandbyMatcher {
    pub fn from_snapshot(snapshot: ExchangeSnapshot) -> Self {
        Self {
            exchange: snapshot.exchange,
            last_completed_sequence: snapshot.last_completed_sequence,
            deposit_references: snapshot.deposit_references,
        }
    }

    pub fn exchange(&self) -> &Exchange {
        &self.exchange
    }

    pub fn last_completed_sequence(&self) -> i64 {
        self.last_completed_sequence
    }

    /// Follow one finished command. Returns false when the next command is still pending or absent.
    pub async fn follow_next(&mut self, db: &PgPool) -> Result<bool, StandbyError> {
        let Some(entry) = command_journal::next_completed(db, self.last_completed_sequence)
            .await
            .map_err(StandbyError::Database)?
        else {
            return Ok(false);
        };

        if entry.applied {
            let (record_sequence, command) =
                decode_command(&entry.command_json).map_err(|error| StandbyError::Decode {
                    sequence: entry.sequence,
                    error,
                })?;
            if i64::try_from(record_sequence.get()) != Ok(entry.sequence) {
                return Err(StandbyError::SequenceMismatch {
                    journal: entry.sequence,
                    record: record_sequence.get(),
                });
            }

            self.apply(command).map_err(|error| StandbyError::Replay {
                sequence: entry.sequence,
                error,
            })?;
        }

        self.last_completed_sequence = entry.sequence;
        Ok(true)
    }

    fn apply(&mut self, command: EngineCommand) -> Result<(), TradingServiceError> {
        match command {
            EngineCommand::Deposit(deposit) => {
                let reference = deposit.reference_id.trim();
                if !self.deposit_references.contains(reference) {
                    self.exchange
                        .deposit(deposit.user_id, &deposit.asset, deposit.amount)
                        .map_err(TradingServiceError::Exchange)?;
                    self.deposit_references.insert(reference.to_owned());
                }
            }
            EngineCommand::CreateAsset(create) => self
                .exchange
                .register_asset(create.asset)
                .map_err(TradingServiceError::Exchange)?,
            EngineCommand::CreateMarket(create) => self
                .exchange
                .create_market(create.pair, create.price_tick, create.quantity_step)
                .map_err(TradingServiceError::Exchange)?,
            // Users live in PostgreSQL. The exchange only holds their orders and balances.
            EngineCommand::CreateUser(_) => {}
            order => {
                order.prepare(&mut self.exchange)?.publish();
            }
        }
        Ok(())
    }
}
