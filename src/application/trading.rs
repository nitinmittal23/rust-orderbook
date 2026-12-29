use chrono::{DateTime, Utc};
use sqlx::{
    Acquire, FromRow, PgConnection, PgPool, Postgres, Transaction, pool::PoolConnection,
    types::BigDecimal,
};
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, broadcast, mpsc, oneshot},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::{
    accounting::ledger::{BalanceMovementReason, BalanceSnapshot},
    api::order_receipt::ReceiptContext,
    application::{
        admin::{AdminService, AdminServiceError, CreateAsset, CreateMarket, DepositFunds},
        balance_mapping::{delta_to_big_decimal, movement_type},
        command_record::{CommandRecordError, decode_command, encode_command},
        order_projection::{OrderProjectionError, finish_outstanding_orders},
        settlement_record::{TradingContext, encode_settlement},
        trading_catalog::TradingCatalog,
        user::{self, CreateUser, UserServiceError},
    },
    domain::{
        order::{OrderStatus, Side},
        pair::TradingPair,
        primitives::{OrderId, Price, Quantity, UserId},
    },
    exchange::{
        Exchange, ExchangeChanges, ExchangeError, MarketOrderRequest, OrderCancellationResult,
        OrderPlacementResult, PreparedTrade,
    },
    persistence::postgres::{
        assets::AssetRecord,
        balance_movements::{self, BalanceMovementInsert},
        balances::{self, BalanceWrite},
        command_journal,
        deposits::DepositRecord,
        markets::{self, MarketRecord, MarketStateUpdate},
        orders::{self, OrderInsert, OrderStateUpdate},
        trades::{self, TradeInsert},
        users::UserRecord,
    },
};

#[derive(Clone)]
pub struct PlaceLimitOrder {
    pub client_order_id: String,
    pub user_id: UserId,
    pub pair: TradingPair,
    pub side: Side,
    pub quantity: Quantity,
    pub price: Price,
}

#[derive(Clone)]
pub struct PlaceMarketOrder {
    pub client_order_id: String,
    pub user_id: UserId,
    pub pair: TradingPair,
    pub request: MarketOrderRequest,
}

#[derive(Clone)]
pub struct PlaceStopLimitOrder {
    pub client_order_id: String,
    pub user_id: UserId,
    pub pair: TradingPair,
    pub side: Side,
    pub quantity: Quantity,
    pub stop_price: Price,
    pub limit_price: Price,
}

#[derive(Clone)]
pub struct CancelOrder {
    pub user_id: UserId,
    pub pair: TradingPair,
    pub order_id: OrderId,
}

#[derive(Clone)]
pub enum EngineCommand {
    Limit(PlaceLimitOrder),
    Market(PlaceMarketOrder),
    StopLimit(PlaceStopLimitOrder),
    Cancel(CancelOrder),
    Deposit(DepositFunds),
    CreateAsset(CreateAsset),
    CreateMarket(CreateMarket),
    CreateUser(CreateUser),
}

impl EngineCommand {
    fn client_order_key(&self) -> Option<(UserId, &str)> {
        let (user, _, client_order_id) = self.order_details()?;
        Some((user, client_order_id?))
    }

    fn order_details(&self) -> Option<(UserId, &TradingPair, Option<&str>)> {
        match self {
            Self::Limit(order) => Some((order.user_id, &order.pair, Some(&order.client_order_id))),
            Self::Market(order) => Some((order.user_id, &order.pair, Some(&order.client_order_id))),
            Self::StopLimit(order) => {
                Some((order.user_id, &order.pair, Some(&order.client_order_id)))
            }
            Self::Cancel(order) => Some((order.user_id, &order.pair, None)),
            Self::Deposit(_)
            | Self::CreateAsset(_)
            | Self::CreateMarket(_)
            | Self::CreateUser(_) => None,
        }
    }

    pub(crate) fn prepare<'a>(
        &self,
        exchange: &'a mut Exchange,
    ) -> Result<PreparedTrade<'a, EngineResult>, TradingServiceError> {
        match self {
            Self::Limit(order) => exchange
                .prepare_limit_order(
                    order.user_id,
                    &order.pair,
                    order.side,
                    order.price,
                    order.quantity,
                )
                .map(|trade| trade.map_result(EngineResult::Placed)),
            Self::Market(order) => exchange
                .prepare_market_order(order.user_id, &order.pair, order.request)
                .map(|trade| trade.map_result(EngineResult::Placed)),
            Self::StopLimit(order) => exchange
                .prepare_stop_limit_order(
                    order.user_id,
                    &order.pair,
                    order.side,
                    order.stop_price,
                    order.limit_price,
                    order.quantity,
                )
                .map(|trade| trade.map_result(EngineResult::Placed)),
            Self::Cancel(cancel) => exchange
                .prepare_cancellation(cancel.user_id, &cancel.pair, cancel.order_id)
                .map(|trade| trade.map_result(EngineResult::Cancelled)),
            Self::Deposit(_)
            | Self::CreateAsset(_)
            | Self::CreateMarket(_)
            | Self::CreateUser(_) => {
                return Err(TradingServiceError::UnexpectedEngineOutput);
            }
        }
        .map_err(TradingServiceError::Exchange)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum EngineResult {
    Placed(OrderPlacementResult),
    Cancelled(OrderCancellationResult),
    Deposited(DepositRecord),
    AssetCreated(AssetRecord),
    MarketCreated(MarketRecord),
    UserCreated(UserRecord),
}

impl EngineResult {
    pub fn into_placement(self) -> Result<OrderPlacementResult, TradingServiceError> {
        match self {
            Self::Placed(result) => Ok(result),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }

    pub fn into_cancellation(self) -> Result<OrderCancellationResult, TradingServiceError> {
        match self {
            Self::Cancelled(result) => Ok(result),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }

    pub fn into_deposit(self) -> Result<DepositRecord, TradingServiceError> {
        match self {
            Self::Deposited(record) => Ok(record),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }

    pub fn into_asset(self) -> Result<AssetRecord, TradingServiceError> {
        match self {
            Self::AssetCreated(record) => Ok(record),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }

    pub fn into_market(self) -> Result<MarketRecord, TradingServiceError> {
        match self {
            Self::MarketCreated(record) => Ok(record),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }

    pub fn into_user(self) -> Result<UserRecord, TradingServiceError> {
        match self {
            Self::UserCreated(record) => Ok(record),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }
}

const COMMAND_QUEUE_CAPACITY: usize = 256;
const JOURNAL_BATCH_SIZE: usize = 32;
const BOOK_UPDATE_CAPACITY: usize = 64;

struct QueuedCommand {
    enqueued_at: Instant,
    request: Option<(i64, Uuid)>,
    sequence: i64,
    command: EngineCommand,
    reply: oneshot::Sender<Result<EngineResult, TradingServiceError>>,
}

struct JournaledCommand {
    committed_at: Instant,
    catalog_revision: i64,
    entry: QueuedCommand,
}

#[derive(Clone)]
pub struct TradingService {
    commands: mpsc::Sender<QueuedCommand>,
    last_command_sequence: Arc<Mutex<i64>>,
    book_updates: broadcast::Sender<TradingPair>,
}

#[derive(Default)]
struct ClientOrderIds(HashMap<UserId, HashSet<String>>);

impl ClientOrderIds {
    async fn load(connection: &mut PgConnection) -> Result<Self, TradingServiceError> {
        let mut ids = Self::default();
        for (user_id, id) in orders::list_client_order_ids(connection)
            .await
            .map_err(TradingServiceError::Database)?
        {
            let user_id =
                u64::try_from(user_id).map_err(|_| TradingServiceError::IdentifierOutOfRange)?;
            ids.0.entry(UserId::new(user_id)).or_default().insert(id);
        }
        Ok(ids)
    }

    fn contains(&self, user: UserId, id: &str) -> bool {
        self.0.get(&user).is_some_and(|ids| ids.contains(id))
    }

    fn remember(&mut self, key: Option<(UserId, &str)>) {
        if let Some((user, id)) = key {
            self.0.entry(user).or_default().insert(id.to_owned());
        }
    }
}

// The database writes only need the command, its validated IDs, and the matching result.
struct OrderSettlement {
    context: TradingContext,
    command: EngineCommand,
    result: EngineResult,
}

struct RecordedOrder {
    result: EngineResult,
    settlement_json: String,
}

type CommandOutcome = Result<EngineResult, TradingServiceError>;

struct SettlementRequest {
    sequence: i64,
    work: SettlementWork,
    reply: oneshot::Sender<SettlementOutcomes>,
}

struct SettlementOutcomes {
    first: CommandOutcome,
    second: Option<CommandOutcome>,
}

struct FollowingOrder {
    sequence: i64,
    preparation: OrderPreparation,
    receipt: Option<ReceiptContext>,
}

struct PendingOrder {
    changes: ExchangeChanges,
    settlement: OrderSettlement,
}

type OrderPreparation = Result<PendingOrder, TradingServiceError>;
type SettledOrder = Result<(ExchangeChanges, RecordedOrder), TradingServiceError>;

struct BufferedCommand {
    command: JournaledCommand,
    prepared: Option<OrderPreparation>,
}

enum SettlementWork {
    Orders {
        first: OrderPreparation,
        first_receipt: Option<ReceiptContext>,
        second: Option<Box<FollowingOrder>>,
    },
    Administration {
        command: EngineCommand,
    },
}

pub(super) struct TradingWorker {
    exchange: Arc<Mutex<Exchange>>,
    connection: PoolConnection<Postgres>,
}

#[derive(Debug)]
pub enum TradingServiceError {
    Exchange(ExchangeError),
    Admin(AdminServiceError),
    User(UserServiceError),
    Database(sqlx::Error),
    Accounting(Box<OrderProjectionError>),
    UnknownUser,
    UserDisabled,
    UnknownBaseAsset,
    UnknownQuoteAsset,
    UnknownMarket,
    MarketDisabled,
    DuplicateClientOrderId,
    DuplicateRequestId,
    IdentifierOutOfRange,
    UnexpectedEngineOutput,
    CommandSequenceExhausted,
    JournalEncode(serde_json::Error),
    JournalDecode(CommandRecordError),
    JournalSequenceMismatch,
    WorkerUnavailable,
    BaseAssetDisabled,
    QuoteAssetDisabled,
}

impl TradingServiceError {
    fn is_command_rejection(&self) -> bool {
        match self {
            Self::User(UserServiceError::EmailAlreadyExists) => true,
            Self::Admin(
                AdminServiceError::InvalidAssetName
                | AdminServiceError::UnknownBaseAsset
                | AdminServiceError::UnknownQuoteAsset
                | AdminServiceError::BaseAssetDisabled
                | AdminServiceError::QuoteAssetDisabled
                | AdminServiceError::Exchange(
                    ExchangeError::AssetAlreadyRegistered
                    | ExchangeError::MarketAlreadyExists
                    | ExchangeError::MarketCreation(_)
                    | ExchangeError::UnknownBaseAsset
                    | ExchangeError::UnknownQuoteAsset,
                )
                | AdminServiceError::UnknownUser
                | AdminServiceError::UserDisabled
                | AdminServiceError::UnknownAsset
                | AdminServiceError::AssetDisabled
                | AdminServiceError::IdentifierOutOfRange
                | AdminServiceError::InvalidDepositReference
                | AdminServiceError::DepositReferenceConflict
                | AdminServiceError::Exchange(ExchangeError::Ledger(_)),
            ) => true,
            Self::Exchange(
                ExchangeError::SettlementInvariantViolation | ExchangeError::OrderIdExhausted,
            ) => false,
            Self::Exchange(_)
            | Self::UnknownUser
            | Self::UserDisabled
            | Self::UnknownBaseAsset
            | Self::UnknownQuoteAsset
            | Self::UnknownMarket
            | Self::MarketDisabled
            | Self::DuplicateClientOrderId
            | Self::IdentifierOutOfRange
            | Self::BaseAssetDisabled
            | Self::QuoteAssetDisabled => true,
            _ => false,
        }
    }
}

fn order_status_name(status: OrderStatus) -> &'static str {
    match status {
        OrderStatus::PendingTrigger => "PENDING_TRIGGER",
        OrderStatus::Open => "OPEN",
        OrderStatus::PartiallyFilled => "PARTIALLY_FILLED",
        OrderStatus::Filled => "FILLED",
        OrderStatus::Cancelled => "CANCELLED",
        OrderStatus::Expired => "EXPIRED",
    }
}

fn record_stage_duration(stage: &'static str, elapsed: Duration) {
    metrics::histogram!("orderbook_trading_stage_seconds", "stage" => stage)
        .record(elapsed.as_secs_f64());
}

impl TradingService {
    pub async fn start(
        exchange: Arc<Mutex<Exchange>>,
        db: &PgPool,
        matcher_connection: PoolConnection<Postgres>,
        writer_connection: PoolConnection<Postgres>,
        defer_accounting: bool,
    ) -> Result<(Self, JoinHandle<Result<(), TradingServiceError>>), TradingServiceError> {
        let (commands, receiver) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let (journaled, ready) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let (settlements, pending_settlements) = mpsc::channel(1);
        let (book_updates, _) = broadcast::channel(BOOK_UPDATE_CAPACITY);
        let settlement_updates = book_updates.clone();
        let mut worker = TradingWorker {
            exchange,
            connection: matcher_connection,
        };
        let last_sequence = worker.recover().await?;
        let client_order_ids = ClientOrderIds::load(&mut worker.connection).await?;
        let catalog = TradingCatalog::load(db)
            .await
            .map_err(TradingServiceError::Database)?;
        let db = db.clone();
        let TradingWorker {
            exchange,
            connection,
        } = worker;
        let task = tokio::spawn(async move {
            tokio::try_join!(
                write_journal(writer_connection, receiver, journaled),
                TradingWorker::run_matcher(
                    exchange.clone(),
                    db.clone(),
                    catalog,
                    client_order_ids,
                    ready,
                    settlements
                ),
                TradingWorker::run_settlement(
                    exchange,
                    connection,
                    pending_settlements,
                    settlement_updates,
                    db,
                    defer_accounting,
                ),
            )?;
            Ok(())
        });

        Ok((
            Self {
                commands,
                last_command_sequence: Arc::new(Mutex::new(last_sequence)),
                book_updates,
            },
            task,
        ))
    }

    pub(crate) fn subscribe_book_updates(&self) -> broadcast::Receiver<TradingPair> {
        self.book_updates.subscribe()
    }

    pub async fn execute(
        &self,
        command: EngineCommand,
    ) -> Result<EngineResult, TradingServiceError> {
        self.execute_with_request_id(command, None).await
    }

    pub(crate) async fn execute_with_request_id(
        &self,
        command: EngineCommand,
        request_id: Option<Uuid>,
    ) -> Result<EngineResult, TradingServiceError> {
        let request = if let Some(request_id) = request_id {
            let (user, _, _) = command
                .order_details()
                .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
            let user_id = i64::try_from(user.value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;
            Some((user_id, request_id))
        } else {
            None
        };
        let started = Instant::now();
        let (reply, response) = oneshot::channel();

        {
            // Keep assigning a number and sending in order across HTTP requests.
            let mut last_sequence = self.last_command_sequence.lock().await;
            let slot = self
                .commands
                .reserve()
                .await
                .map_err(|_| TradingServiceError::WorkerUnavailable)?;
            let sequence = last_sequence
                .checked_add(1)
                .ok_or(TradingServiceError::CommandSequenceExhausted)?;

            *last_sequence = sequence;
            slot.send(QueuedCommand {
                enqueued_at: Instant::now(),
                request,
                sequence,
                command,
                reply,
            });
        }

        let result = response.await;
        record_stage_duration("command", started.elapsed());
        result.map_err(|_| TradingServiceError::WorkerUnavailable)?
    }
}

async fn write_journal(
    mut connection: PoolConnection<Postgres>,
    mut commands: mpsc::Receiver<QueuedCommand>,
    journaled: mpsc::Sender<JournaledCommand>,
) -> Result<(), TradingServiceError> {
    let mut batch = Vec::with_capacity(JOURNAL_BATCH_SIZE);
    let mut sequences = Vec::with_capacity(JOURNAL_BATCH_SIZE);
    let mut records = Vec::with_capacity(JOURNAL_BATCH_SIZE);
    let mut user_ids = Vec::with_capacity(JOURNAL_BATCH_SIZE);
    let mut request_ids = Vec::with_capacity(JOURNAL_BATCH_SIZE);

    while commands.recv_many(&mut batch, JOURNAL_BATCH_SIZE).await != 0 {
        let started = Instant::now();
        for entry in &batch {
            record_stage_duration("journal_queue", started.duration_since(entry.enqueued_at));
            let number = u64::try_from(entry.sequence)
                .ok()
                .and_then(NonZeroU64::new)
                .ok_or(TradingServiceError::JournalSequenceMismatch)?;
            sequences.push(entry.sequence);
            user_ids.push(entry.request.map(|(user, _)| user));
            request_ids.push(entry.request.map(|(_, id)| id));
            records.push(
                encode_command(number, &entry.command)
                    .map_err(TradingServiceError::JournalEncode)?,
            );
        }
        let written = command_journal::append_batch(
            &mut connection,
            &sequences,
            &records,
            &user_ids,
            &request_ids,
        )
        .await;
        let committed_at = Instant::now();
        record_stage_duration("journal_batch", committed_at.duration_since(started));
        let mut written = written.map_err(TradingServiceError::Database)?;
        written.sort_unstable();
        sequences.clear();
        records.clear();
        user_ids.clear();
        request_ids.clear();

        // The insert commits before the matcher can see any command in this batch.
        for entry in batch.drain(..) {
            let Ok(index) =
                written.binary_search_by_key(&entry.sequence, |(sequence, _)| *sequence)
            else {
                let _ = entry
                    .reply
                    .send(Err(TradingServiceError::DuplicateRequestId));
                continue;
            };
            journaled
                .send(JournaledCommand {
                    committed_at,
                    catalog_revision: written[index].1,
                    entry,
                })
                .await
                .map_err(|_| TradingServiceError::WorkerUnavailable)?;
        }
    }

    Ok(())
}

impl TradingWorker {
    async fn recover(&mut self) -> Result<i64, TradingServiceError> {
        let pending = command_journal::pending(&mut self.connection)
            .await
            .map_err(TradingServiceError::Database)?;

        for (sequence, json, tracked) in pending {
            let (number, command) =
                decode_command(&json).map_err(TradingServiceError::JournalDecode)?;
            if i64::try_from(number.get()) != Ok(sequence) {
                return Err(TradingServiceError::JournalSequenceMismatch);
            }
            let mut exchange = self.exchange.lock().await;
            let receipt = tracked
                .then(|| ReceiptContext::capture(&command, &exchange))
                .flatten();
            let _outcome = Self::process(
                &mut self.connection,
                &mut exchange,
                sequence,
                command,
                receipt,
            )
            .await?;
        }

        command_journal::last_sequence(&mut self.connection)
            .await
            .map_err(TradingServiceError::Database)
    }

    async fn run_matcher(
        exchange: Arc<Mutex<Exchange>>,
        db: PgPool,
        mut catalog: TradingCatalog,
        mut client_order_ids: ClientOrderIds,
        mut commands: mpsc::Receiver<JournaledCommand>,
        settlements: mpsc::Sender<SettlementRequest>,
    ) -> Result<(), TradingServiceError> {
        // The API reads the committed exchange. Only the matcher uses this working copy.
        let mut working = exchange.lock().await.clone();
        let mut buffered = None::<BufferedCommand>;

        loop {
            let (current, prepared) = match buffered.take() {
                Some(BufferedCommand { command, prepared }) => (command, prepared),
                None => {
                    let Some(command) = commands.recv().await else {
                        break;
                    };
                    record_stage_duration("matcher_queue", command.committed_at.elapsed());
                    (command, None)
                }
            };
            if current.catalog_revision > catalog.revision {
                catalog = TradingCatalog::load(&db)
                    .await
                    .map_err(TradingServiceError::Database)?;
            }
            let QueuedCommand {
                sequence,
                command,
                request,
                reply,
                ..
            } = current.entry;

            let result = if command.order_details().is_some() {
                let first_receipt =
                    request.and_then(|_| ReceiptContext::capture(&command, &working));
                let pending = match prepared {
                    Some(pending) => pending,
                    None => {
                        Self::stage_order(&catalog, &mut working, command, &client_order_ids, false)
                    }
                };
                let advanced = pending.is_ok();
                let pending_key = pending
                    .as_ref()
                    .ok()
                    .and_then(|order| order.settlement.command.client_order_key())
                    .map(|(user, id)| (user, id.to_owned()));

                let ready = commands.try_recv().ok();
                let pending_key = pending_key.as_ref().map(|(user, id)| (*user, id.as_str()));
                let mut following = None;
                let mut following_advanced = false;
                if let Some(next) = ready {
                    record_stage_duration("matcher_queue", next.committed_at.elapsed());
                    if next.catalog_revision <= catalog.revision
                        && next.entry.command.order_details().is_some()
                    {
                        let pending_duplicate = pending_key.is_some()
                            && next.entry.command.client_order_key() == pending_key;
                        let preparation = Self::stage_order(
                            &catalog,
                            &mut working,
                            next.entry.command.clone(),
                            &client_order_ids,
                            pending_duplicate,
                        );
                        following_advanced = preparation.is_ok();
                        following = Some(Box::new(FollowingOrder {
                            sequence: next.entry.sequence,
                            preparation,
                            receipt: next.entry.request.and_then(|_| {
                                ReceiptContext::capture(&next.entry.command, &working)
                            }),
                        }));
                    }
                    buffered = Some(BufferedCommand {
                        command: next,
                        prepared: None,
                    });
                }

                let batched = following.is_some();
                let confirmation = Self::submit_settlement(
                    &settlements,
                    sequence,
                    SettlementWork::Orders {
                        first: pending,
                        first_receipt,
                        second: following,
                    },
                )
                .await?;
                let confirmed = if batched || buffered.is_some() {
                    confirmation
                        .await
                        .map_err(|_| TradingServiceError::WorkerUnavailable)?
                } else {
                    let (outcomes, next) = Self::wait_with_lookahead(
                        confirmation,
                        &mut commands,
                        &catalog,
                        &mut working,
                        &client_order_ids,
                        pending_key,
                    )
                    .await?;
                    buffered = next;
                    outcomes
                };

                if (advanced && confirmed.first.is_err())
                    || (following_advanced && confirmed.second.as_ref().is_some_and(Result::is_err))
                {
                    working = exchange.lock().await.clone();
                    if let Some(next) = &mut buffered {
                        next.prepared = None;
                    }
                }
                if confirmed.first.is_ok() {
                    client_order_ids.remember(pending_key);
                }
                if let Some(second) = confirmed.second {
                    let next = buffered
                        .take()
                        .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
                    if second.is_ok() {
                        client_order_ids.remember(next.command.entry.command.client_order_key());
                    }
                    let _ = reply.send(confirmed.first);
                    let _ = next.command.entry.reply.send(second);
                    continue;
                }
                confirmed.first
            } else {
                let confirmation = Self::submit_settlement(
                    &settlements,
                    sequence,
                    SettlementWork::Administration { command },
                )
                .await?;
                let result = confirmation
                    .await
                    .map_err(|_| TradingServiceError::WorkerUnavailable)?
                    .first;
                if result.is_ok() {
                    working = exchange.lock().await.clone();
                }
                if matches!(
                    &result,
                    Ok(EngineResult::AssetCreated(_)
                        | EngineResult::MarketCreated(_)
                        | EngineResult::UserCreated(_))
                ) {
                    catalog = TradingCatalog::load(&db)
                        .await
                        .map_err(TradingServiceError::Database)?;
                }
                result
            };

            // A caller can disconnect while its command is being processed.
            let _ = reply.send(result);
        }
        Ok(())
    }

    fn stage_order(
        catalog: &TradingCatalog,
        working: &mut Exchange,
        command: EngineCommand,
        client_order_ids: &ClientOrderIds,
        pending_duplicate: bool,
    ) -> OrderPreparation {
        let (user, pair, client_order_id) = command
            .order_details()
            .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
        let started = Instant::now();
        let context = catalog.order_context(user, pair).and_then(|context| {
            if pending_duplicate
                || client_order_id.is_some_and(|id| client_order_ids.contains(user, id))
            {
                return Err(TradingServiceError::DuplicateClientOrderId);
            }
            Ok(context)
        });
        record_stage_duration("validation", started.elapsed());
        let (changes, settlement) = Self::prepare_order(working, command, context?)?;
        let changes = changes.detach();
        changes.clone().publish(working);
        Ok(PendingOrder {
            changes,
            settlement,
        })
    }

    async fn wait_with_lookahead(
        mut confirmation: oneshot::Receiver<SettlementOutcomes>,
        commands: &mut mpsc::Receiver<JournaledCommand>,
        catalog: &TradingCatalog,
        working: &mut Exchange,
        client_order_ids: &ClientOrderIds,
        pending_key: Option<(UserId, &str)>,
    ) -> Result<(SettlementOutcomes, Option<BufferedCommand>), TradingServiceError> {
        let next = tokio::select! {
            biased;
            result = &mut confirmation =>
                return Ok((result.map_err(|_| TradingServiceError::WorkerUnavailable)?, None)),
            next = commands.recv() => next,
        };

        let Some(command) = next else {
            return Ok((
                confirmation
                    .await
                    .map_err(|_| TradingServiceError::WorkerUnavailable)?,
                None,
            ));
        };
        record_stage_duration("matcher_queue", command.committed_at.elapsed());

        let prepared = if command.catalog_revision <= catalog.revision
            && command.entry.command.order_details().is_some()
        {
            let pending_duplicate =
                pending_key.is_some() && command.entry.command.client_order_key() == pending_key;
            let prepared = Self::stage_order(
                catalog,
                working,
                command.entry.command.clone(),
                client_order_ids,
                pending_duplicate,
            );
            metrics::counter!("orderbook_trading_lookahead_total").increment(1);
            Some(prepared)
        } else {
            // Refresh the catalog or apply administration in order after settlement.
            None
        };

        Ok((
            confirmation
                .await
                .map_err(|_| TradingServiceError::WorkerUnavailable)?,
            Some(BufferedCommand { command, prepared }),
        ))
    }

    async fn submit_settlement(
        queue: &mpsc::Sender<SettlementRequest>,
        sequence: i64,
        work: SettlementWork,
    ) -> Result<oneshot::Receiver<SettlementOutcomes>, TradingServiceError> {
        let (reply, confirmation) = oneshot::channel();
        queue
            .send(SettlementRequest {
                sequence,
                work,
                reply,
            })
            .await
            .map_err(|_| TradingServiceError::WorkerUnavailable)?;
        Ok(confirmation)
    }

    async fn run_settlement(
        exchange: Arc<Mutex<Exchange>>,
        mut connection: PoolConnection<Postgres>,
        mut requests: mpsc::Receiver<SettlementRequest>,
        book_updates: broadcast::Sender<TradingPair>,
        db: PgPool,
        defer_accounting: bool,
    ) -> Result<(), TradingServiceError> {
        while let Some(SettlementRequest {
            sequence,
            work,
            reply,
        }) = requests.recv().await
        {
            let outcomes = match work {
                SettlementWork::Orders {
                    first,
                    first_receipt,
                    second,
                } => {
                    let (first, second) = Self::settle_orders(
                        &mut connection,
                        sequence,
                        first,
                        first_receipt,
                        second,
                        defer_accounting,
                    )
                    .await?;
                    let mut live = exchange.lock().await;
                    let mut publish = |(changes, order): (ExchangeChanges, RecordedOrder)| {
                        let pair = changes.market_pair().cloned();
                        changes.publish(&mut live);
                        if let Some(pair) = pair {
                            let _ = book_updates.send(pair);
                        }
                        order.result
                    };
                    SettlementOutcomes {
                        first: first.map(&mut publish),
                        second: second.map(|outcome| outcome.map(publish)),
                    }
                }
                SettlementWork::Administration { command } => {
                    if defer_accounting {
                        // Admin writes use the accounting tables, so they run after older orders.
                        finish_outstanding_orders(&db)
                            .await
                            .map_err(|error| TradingServiceError::Accounting(Box::new(error)))?;
                    }
                    let mut exchange = exchange.lock().await;
                    SettlementOutcomes {
                        first: Self::process(
                            &mut connection,
                            &mut exchange,
                            sequence,
                            command,
                            None,
                        )
                        .await?,
                        second: None,
                    }
                }
            };
            let _ = reply.send(outcomes);
        }
        Ok(())
    }

    async fn settle_orders(
        connection: &mut PgConnection,
        sequence: i64,
        first: OrderPreparation,
        first_receipt: Option<ReceiptContext>,
        second: Option<Box<FollowingOrder>>,
        defer_accounting: bool,
    ) -> Result<(SettledOrder, Option<SettledOrder>), TradingServiceError> {
        let mut transaction = connection
            .begin()
            .await
            .map_err(TradingServiceError::Database)?;
        let first_advanced = first.is_ok();
        let first = Self::save_order(&mut transaction, sequence, first, defer_accounting).await?;
        let second = match second {
            // An order prepared against a change that failed to save must be recalculated.
            Some(next) if !first_advanced || first.is_ok() => {
                let outcome = Self::save_order(
                    &mut transaction,
                    next.sequence,
                    next.preparation,
                    defer_accounting,
                )
                .await?;
                Some((next.sequence, outcome, next.receipt))
            }
            _ => None,
        };
        let started = Instant::now();
        Self::checkpoint_order(
            &mut transaction,
            sequence,
            &first,
            first_receipt,
            defer_accounting,
        )
        .await?;
        let second = if let Some((sequence, outcome, receipt)) = second {
            Self::checkpoint_order(
                &mut transaction,
                sequence,
                &outcome,
                receipt,
                defer_accounting,
            )
            .await?;
            Some(outcome)
        } else {
            None
        };
        transaction
            .commit()
            .await
            .map_err(TradingServiceError::Database)?;
        record_stage_duration("commit_and_checkpoint", started.elapsed());
        metrics::histogram!("orderbook_settlement_batch_size").record(if second.is_some() {
            2.0
        } else {
            1.0
        });
        Ok((first, second))
    }

    async fn save_order(
        transaction: &mut Transaction<'_, Postgres>,
        sequence: i64,
        order: OrderPreparation,
        defer_accounting: bool,
    ) -> Result<SettledOrder, TradingServiceError> {
        metrics::gauge!("orderbook_trading_command_sequence").set(sequence as f64);
        match order {
            Ok(PendingOrder {
                changes,
                settlement,
            }) => {
                if defer_accounting {
                    return match Self::persist_order_settlement(None, settlement).await {
                        Ok(result) => Ok(Ok((changes, result))),
                        Err(error) if error.is_command_rejection() => Ok(Err(error)),
                        Err(error) => Err(error),
                    };
                }
                let mut attempt = transaction
                    .begin()
                    .await
                    .map_err(TradingServiceError::Database)?;
                let persisted =
                    Self::persist_order_settlement(Some(attempt.as_mut()), settlement).await;
                Ok(Self::finish_attempt(attempt, persisted)
                    .await?
                    .map(|result| (changes, result)))
            }
            Err(error) if error.is_command_rejection() => Ok(Err(error)),
            Err(error) => Err(error),
        }
    }

    async fn checkpoint_order(
        connection: &mut PgConnection,
        sequence: i64,
        outcome: &SettledOrder,
        receipt: Option<ReceiptContext>,
        defer_accounting: bool,
    ) -> Result<(), TradingServiceError> {
        let receipt =
            receipt.map(|receipt| receipt.render(outcome.as_ref().map(|(_, order)| &order.result)));
        let settlement = outcome
            .as_ref()
            .ok()
            .map(|(_, order)| order.settlement_json.as_str());
        command_journal::finish(
            connection,
            sequence,
            outcome.is_ok(),
            receipt,
            settlement,
            !defer_accounting || outcome.is_err(),
        )
        .await
        .map_err(TradingServiceError::Database)
    }

    async fn process(
        connection: &mut PgConnection,
        exchange: &mut Exchange,
        sequence: i64,
        command: EngineCommand,
        receipt: Option<ReceiptContext>,
    ) -> Result<Result<EngineResult, TradingServiceError>, TradingServiceError> {
        metrics::gauge!("orderbook_trading_command_sequence").set(sequence as f64);

        let mut transaction = connection
            .begin()
            .await
            .map_err(TradingServiceError::Database)?;
        let mut attempt = transaction
            .begin()
            .await
            .map_err(TradingServiceError::Database)?;
        let outcome = Self::dispatch(attempt.as_mut(), exchange, command).await;
        let outcome = Self::finish_attempt(attempt, outcome).await?;
        let receipt = receipt
            .map(|receipt| receipt.render(outcome.as_ref().map(|(prepared, _)| prepared.result())));
        let settlement = outcome
            .as_ref()
            .ok()
            .and_then(|(_, record)| record.as_deref());
        Self::commit_outcome(transaction, sequence, outcome.is_ok(), receipt, settlement).await?;
        Ok(outcome.map(|(prepared, _)| prepared.publish()))
    }

    async fn finish_attempt<T>(
        attempt: Transaction<'_, Postgres>,
        outcome: Result<T, TradingServiceError>,
    ) -> Result<Result<T, TradingServiceError>, TradingServiceError> {
        // A rejected command rolls back its writes while the outer transaction records the rejection.
        match outcome {
            Ok(result) => {
                attempt
                    .commit()
                    .await
                    .map_err(TradingServiceError::Database)?;
                Ok(Ok(result))
            }
            Err(error) if error.is_command_rejection() => {
                attempt
                    .rollback()
                    .await
                    .map_err(TradingServiceError::Database)?;
                Ok(Err(error))
            }
            Err(error) => Err(error),
        }
    }

    async fn commit_outcome(
        mut transaction: Transaction<'_, Postgres>,
        sequence: i64,
        applied: bool,
        receipt: Option<(i32, String)>,
        settlement_json: Option<&str>,
    ) -> Result<(), TradingServiceError> {
        let started = Instant::now();
        command_journal::finish(
            transaction.as_mut(),
            sequence,
            applied,
            receipt,
            settlement_json,
            true,
        )
        .await
        .map_err(TradingServiceError::Database)?;
        transaction
            .commit()
            .await
            .map_err(TradingServiceError::Database)?;
        record_stage_duration("commit_and_checkpoint", started.elapsed());
        Ok(())
    }

    async fn dispatch<'a>(
        connection: &mut PgConnection,
        exchange: &'a mut Exchange,
        command: EngineCommand,
    ) -> Result<(PreparedTrade<'a, EngineResult>, Option<String>), TradingServiceError> {
        let command = match command {
            EngineCommand::Deposit(deposit) => {
                return AdminService::prepare_deposit(connection, exchange, deposit)
                    .await
                    .map(|prepared| (prepared.map_result(EngineResult::Deposited), None))
                    .map_err(TradingServiceError::Admin);
            }
            EngineCommand::CreateAsset(asset) => {
                return AdminService::prepare_asset(connection, exchange, asset)
                    .await
                    .map(|prepared| (prepared.map_result(EngineResult::AssetCreated), None))
                    .map_err(TradingServiceError::Admin);
            }
            EngineCommand::CreateMarket(market) => {
                return AdminService::prepare_market(connection, exchange, market)
                    .await
                    .map(|prepared| (prepared.map_result(EngineResult::MarketCreated), None))
                    .map_err(TradingServiceError::Admin);
            }
            EngineCommand::CreateUser(command) => {
                let record = user::persist_user(connection, &command)
                    .await
                    .map_err(TradingServiceError::User)?;
                return Ok((exchange.unchanged(EngineResult::UserCreated(record)), None));
            }
            order => order,
        };
        let (user_id, pair, client_order_id) = command
            .order_details()
            .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
        let started = Instant::now();
        let context = async {
            let context = Self::load_trading_context(connection, user_id, pair).await?;
            if let Some(id) = client_order_id
                && orders::client_order_id_exists(connection, context.user_id, id)
                    .await
                    .map_err(TradingServiceError::Database)?
            {
                return Err(TradingServiceError::DuplicateClientOrderId);
            }
            Ok(context)
        }
        .await;
        record_stage_duration("validation", started.elapsed());
        let (changes, settlement) = Self::prepare_order(exchange, command, context?)?;
        let record = Self::persist_order_settlement(Some(connection), settlement).await?;
        Ok((
            changes.map_result(|()| record.result),
            Some(record.settlement_json),
        ))
    }

    fn prepare_order(
        exchange: &mut Exchange,
        command: EngineCommand,
        context: TradingContext,
    ) -> Result<(PreparedTrade<'_, ()>, OrderSettlement), TradingServiceError> {
        let started = Instant::now();
        let trade = command.prepare(exchange);
        record_stage_duration("matching", started.elapsed());
        let (changes, result) = trade?.split_result();

        Ok((
            changes,
            OrderSettlement {
                context,
                command,
                result,
            },
        ))
    }

    async fn persist_order_settlement(
        connection: Option<&mut PgConnection>,
        settlement: OrderSettlement,
    ) -> Result<RecordedOrder, TradingServiceError> {
        let OrderSettlement {
            context,
            command,
            result,
        } = settlement;
        let operation_id = Uuid::new_v4();
        let recorded_at = Utc::now();
        if let Some(connection) = connection {
            Self::write_order_effects(
                connection,
                context,
                command,
                &result,
                operation_id,
                recorded_at,
            )
            .await?;
        } else {
            Self::validate_deferred_order(&result)?;
        }
        let settlement_json = encode_settlement(context, operation_id, recorded_at, &result)?;
        Ok(RecordedOrder {
            result,
            settlement_json,
        })
    }

    fn validate_deferred_order(result: &EngineResult) -> Result<(), TradingServiceError> {
        let check = |value: u64| {
            i64::try_from(value)
                .map(|_| ())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)
        };
        let change = |change: &crate::domain::order::OrderStateChange| {
            check(change.order_id().value())?;
            if let Some(sequence) = change.sequence() {
                check(sequence.value())?;
            }
            Ok(())
        };
        match result {
            EngineResult::Placed(order) => {
                check(order.order_id().value())?;
                check(order.market_snapshot().next_order_sequence().value())?;
                check(order.market_snapshot().next_trade_sequence().value())?;
                for order_change in order.order_changes() {
                    change(order_change)?;
                }
                for trade in order.trades() {
                    let sequence = trade
                        .sequence()
                        .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
                    check(sequence.value())?;
                }
                Ok(())
            }
            EngineResult::Cancelled(order) => change(order.order_change()),
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        }
    }

    pub(super) async fn write_order_effects(
        connection: &mut PgConnection,
        context: TradingContext,
        command: EngineCommand,
        result: &EngineResult,
        operation_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        let started = Instant::now();
        let order_user = command.order_details().map(|(user, _, _)| user);
        if order_user.and_then(|user| i64::try_from(user.value()).ok()) != Some(context.user_id) {
            return Err(TradingServiceError::UnexpectedEngineOutput);
        }
        let persisted = match (command, result) {
            (EngineCommand::Limit(order), EngineResult::Placed(placement)) => {
                Self::persist_limit_order(
                    connection,
                    context,
                    order,
                    placement,
                    operation_id,
                    recorded_at,
                )
                .await
            }
            (EngineCommand::Market(order), EngineResult::Placed(placement)) => {
                Self::persist_market_order(
                    connection,
                    context,
                    order,
                    placement,
                    operation_id,
                    recorded_at,
                )
                .await
            }
            (EngineCommand::StopLimit(order), EngineResult::Placed(placement)) => {
                Self::persist_stop_limit_order(
                    connection,
                    context,
                    order,
                    placement,
                    operation_id,
                    recorded_at,
                )
                .await
            }
            (EngineCommand::Cancel(cancel), EngineResult::Cancelled(cancellation)) => {
                Self::persist_cancellation(
                    connection,
                    context,
                    cancel,
                    cancellation,
                    operation_id,
                    recorded_at,
                )
                .await
            }
            _ => Err(TradingServiceError::UnexpectedEngineOutput),
        };
        record_stage_duration("settlement_writes", started.elapsed());
        persisted
    }

    async fn load_trading_context(
        connection: &mut PgConnection,
        user_id: UserId,
        pair: &TradingPair,
    ) -> Result<TradingContext, TradingServiceError> {
        let database_user_id = i64::try_from(user_id.value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        #[derive(FromRow)]
        struct TradingContextRow {
            user_enabled: Option<bool>,
            base_asset_id: Option<i64>,
            base_enabled: Option<bool>,
            quote_asset_id: Option<i64>,
            quote_enabled: Option<bool>,
            market_id: Option<i64>,
            market_enabled: Option<bool>,
        }

        // Keep a row even if a lookup fails so each check can return its existing error.
        let row = sqlx::query_as::<_, TradingContextRow>(
            r#"
            SELECT
                trader.enabled AS user_enabled,
                base.id AS base_asset_id,
                base.enabled AS base_enabled,
                quote.id AS quote_asset_id,
                quote.enabled AS quote_enabled,
                market.id AS market_id,
                market.enabled AS market_enabled
            FROM (VALUES ($1::BIGINT, $2::TEXT, $3::TEXT))
                AS requested(user_id, base_symbol, quote_symbol)
            LEFT JOIN users AS trader ON trader.id = requested.user_id
            LEFT JOIN assets AS base ON base.symbol = requested.base_symbol
            LEFT JOIN assets AS quote ON quote.symbol = requested.quote_symbol
            LEFT JOIN markets AS market
                ON market.base_asset_id = base.id AND market.quote_asset_id = quote.id
            "#,
        )
        .bind(database_user_id)
        .bind(pair.base().as_str())
        .bind(pair.quote().as_str())
        .fetch_one(connection)
        .await
        .map_err(TradingServiceError::Database)?;

        if !row.user_enabled.ok_or(TradingServiceError::UnknownUser)? {
            return Err(TradingServiceError::UserDisabled);
        }

        let base_asset_id = row
            .base_asset_id
            .ok_or(TradingServiceError::UnknownBaseAsset)?;
        if row.base_enabled != Some(true) {
            return Err(TradingServiceError::BaseAssetDisabled);
        }

        let quote_asset_id = row
            .quote_asset_id
            .ok_or(TradingServiceError::UnknownQuoteAsset)?;
        if row.quote_enabled != Some(true) {
            return Err(TradingServiceError::QuoteAssetDisabled);
        }

        let market_id = row.market_id.ok_or(TradingServiceError::UnknownMarket)?;
        if row.market_enabled != Some(true) {
            return Err(TradingServiceError::MarketDisabled);
        }

        Ok(TradingContext {
            user_id: database_user_id,
            base_asset_id,
            quote_asset_id,
            market_id,
        })
    }

    async fn insert_new_order(
        connection: &mut PgConnection,
        order: &OrderInsert,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        orders::insert(connection, order, recorded_at)
            .await
            .map_err(|error| match &error {
                sqlx::Error::Database(db_error)
                    if db_error.is_unique_violation()
                        && db_error.constraint() == Some("orders_user_client_id_unique") =>
                {
                    TradingServiceError::DuplicateClientOrderId
                }
                _ => TradingServiceError::Database(error),
            })?;
        Ok(())
    }

    async fn persist_balances(
        connection: &mut PgConnection,
        pair: &TradingPair,
        base_asset_id: i64,
        quote_asset_id: i64,
        snapshots: &[BalanceSnapshot],
    ) -> Result<(), TradingServiceError> {
        let mut writes = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            let user_id = i64::try_from(snapshot.user_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;
            let asset_id = if snapshot.asset() == pair.base() {
                base_asset_id
            } else if snapshot.asset() == pair.quote() {
                quote_asset_id
            } else {
                return Err(TradingServiceError::UnexpectedEngineOutput);
            };

            writes.push(BalanceWrite {
                user_id,
                asset_id,
                available: snapshot.available(),
                locked: snapshot.locked(),
            });
        }

        balances::upsert_batch(connection, &writes)
            .await
            .map_err(TradingServiceError::Database)
    }

    async fn persist_placement_result(
        connection: &mut PgConnection,
        result: &OrderPlacementResult,
        pair: &TradingPair,
        context: TradingContext,
        operation_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        let TradingContext {
            base_asset_id,
            quote_asset_id,
            market_id,
            ..
        } = context;
        for change in result
            .order_changes()
            .iter()
            .filter(|change| change.order_id() != result.order_id())
        {
            let order_id = i64::try_from(change.order_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let sequence_number = change
                .sequence()
                .map(|sequence| i64::try_from(sequence.value()))
                .transpose()
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let order_update = OrderStateUpdate {
                id: order_id,
                status: order_status_name(change.status()).to_string(),
                remaining_quantity_atomic: BigDecimal::from(change.remaining_quantity().value()),
                sequence_number,
            };

            orders::update(&mut *connection, &order_update, recorded_at)
                .await
                .map_err(TradingServiceError::Database)?;
        }

        let mut trade_ids_by_sequence: HashMap<u64, i64> = HashMap::new();

        for trade in result.trades() {
            let sequence = trade
                .sequence()
                .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
            let database_trade_sequence = i64::try_from(sequence.value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;
            let maker_order_id = i64::try_from(trade.maker_order_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let taker_order_id = i64::try_from(trade.taker_order_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let maker_user_id = i64::try_from(trade.maker_user_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let taker_user_id = i64::try_from(trade.taker_user_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let taker_side = match trade.taker_side() {
                Side::Buy => "BUY",
                Side::Sell => "SELL",
            };

            let trade_insert = TradeInsert {
                market_id: market_id,
                trade_sequence: database_trade_sequence,
                maker_order_id,
                taker_order_id,
                maker_user_id,
                taker_user_id,
                taker_side: taker_side.to_string(),
                price_atomic: BigDecimal::from(trade.price().value()),
                quantity_atomic: BigDecimal::from(trade.quantity().value()),
            };
            let trade_record = trades::insert(&mut *connection, &trade_insert, recorded_at)
                .await
                .map_err(TradingServiceError::Database)?;

            trade_ids_by_sequence.insert(sequence.value(), trade_record.id);
        }

        let mut movements = Vec::with_capacity(result.balance_movements().len());

        for movement in result.balance_movements() {
            let movement_user_id = i64::try_from(movement.user_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let asset_id = if movement.asset() == pair.base() {
                base_asset_id
            } else if movement.asset() == pair.quote() {
                quote_asset_id
            } else {
                return Err(TradingServiceError::UnexpectedEngineOutput);
            };

            let (order_id, trade_id) = match movement.reason() {
                BalanceMovementReason::OrderLock { order_id }
                | BalanceMovementReason::OrderUnlock { order_id } => {
                    let database_order_id = i64::try_from(order_id.value())
                        .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

                    (Some(database_order_id), None)
                }

                BalanceMovementReason::TradeSettlement {
                    order_id,
                    trade_sequence,
                } => {
                    let database_order_id = i64::try_from(order_id.value())
                        .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

                    let database_trade_id = trade_ids_by_sequence
                        .get(&trade_sequence.value())
                        .copied()
                        .ok_or(TradingServiceError::UnexpectedEngineOutput)?;

                    (Some(database_order_id), Some(database_trade_id))
                }

                BalanceMovementReason::Deposit | BalanceMovementReason::AdminAdjustment => {
                    return Err(TradingServiceError::UnexpectedEngineOutput);
                }
            };

            movements.push(BalanceMovementInsert {
                operation_id,
                user_id: movement_user_id,
                asset_id,
                available_delta_atomic: delta_to_big_decimal(movement.available_delta()),
                locked_delta_atomic: delta_to_big_decimal(movement.locked_delta()),
                movement_type: movement_type(movement.reason()).to_string(),
                order_id,
                trade_id,
            });
        }

        balance_movements::insert_batch(connection, movements, recorded_at)
            .await
            .map_err(TradingServiceError::Database)?;

        Self::persist_balances(
            connection,
            pair,
            base_asset_id,
            quote_asset_id,
            result.balance_snapshots(),
        )
        .await?;

        let market_snapshot = result.market_snapshot();

        if market_snapshot.pair() != pair {
            return Err(TradingServiceError::UnexpectedEngineOutput);
        }

        let next_order_sequence = i64::try_from(market_snapshot.next_order_sequence().value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let next_trade_sequence = i64::try_from(market_snapshot.next_trade_sequence().value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let market_update = MarketStateUpdate {
            id: market_id,
            last_trade_price_atomic: market_snapshot
                .last_trade_price()
                .map(|price| BigDecimal::from(price.value())),
            next_order_sequence,
            next_trade_sequence,
        };

        markets::update(&mut *connection, &market_update)
            .await
            .map_err(TradingServiceError::Database)?;

        Ok(())
    }

    async fn persist_limit_order(
        connection: &mut PgConnection,
        context: TradingContext,
        command: PlaceLimitOrder,
        result: &OrderPlacementResult,
        operation_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        let PlaceLimitOrder {
            client_order_id,
            pair,
            side,
            quantity,
            price,
            ..
        } = command;

        let incoming_change = result
            .order_changes()
            .iter()
            .find(|change| change.order_id() == result.order_id())
            .ok_or(TradingServiceError::UnexpectedEngineOutput)?;
        let database_order_id = i64::try_from(result.order_id().value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let sequence_number = incoming_change
            .sequence()
            .map(|sequence| i64::try_from(sequence.value()))
            .transpose()
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let side = match side {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        };

        let status = order_status_name(incoming_change.status());

        let closed_at = match incoming_change.status() {
            OrderStatus::Filled | OrderStatus::Cancelled | OrderStatus::Expired => {
                Some(recorded_at)
            }
            _ => None,
        };

        let order_insert = OrderInsert {
            id: database_order_id,
            client_order_id,
            market_id: context.market_id,
            user_id: context.user_id,
            side: side.to_string(),
            status: status.to_string(),
            kind: "LIMIT".to_string(),
            original_quantity_atomic: BigDecimal::from(quantity.value()),
            remaining_quantity_atomic: BigDecimal::from(
                incoming_change.remaining_quantity().value(),
            ),
            limit_price_atomic: Some(BigDecimal::from(price.value())),
            stop_price_atomic: None,
            max_quote_amount_atomic: None,
            sequence_number,
            triggered_at: None,
            closed_at,
        };

        Self::insert_new_order(connection, &order_insert, recorded_at).await?;

        Self::persist_placement_result(
            &mut *connection,
            result,
            &pair,
            context,
            operation_id,
            recorded_at,
        )
        .await?;

        Ok(())
    }

    async fn persist_market_order(
        connection: &mut PgConnection,
        context: TradingContext,
        command: PlaceMarketOrder,
        result: &OrderPlacementResult,
        operation_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        let PlaceMarketOrder {
            client_order_id,
            pair,
            request,
            ..
        } = command;

        let (side, quantity, max_quote_amount_atomic) = match request {
            MarketOrderRequest::Buy {
                quantity,
                max_quote_amount,
            } => (
                Side::Buy,
                quantity,
                Some(BigDecimal::from(max_quote_amount.value())),
            ),

            MarketOrderRequest::Sell { quantity } => (Side::Sell, quantity, None),
        };

        let incoming_change = result
            .order_changes()
            .iter()
            .find(|change| change.order_id() == result.order_id())
            .ok_or(TradingServiceError::UnexpectedEngineOutput)?;

        if !matches!(
            incoming_change.status(),
            OrderStatus::Filled | OrderStatus::Expired
        ) {
            return Err(TradingServiceError::UnexpectedEngineOutput);
        }

        let side_name = match side {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        };

        let database_order_id = i64::try_from(result.order_id().value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let sequence_number = incoming_change
            .sequence()
            .map(|sequence| i64::try_from(sequence.value()))
            .transpose()
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let order_insert = OrderInsert {
            id: database_order_id,
            client_order_id,
            market_id: context.market_id,
            user_id: context.user_id,
            side: side_name.to_string(),
            status: order_status_name(incoming_change.status()).to_string(),
            kind: "MARKET".to_string(),
            original_quantity_atomic: BigDecimal::from(quantity.value()),
            remaining_quantity_atomic: BigDecimal::from(
                incoming_change.remaining_quantity().value(),
            ),
            limit_price_atomic: None,
            stop_price_atomic: None,
            max_quote_amount_atomic,
            sequence_number,
            triggered_at: None,
            closed_at: Some(recorded_at),
        };

        Self::insert_new_order(connection, &order_insert, recorded_at).await?;

        Self::persist_placement_result(
            &mut *connection,
            result,
            &pair,
            context,
            operation_id,
            recorded_at,
        )
        .await?;

        Ok(())
    }

    async fn persist_stop_limit_order(
        connection: &mut PgConnection,
        context: TradingContext,
        command: PlaceStopLimitOrder,
        result: &OrderPlacementResult,
        operation_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        let PlaceStopLimitOrder {
            client_order_id,
            pair,
            side,
            quantity,
            stop_price,
            limit_price,
            ..
        } = command;

        let incoming_change = result
            .order_changes()
            .iter()
            .find(|change| change.order_id() == result.order_id())
            .ok_or(TradingServiceError::UnexpectedEngineOutput)?;

        if incoming_change.status() != OrderStatus::PendingTrigger
            || incoming_change.sequence().is_some()
            || incoming_change.remaining_quantity() != quantity
            || !result.trades().is_empty()
        {
            return Err(TradingServiceError::UnexpectedEngineOutput);
        }

        let side_name = match side {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        };

        let database_order_id = i64::try_from(result.order_id().value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let order_insert = OrderInsert {
            id: database_order_id,
            client_order_id,
            market_id: context.market_id,
            user_id: context.user_id,
            side: side_name.to_string(),
            status: "PENDING_TRIGGER".to_string(),
            kind: "STOP_LIMIT".to_string(),
            original_quantity_atomic: BigDecimal::from(quantity.value()),
            remaining_quantity_atomic: BigDecimal::from(quantity.value()),
            limit_price_atomic: Some(BigDecimal::from(limit_price.value())),
            stop_price_atomic: Some(BigDecimal::from(stop_price.value())),
            max_quote_amount_atomic: None,
            sequence_number: None,
            triggered_at: None,
            closed_at: None,
        };

        Self::insert_new_order(connection, &order_insert, recorded_at).await?;

        Self::persist_placement_result(
            &mut *connection,
            result,
            &pair,
            context,
            operation_id,
            recorded_at,
        )
        .await?;

        Ok(())
    }

    async fn persist_cancellation(
        connection: &mut PgConnection,
        context: TradingContext,
        command: CancelOrder,
        result: &OrderCancellationResult,
        operation_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<(), TradingServiceError> {
        let CancelOrder { pair, order_id, .. } = command;

        let change = result.order_change();

        if change.order_id() != order_id || change.status() != OrderStatus::Cancelled {
            return Err(TradingServiceError::UnexpectedEngineOutput);
        }

        let database_order_id = i64::try_from(change.order_id().value())
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let sequence_number = change
            .sequence()
            .map(|sequence| i64::try_from(sequence.value()))
            .transpose()
            .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

        let order_update = OrderStateUpdate {
            id: database_order_id,
            status: order_status_name(change.status()).to_string(),
            remaining_quantity_atomic: BigDecimal::from(change.remaining_quantity().value()),
            sequence_number,
        };

        orders::update(&mut *connection, &order_update, recorded_at)
            .await
            .map_err(TradingServiceError::Database)?;

        let mut movements = Vec::with_capacity(result.balance_movements().len());

        for movement in result.balance_movements() {
            let movement_user_id = i64::try_from(movement.user_id().value())
                .map_err(|_| TradingServiceError::IdentifierOutOfRange)?;

            let asset_id = if movement.asset() == pair.base() {
                context.base_asset_id
            } else if movement.asset() == pair.quote() {
                context.quote_asset_id
            } else {
                return Err(TradingServiceError::UnexpectedEngineOutput);
            };

            let movement_order_id = match movement.reason() {
                BalanceMovementReason::OrderUnlock { order_id } => i64::try_from(order_id.value())
                    .map_err(|_| TradingServiceError::IdentifierOutOfRange)?,

                _ => return Err(TradingServiceError::UnexpectedEngineOutput),
            };

            if movement_order_id != database_order_id {
                return Err(TradingServiceError::UnexpectedEngineOutput);
            }

            movements.push(BalanceMovementInsert {
                operation_id,
                user_id: movement_user_id,
                asset_id,
                available_delta_atomic: delta_to_big_decimal(movement.available_delta()),
                locked_delta_atomic: delta_to_big_decimal(movement.locked_delta()),
                movement_type: movement_type(movement.reason()).to_string(),
                order_id: Some(movement_order_id),
                trade_id: None,
            });
        }

        balance_movements::insert_batch(connection, movements, recorded_at)
            .await
            .map_err(TradingServiceError::Database)?;

        Self::persist_balances(
            connection,
            &pair,
            context.base_asset_id,
            context.quote_asset_id,
            result.balance_snapshots(),
        )
        .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::command_record::{decode_command, encode_command};
    use crate::domain::{
        asset::{Asset, AssetSymbol},
        primitives::AssetAmount,
    };
    use std::num::NonZeroU64;

    #[tokio::test]
    async fn queue_pairs_each_command_with_its_sequence_and_reply() {
        let (commands, mut receiver) = mpsc::channel(1);
        let service = TradingService {
            commands,
            last_command_sequence: Arc::new(Mutex::new(0)),
            book_updates: broadcast::channel(1).0,
        };
        let other_request = service.clone();
        let pair = TradingPair::new(
            AssetSymbol::new("ETH").unwrap(),
            AssetSymbol::new("USD").unwrap(),
        )
        .unwrap();
        let cancel = |id| {
            EngineCommand::Cancel(CancelOrder {
                user_id: UserId::new(1),
                pair: pair.clone(),
                order_id: OrderId::new(id),
            })
        };

        let (first_result, second_result, ()) = tokio::join!(
            biased;
            service.execute(cancel(42)),
            other_request.execute(cancel(43)),
            async {
                let first = receiver.recv().await.unwrap();
                assert_eq!(first.sequence, 1);
                assert!(matches!(
                    first.command,
                    EngineCommand::Cancel(cancel) if cancel.order_id == OrderId::new(42)
                ));

                let second = receiver.recv().await.unwrap();
                assert_eq!(second.sequence, 2);
                assert!(matches!(
                    second.command,
                    EngineCommand::Cancel(cancel) if cancel.order_id == OrderId::new(43)
                ));

                assert!(second.reply.send(Err(TradingServiceError::UserDisabled)).is_ok());
                assert!(first.reply.send(Err(TradingServiceError::UnknownUser)).is_ok());
            }
        );
        assert!(matches!(
            first_result,
            Err(TradingServiceError::UnknownUser)
        ));
        assert!(matches!(
            second_result,
            Err(TradingServiceError::UserDisabled)
        ));
    }

    #[test]
    fn replaying_numbered_commands_produces_identical_matches_and_balances() {
        let pair = TradingPair::new(
            AssetSymbol::new("ETH").unwrap(),
            AssetSymbol::new("USD").unwrap(),
        )
        .unwrap();
        let seller = UserId::new(1);
        let buyer = UserId::new(2);
        let price = Price::new(100).unwrap();
        let tick = Price::new(1).unwrap();

        let initial_exchange = || {
            let mut exchange = Exchange::new();
            for symbol in [pair.base(), pair.quote()] {
                exchange
                    .register_asset(Asset::new(symbol.clone(), 0).unwrap())
                    .unwrap();
            }
            exchange
                .create_market(pair.clone(), tick, Quantity::new(1))
                .unwrap();
            exchange
                .deposit(seller, pair.base(), AssetAmount::new(10))
                .unwrap();
            exchange
                .deposit(buyer, pair.quote(), AssetAmount::new(1000))
                .unwrap();
            exchange
        };

        let cancel_first_order = || {
            EngineCommand::Cancel(CancelOrder {
                user_id: seller,
                pair: pair.clone(),
                order_id: OrderId::new(1),
            })
        };
        let commands = [
            (
                1,
                EngineCommand::Limit(PlaceLimitOrder {
                    client_order_id: "sell".into(),
                    user_id: seller,
                    pair: pair.clone(),
                    side: Side::Sell,
                    quantity: Quantity::new(3),
                    price,
                }),
            ),
            (
                2,
                EngineCommand::Market(PlaceMarketOrder {
                    client_order_id: "buy".into(),
                    user_id: buyer,
                    pair: pair.clone(),
                    request: MarketOrderRequest::Buy {
                        quantity: Quantity::new(1),
                        max_quote_amount: AssetAmount::new(100),
                    },
                }),
            ),
            (3, cancel_first_order()),
            (4, cancel_first_order()),
            (
                5,
                EngineCommand::StopLimit(PlaceStopLimitOrder {
                    client_order_id: "stop".into(),
                    user_id: seller,
                    pair: pair.clone(),
                    side: Side::Sell,
                    quantity: Quantity::new(1),
                    stop_price: Price::new(90).unwrap(),
                    limit_price: Price::new(89).unwrap(),
                }),
            ),
        ];

        let mut first = initial_exchange();
        let mut second = initial_exchange();
        for (sequence, command) in &commands {
            let sequence = NonZeroU64::new(*sequence).unwrap();
            let json = encode_command(sequence, command).unwrap();
            let (decoded_sequence, decoded_command) = decode_command(&json).unwrap();
            assert_eq!(decoded_sequence, sequence);

            let apply = |exchange: &mut Exchange, command: &EngineCommand| {
                command
                    .prepare(exchange)
                    .map(PreparedTrade::publish)
                    .map_err(|error| match error {
                        TradingServiceError::Exchange(error) => error,
                        _ => panic!("unexpected error preparing order: {error:?}"),
                    })
            };
            let result = apply(&mut first, command);
            assert_eq!(
                result,
                apply(&mut second, &decoded_command),
                "command {sequence}"
            );

            match (sequence.get(), result) {
                (1 | 5, Ok(EngineResult::Placed(order))) => assert!(order.trades().is_empty()),
                (2, Ok(EngineResult::Placed(order))) => {
                    assert_eq!(order.trades().len(), 1);
                    assert_eq!(order.trades()[0].maker_order_id(), OrderId::new(1));
                    assert_eq!(order.trades()[0].quantity(), Quantity::new(1));
                }
                (3, Ok(EngineResult::Cancelled(order))) => {
                    assert_eq!(
                        order.cancelled_order().remaining_quantity(),
                        Quantity::new(2)
                    );
                }
                (
                    4,
                    Err(ExchangeError::Cancel(crate::matching::book::CancelError::OrderNotFound)),
                ) => {}
                _ => panic!("unexpected outcome for command {sequence}"),
            }
        }

        assert_eq!(
            first.market_depth(&pair, 10),
            second.market_depth(&pair, 10)
        );
        for user in [seller, buyer] {
            for symbol in [pair.base(), pair.quote()] {
                let first_balance = first.ledger().balance(user, symbol);
                let second_balance = second.ledger().balance(user, symbol);
                assert_eq!(first_balance.available(), second_balance.available());
                assert_eq!(first_balance.locked(), second_balance.locked());
            }
        }
    }
}
