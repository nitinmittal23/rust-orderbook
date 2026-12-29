use crate::accounting::ledger::{
    BalanceChanges, BalanceDelta, BalanceMovement, BalanceMovementReason, BalanceSnapshot, Ledger,
    LedgerDraft, LedgerError,
};
use crate::domain::{
    asset::{Asset, AssetSymbol},
    order::{Order, OrderStateChange, OrderStatus, Side},
    pair::TradingPair,
    primitives::{
        AssetAmount, OrderId, Price, Quantity, SequenceNumber, TradeSequenceNumber, UserId,
    },
    stop_order::StopLimitOrder,
    trade::Trade,
};
use crate::matching::{
    book::{CancelError, DepthError, OrderBookDepth, PlacementResult},
    market::{
        CancelledOrder, Market, MarketCreationError, MarketOrderError, MarketRestoreError,
        MarketSnapshot, QuoteAmountError,
    },
};

use std::{collections::HashMap, sync::Arc};

#[derive(Debug, PartialEq, Eq)]
pub struct BalanceOperationResult {
    balance_movements: Vec<BalanceMovement>,
    balance_snapshots: Vec<BalanceSnapshot>,
}

impl BalanceOperationResult {
    pub fn balance_movements(&self) -> &[BalanceMovement] {
        &self.balance_movements
    }

    pub fn balance_snapshots(&self) -> &[BalanceSnapshot] {
        &self.balance_snapshots
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketOrderRequest {
    Buy {
        quantity: Quantity,
        max_quote_amount: AssetAmount,
    },
    Sell {
        quantity: Quantity,
    },
}

impl MarketOrderRequest {
    fn side(self) -> Side {
        match self {
            Self::Buy { .. } => Side::Buy,
            Self::Sell { .. } => Side::Sell,
        }
    }

    fn quantity(self) -> Quantity {
        match self {
            Self::Buy { quantity, .. } | Self::Sell { quantity } => quantity,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExchangeRestoreError {
    Exchange(ExchangeError),
    Market(MarketRestoreError),
    ZeroNextOrderId,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OrderPlacementResult {
    order_id: OrderId,
    trades: Vec<Trade>,
    order_changes: Vec<OrderStateChange>,
    unfilled_quantity: Quantity,
    balance_movements: Vec<BalanceMovement>,
    balance_snapshots: Vec<BalanceSnapshot>,
    market_snapshot: MarketSnapshot,
}

impl OrderPlacementResult {
    fn from_matching(
        order_id: OrderId,
        outcome: PlacementResult,
        balance_movements: Vec<BalanceMovement>,
        balance_snapshots: Vec<BalanceSnapshot>,
        market_snapshot: MarketSnapshot,
    ) -> Self {
        let (trades, order_changes, unfilled_quantity) = outcome.into_parts();
        Self {
            order_id,
            trades,
            order_changes,
            unfilled_quantity,
            balance_movements,
            balance_snapshots,
            market_snapshot,
        }
    }
    pub fn order_id(&self) -> OrderId {
        self.order_id
    }

    pub fn trades(&self) -> &[Trade] {
        &self.trades
    }

    pub fn unfilled_quantity(&self) -> Quantity {
        self.unfilled_quantity
    }

    pub fn order_changes(&self) -> &[OrderStateChange] {
        &self.order_changes
    }

    pub fn balance_movements(&self) -> &[BalanceMovement] {
        &self.balance_movements
    }

    pub fn balance_snapshots(&self) -> &[BalanceSnapshot] {
        &self.balance_snapshots
    }

    pub fn market_snapshot(&self) -> &MarketSnapshot {
        &self.market_snapshot
    }
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OrderCancellationResult {
    cancelled_order: CancelledOrder,
    order_change: OrderStateChange,
    balance_movements: Vec<BalanceMovement>,
    balance_snapshots: Vec<BalanceSnapshot>,
}

impl OrderCancellationResult {
    pub fn cancelled_order(&self) -> &CancelledOrder {
        &self.cancelled_order
    }

    pub fn order_change(&self) -> &OrderStateChange {
        &self.order_change
    }

    pub fn balance_movements(&self) -> &[BalanceMovement] {
        &self.balance_movements
    }

    pub fn balance_snapshots(&self) -> &[BalanceSnapshot] {
        &self.balance_snapshots
    }
}

#[derive(Clone)]
pub struct Exchange {
    assets: HashMap<AssetSymbol, Asset>,
    markets: HashMap<TradingPair, Arc<Market>>,
    ledger: Ledger,
    next_order_id: u64,
}

/// Exchange updates waiting for the settlement transaction to commit.
#[derive(Clone)]
pub(crate) struct ExchangeChanges {
    asset: Option<Asset>,
    market: Option<Arc<Market>>,
    balances: BalanceChanges,
    next_order_id: u64,
}

impl ExchangeChanges {
    pub(crate) fn market_pair(&self) -> Option<&TradingPair> {
        self.market.as_ref().map(|market| market.pair())
    }

    pub(crate) fn publish(self, exchange: &mut Exchange) {
        self.balances.publish(&mut exchange.ledger);
        if let Some(asset) = self.asset {
            exchange.assets.insert(asset.symbol().clone(), asset);
        }
        if let Some(market) = self.market {
            exchange.markets.insert(market.pair().clone(), market);
        }
        exchange.next_order_id = self.next_order_id;
    }
}

/// A command's result and the exchange changes that can be published after settlement.
pub(crate) struct PreparedTrade<'a, T> {
    changes: ExchangeChanges,
    result: T,
    exchange: &'a mut Exchange,
}

impl<'a, T> PreparedTrade<'a, T> {
    pub(crate) fn result(&self) -> &T {
        &self.result
    }

    pub(crate) fn map_result<U>(self, map: impl FnOnce(T) -> U) -> PreparedTrade<'a, U> {
        PreparedTrade {
            changes: self.changes,
            result: map(self.result),
            exchange: self.exchange,
        }
    }

    pub(crate) fn split_result(self) -> (PreparedTrade<'a, ()>, T) {
        let Self {
            changes,
            result,
            exchange,
        } = self;
        (
            PreparedTrade {
                changes,
                result: (),
                exchange,
            },
            result,
        )
    }

    pub(crate) fn publish(self) -> T {
        self.changes.publish(self.exchange);
        self.result
    }
}

impl PreparedTrade<'_, ()> {
    pub(crate) fn detach(self) -> ExchangeChanges {
        self.changes
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExchangeError {
    AssetAlreadyRegistered,
    UnknownBaseAsset,
    UnknownQuoteAsset,
    MarketAlreadyExists,
    MarketCreation(MarketCreationError),
    UnknownAsset,
    Ledger(LedgerError),
    UnknownMarket,
    OrderIdExhausted,
    MarketOrder(MarketOrderError),
    QuoteAmount(QuoteAmountError),
    SettlementInvariantViolation,
    Cancel(CancelError),
    OrderNotOwnedByUser,
    ZeroMarketBuyBudget,
    MarketBuyBudgetExceeded,
    Depth(DepthError),
}

impl Exchange {
    pub fn new() -> Self {
        Self {
            assets: HashMap::new(),
            markets: HashMap::new(),
            ledger: Ledger::new(),
            next_order_id: 1,
        }
    }

    pub fn market_depth(
        &self,
        pair: &TradingPair,
        limit: usize,
    ) -> Result<OrderBookDepth, ExchangeError> {
        let market = self.markets.get(pair).ok_or(ExchangeError::UnknownMarket)?;

        market
            .order_book()
            .depth(limit)
            .map_err(ExchangeError::Depth)
    }

    pub fn register_asset(&mut self, asset: Asset) -> Result<(), ExchangeError> {
        self.prepare_register_asset(asset)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_register_asset(
        &mut self,
        asset: Asset,
    ) -> Result<PreparedTrade<'_, ()>, ExchangeError> {
        if self.assets.contains_key(asset.symbol()) {
            return Err(ExchangeError::AssetAlreadyRegistered);
        }
        let mut prepared = self.unchanged(());
        prepared.changes.asset = Some(asset);
        Ok(prepared)
    }

    pub fn create_market(
        &mut self,
        pair: TradingPair,
        price_tick: Price,
        quantity_step: Quantity,
    ) -> Result<(), ExchangeError> {
        self.prepare_create_market(pair, price_tick, quantity_step)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_create_market(
        &mut self,
        pair: TradingPair,
        price_tick: Price,
        quantity_step: Quantity,
    ) -> Result<PreparedTrade<'_, ()>, ExchangeError> {
        if self.markets.contains_key(&pair) {
            return Err(ExchangeError::MarketAlreadyExists);
        }

        let base_asset = self
            .assets
            .get(pair.base())
            .ok_or(ExchangeError::UnknownBaseAsset)?;

        if !self.assets.contains_key(pair.quote()) {
            return Err(ExchangeError::UnknownQuoteAsset);
        }

        let market = Market::new(pair, base_asset, price_tick, quantity_step)
            .map_err(ExchangeError::MarketCreation)?;
        let mut prepared = self.unchanged(());
        prepared.changes.market = Some(Arc::new(market));
        Ok(prepared)
    }

    pub fn asset(&self, symbol: &AssetSymbol) -> Option<&Asset> {
        self.assets.get(symbol)
    }

    pub fn market(&self, pair: &TradingPair) -> Option<&Market> {
        self.markets.get(pair).map(Arc::as_ref)
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn order_lock_movement(
        user_id: UserId,
        asset: AssetSymbol,
        amount: AssetAmount,
        order_id: OrderId,
    ) -> BalanceMovement {
        BalanceMovement::new(
            user_id,
            asset,
            BalanceDelta::Decrease(amount),
            BalanceDelta::Increase(amount),
            BalanceMovementReason::OrderLock { order_id },
        )
    }

    fn order_unlock_movement(
        user_id: UserId,
        asset: AssetSymbol,
        amount: AssetAmount,
        order_id: OrderId,
    ) -> BalanceMovement {
        BalanceMovement::new(
            user_id,
            asset,
            BalanceDelta::Increase(amount),
            BalanceDelta::Decrease(amount),
            BalanceMovementReason::OrderUnlock { order_id },
        )
    }

    pub fn deposit(
        &mut self,
        user_id: UserId,
        asset: &AssetSymbol,
        amount: AssetAmount,
    ) -> Result<BalanceOperationResult, ExchangeError> {
        self.prepare_deposit(user_id, asset, amount)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_deposit(
        &mut self,
        user_id: UserId,
        asset: &AssetSymbol,
        amount: AssetAmount,
    ) -> Result<PreparedTrade<'_, BalanceOperationResult>, ExchangeError> {
        if self.asset(asset).is_none() {
            return Err(ExchangeError::UnknownAsset);
        }

        if amount.value() == 0 {
            return Err(ExchangeError::Ledger(LedgerError::EmptyMovement));
        }
        let balance_movements = vec![BalanceMovement::new(
            user_id,
            asset.clone(),
            BalanceDelta::Increase(amount),
            BalanceDelta::Unchanged,
            BalanceMovementReason::Deposit,
        )];

        let mut draft = self.ledger.draft();
        draft
            .apply_movements(&balance_movements)
            .map_err(ExchangeError::Ledger)?;

        let balance_snapshots = draft.snapshots_for_movements(&balance_movements);
        Ok(PreparedTrade {
            changes: ExchangeChanges {
                asset: None,
                market: None,
                balances: draft.into_changes(),
                next_order_id: self.next_order_id,
            },
            result: BalanceOperationResult {
                balance_movements,
                balance_snapshots,
            },
            exchange: self,
        })
    }

    pub(crate) fn unchanged<T>(&mut self, result: T) -> PreparedTrade<'_, T> {
        PreparedTrade {
            changes: ExchangeChanges {
                asset: None,
                market: None,
                balances: self.ledger.draft().into_changes(),
                next_order_id: self.next_order_id,
            },
            result,
            exchange: self,
        }
    }

    fn required_lock(
        &self,
        pair: &TradingPair,
        side: Side,
        price: Price,
        quantity: Quantity,
    ) -> Result<(AssetSymbol, AssetAmount), ExchangeError> {
        let market = self.market(pair).ok_or(ExchangeError::UnknownMarket)?;

        market
            .validate_limit_order(price, quantity)
            .map_err(ExchangeError::MarketOrder)?;

        match side {
            Side::Buy => {
                let amount = market
                    .calculate_quote_amount(price, quantity)
                    .map_err(ExchangeError::QuoteAmount)?;
                Ok(((pair.quote().clone()), amount))
            }
            Side::Sell => {
                let amount = AssetAmount::new(quantity.value());
                Ok((pair.base().clone(), amount))
            }
        }
    }

    fn required_market_lock(
        &self,
        pair: &TradingPair,
        request: MarketOrderRequest,
    ) -> Result<(AssetSymbol, AssetAmount), ExchangeError> {
        let market = self.market(pair).ok_or(ExchangeError::UnknownMarket)?;

        market
            .validate_market_order(request.quantity())
            .map_err(ExchangeError::MarketOrder)?;

        match request {
            MarketOrderRequest::Buy {
                max_quote_amount, ..
            } => {
                if max_quote_amount.value() == 0 {
                    return Err(ExchangeError::ZeroMarketBuyBudget);
                }
                Ok(((pair.quote().clone()), max_quote_amount))
            }
            MarketOrderRequest::Sell { quantity, .. } => {
                Ok((pair.base().clone(), AssetAmount::new(quantity.value())))
            }
        }
    }

    fn settle_generated_trade(
        staged_ledger: &mut LedgerDraft<'_>,
        market: &Market,
        pair: &TradingPair,
        trade: &Trade,
    ) -> Result<Vec<BalanceMovement>, ExchangeError> {
        let (buyer_id, buyer_order_id, seller_id, seller_order_id) = match trade.taker_side() {
            Side::Buy => (
                trade.taker_user_id(),
                trade.taker_order_id(),
                trade.maker_user_id(),
                trade.maker_order_id(),
            ),
            Side::Sell => (
                trade.maker_user_id(),
                trade.maker_order_id(),
                trade.taker_user_id(),
                trade.taker_order_id(),
            ),
        };
        let trade_sequence = trade
            .sequence()
            .ok_or(ExchangeError::SettlementInvariantViolation)?;

        let base_amount = AssetAmount::new(trade.quantity().value());

        let quote_amount = market
            .calculate_quote_amount(trade.price(), trade.quantity())
            .map_err(ExchangeError::QuoteAmount)?;

        let buyer_quote_refund = match (trade.taker_side(), trade.taker_limit_price()) {
            (Side::Buy, Some(limit_price)) => {
                let reserved_quote = market
                    .calculate_quote_amount(limit_price, trade.quantity())
                    .map_err(ExchangeError::QuoteAmount)?;
                reserved_quote
                    .checked_sub(quote_amount)
                    .ok_or(ExchangeError::SettlementInvariantViolation)?
            }
            _ => AssetAmount::new(0),
        };

        let buyer_locked_quote = quote_amount
            .checked_add(buyer_quote_refund)
            .ok_or(ExchangeError::SettlementInvariantViolation)?;

        let buyer_reason = BalanceMovementReason::TradeSettlement {
            order_id: buyer_order_id,
            trade_sequence,
        };

        let seller_reason = BalanceMovementReason::TradeSettlement {
            order_id: seller_order_id,
            trade_sequence,
        };

        let movements = vec![
            BalanceMovement::new(
                buyer_id,
                pair.quote().clone(),
                if buyer_quote_refund.value() == 0 {
                    BalanceDelta::Unchanged
                } else {
                    BalanceDelta::Increase(buyer_quote_refund)
                },
                BalanceDelta::Decrease(buyer_locked_quote),
                buyer_reason,
            ),
            BalanceMovement::new(
                buyer_id,
                pair.base().clone(),
                BalanceDelta::Increase(base_amount),
                BalanceDelta::Unchanged,
                buyer_reason,
            ),
            BalanceMovement::new(
                seller_id,
                pair.quote().clone(),
                BalanceDelta::Increase(quote_amount),
                BalanceDelta::Unchanged,
                seller_reason,
            ),
            BalanceMovement::new(
                seller_id,
                pair.base().clone(),
                BalanceDelta::Unchanged,
                BalanceDelta::Decrease(base_amount),
                seller_reason,
            ),
        ];

        staged_ledger
            .apply_movements(&movements)
            .map_err(ExchangeError::Ledger)?;

        Ok(movements)
    }

    pub fn place_limit_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        side: Side,
        price: Price,
        quantity: Quantity,
    ) -> Result<OrderPlacementResult, ExchangeError> {
        self.prepare_limit_order(user_id, pair, side, price, quantity)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_limit_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        side: Side,
        price: Price,
        quantity: Quantity,
    ) -> Result<PreparedTrade<'_, OrderPlacementResult>, ExchangeError> {
        let (lock_asset, lock_amount) = self.required_lock(pair, side, price, quantity)?;
        let following_order_id = self
            .next_order_id
            .checked_add(1)
            .ok_or(ExchangeError::OrderIdExhausted)?;
        let order_id = OrderId::new(self.next_order_id);

        let mut staged_ledger = self.ledger.draft();
        let mut staged_market = self
            .market(pair)
            .ok_or(ExchangeError::UnknownMarket)?
            .clone();
        let mut balance_movements = vec![Self::order_lock_movement(
            user_id,
            lock_asset,
            lock_amount,
            order_id,
        )];
        staged_ledger
            .apply_movements(&balance_movements)
            .map_err(ExchangeError::Ledger)?;

        let outcome = staged_market
            .place_limit_order(order_id, user_id, side, price, quantity)
            .map_err(ExchangeError::MarketOrder)?;

        for trade in outcome.trades() {
            let trade_movements =
                Self::settle_generated_trade(&mut staged_ledger, &staged_market, pair, trade)?;
            balance_movements.extend(trade_movements);
        }

        let balance_snapshots = staged_ledger.snapshots_for_movements(&balance_movements);
        let market_snapshot = staged_market.snapshot();

        Ok(PreparedTrade {
            changes: ExchangeChanges {
                asset: None,
                market: Some(Arc::new(staged_market)),
                balances: staged_ledger.into_changes(),
                next_order_id: following_order_id,
            },
            result: OrderPlacementResult::from_matching(
                order_id,
                outcome,
                balance_movements,
                balance_snapshots,
                market_snapshot,
            ),
            exchange: self,
        })
    }

    pub fn place_market_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        request: MarketOrderRequest,
    ) -> Result<OrderPlacementResult, ExchangeError> {
        self.prepare_market_order(user_id, pair, request)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_market_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        request: MarketOrderRequest,
    ) -> Result<PreparedTrade<'_, OrderPlacementResult>, ExchangeError> {
        let (lock_asset, lock_amount) = self.required_market_lock(pair, request)?;
        let following_order_id = self
            .next_order_id
            .checked_add(1)
            .ok_or(ExchangeError::OrderIdExhausted)?;
        let order_id = OrderId::new(self.next_order_id);

        let mut staged_ledger = self.ledger.draft();
        let mut staged_market = self
            .market(pair)
            .ok_or(ExchangeError::UnknownMarket)?
            .clone();
        let mut balance_movements = vec![Self::order_lock_movement(
            user_id,
            lock_asset,
            lock_amount,
            order_id,
        )];
        staged_ledger
            .apply_movements(&balance_movements)
            .map_err(ExchangeError::Ledger)?;

        let outcome = staged_market
            .place_market_order(order_id, user_id, request.side(), request.quantity())
            .map_err(ExchangeError::MarketOrder)?;

        let mut total_quote_amount = AssetAmount::new(0);

        for trade in outcome.trades() {
            if trade.taker_order_id() != order_id {
                continue;
            }
            let trade_quote_amount = staged_market
                .calculate_quote_amount(trade.price(), trade.quantity())
                .map_err(ExchangeError::QuoteAmount)?;
            total_quote_amount = total_quote_amount
                .checked_add(trade_quote_amount)
                .ok_or(ExchangeError::QuoteAmount(QuoteAmountError::Overflow))?;
        }

        if let MarketOrderRequest::Buy {
            max_quote_amount, ..
        } = request
        {
            if total_quote_amount.value() > max_quote_amount.value() {
                return Err(ExchangeError::MarketBuyBudgetExceeded);
            }
        }

        for trade in outcome.trades() {
            let trade_movements =
                Self::settle_generated_trade(&mut staged_ledger, &staged_market, pair, trade)?;
            balance_movements.extend(trade_movements);
        }

        match request {
            MarketOrderRequest::Buy {
                max_quote_amount, ..
            } => {
                let unused_quote = max_quote_amount
                    .checked_sub(total_quote_amount)
                    .ok_or(ExchangeError::SettlementInvariantViolation)?;
                if unused_quote.value() > 0 {
                    let unlock_movements = vec![Self::order_unlock_movement(
                        user_id,
                        pair.quote().clone(),
                        unused_quote,
                        order_id,
                    )];

                    staged_ledger
                        .apply_movements(&unlock_movements)
                        .map_err(ExchangeError::Ledger)?;
                    balance_movements.extend(unlock_movements);
                }
            }
            MarketOrderRequest::Sell { .. } => {
                let unfilled_base = AssetAmount::new(outcome.unfilled_quantity().value());

                if unfilled_base.value() > 0 {
                    let unlock_movements = vec![Self::order_unlock_movement(
                        user_id,
                        pair.base().clone(),
                        unfilled_base,
                        order_id,
                    )];

                    staged_ledger
                        .apply_movements(&unlock_movements)
                        .map_err(ExchangeError::Ledger)?;
                    balance_movements.extend(unlock_movements);
                }
            }
        }

        let balance_snapshots = staged_ledger.snapshots_for_movements(&balance_movements);
        let market_snapshot = staged_market.snapshot();

        Ok(PreparedTrade {
            changes: ExchangeChanges {
                asset: None,
                market: Some(Arc::new(staged_market)),
                balances: staged_ledger.into_changes(),
                next_order_id: following_order_id,
            },
            result: OrderPlacementResult::from_matching(
                order_id,
                outcome,
                balance_movements,
                balance_snapshots,
                market_snapshot,
            ),
            exchange: self,
        })
    }

    pub fn place_stop_limit_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        side: Side,
        stop_price: Price,
        limit_price: Price,
        quantity: Quantity,
    ) -> Result<OrderPlacementResult, ExchangeError> {
        self.prepare_stop_limit_order(user_id, pair, side, stop_price, limit_price, quantity)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_stop_limit_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        side: Side,
        stop_price: Price,
        limit_price: Price,
        quantity: Quantity,
    ) -> Result<PreparedTrade<'_, OrderPlacementResult>, ExchangeError> {
        let following_order_id = self
            .next_order_id
            .checked_add(1)
            .ok_or(ExchangeError::OrderIdExhausted)?;
        let order_id = OrderId::new(self.next_order_id);

        let mut staged_ledger = self.ledger.draft();
        let mut staged_market = self
            .market(pair)
            .ok_or(ExchangeError::UnknownMarket)?
            .clone();

        let (lock_asset, lock_amount) = self.required_lock(pair, side, limit_price, quantity)?;

        staged_market
            .place_stop_limit_order(order_id, user_id, side, stop_price, limit_price, quantity)
            .map_err(ExchangeError::MarketOrder)?;

        let balance_movements = vec![Self::order_lock_movement(
            user_id,
            lock_asset,
            lock_amount,
            order_id,
        )];
        staged_ledger
            .apply_movements(&balance_movements)
            .map_err(ExchangeError::Ledger)?;

        let balance_snapshots = staged_ledger.snapshots_for_movements(&balance_movements);
        let market_snapshot = staged_market.snapshot();

        Ok(PreparedTrade {
            changes: ExchangeChanges {
                asset: None,
                market: Some(Arc::new(staged_market)),
                balances: staged_ledger.into_changes(),
                next_order_id: following_order_id,
            },
            result: OrderPlacementResult {
                order_id,
                trades: Vec::new(),
                order_changes: vec![OrderStateChange::new(
                    order_id,
                    OrderStatus::PendingTrigger,
                    quantity,
                    None,
                )],
                unfilled_quantity: quantity,
                balance_movements,
                balance_snapshots,
                market_snapshot,
            },
            exchange: self,
        })
    }

    pub fn cancel_order(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        order_id: OrderId,
    ) -> Result<OrderCancellationResult, ExchangeError> {
        self.prepare_cancellation(user_id, pair, order_id)
            .map(PreparedTrade::publish)
    }

    pub(crate) fn prepare_cancellation(
        &mut self,
        user_id: UserId,
        pair: &TradingPair,
        order_id: OrderId,
    ) -> Result<PreparedTrade<'_, OrderCancellationResult>, ExchangeError> {
        let mut staged_ledger = self.ledger.draft();
        let mut staged_market = self
            .market(pair)
            .ok_or(ExchangeError::UnknownMarket)?
            .clone();
        let cancelled_order = staged_market
            .cancel(order_id)
            .map_err(ExchangeError::Cancel)?;

        if cancelled_order.user_id() != user_id {
            return Err(ExchangeError::OrderNotOwnedByUser);
        }

        let (unlock_asset, unlock_amount) = match cancelled_order.side() {
            Side::Buy => {
                let price = cancelled_order
                    .limit_price()
                    .ok_or(ExchangeError::SettlementInvariantViolation)?;
                let amount = staged_market
                    .calculate_quote_amount(price, cancelled_order.remaining_quantity())
                    .map_err(ExchangeError::QuoteAmount)?;
                (pair.quote().clone(), amount)
            }
            Side::Sell => {
                let amount = AssetAmount::new(cancelled_order.remaining_quantity().value());
                (pair.base().clone(), amount)
            }
        };

        let balance_movements = vec![Self::order_unlock_movement(
            user_id,
            unlock_asset,
            unlock_amount,
            order_id,
        )];

        staged_ledger
            .apply_movements(&balance_movements)
            .map_err(ExchangeError::Ledger)?;
        let order_change = OrderStateChange::new(
            cancelled_order.id(),
            OrderStatus::Cancelled,
            cancelled_order.remaining_quantity(),
            cancelled_order.sequence(),
        );

        let balance_snapshots = staged_ledger.snapshots_for_movements(&balance_movements);

        Ok(PreparedTrade {
            changes: ExchangeChanges {
                asset: None,
                market: Some(Arc::new(staged_market)),
                balances: staged_ledger.into_changes(),
                next_order_id: self.next_order_id,
            },
            result: OrderCancellationResult {
                cancelled_order,
                order_change,
                balance_movements,
                balance_snapshots,
            },
            exchange: self,
        })
    }

    pub(crate) fn restore_market(
        &mut self,
        pair: TradingPair,
        price_tick: Price,
        quantity_step: Quantity,
        last_trade_price: Option<Price>,
        next_order_sequence: SequenceNumber,
        next_trade_sequence: TradeSequenceNumber,
    ) -> Result<(), ExchangeRestoreError> {
        if self.markets.contains_key(&pair) {
            return Err(ExchangeRestoreError::Exchange(
                ExchangeError::MarketAlreadyExists,
            ));
        }

        let base_asset = self
            .assets
            .get(pair.base())
            .ok_or(ExchangeRestoreError::Exchange(
                ExchangeError::UnknownBaseAsset,
            ))?;
        if !self.assets.contains_key(pair.quote()) {
            return Err(ExchangeRestoreError::Exchange(
                ExchangeError::UnknownQuoteAsset,
            ));
        }

        let market = Market::restore(
            pair.clone(),
            base_asset,
            price_tick,
            quantity_step,
            last_trade_price,
            next_order_sequence,
            next_trade_sequence,
        )
        .map_err(ExchangeRestoreError::Market)?;

        self.markets.insert(pair, Arc::new(market));

        Ok(())
    }

    pub(crate) fn restore_balance(
        &mut self,
        user_id: UserId,
        asset: &AssetSymbol,
        available: AssetAmount,
        locked: AssetAmount,
    ) -> Result<(), ExchangeRestoreError> {
        if !self.assets.contains_key(asset) {
            return Err(ExchangeRestoreError::Exchange(ExchangeError::UnknownAsset));
        }

        self.ledger
            .restore_balance(user_id, asset.clone(), available, locked)
            .map_err(|error| ExchangeRestoreError::Exchange(ExchangeError::Ledger(error)))
    }

    pub(crate) fn restore_active_order(
        &mut self,
        pair: &TradingPair,
        order: Order,
    ) -> Result<(), ExchangeRestoreError> {
        let market = self
            .markets
            .get_mut(pair)
            .ok_or(ExchangeRestoreError::Exchange(ExchangeError::UnknownMarket))?;

        Arc::make_mut(market)
            .restore_active_order(order)
            .map_err(ExchangeRestoreError::Market)
    }

    pub(crate) fn restore_pending_stop(
        &mut self,
        pair: &TradingPair,
        order: StopLimitOrder,
    ) -> Result<(), ExchangeRestoreError> {
        let market = self
            .markets
            .get_mut(pair)
            .ok_or(ExchangeRestoreError::Exchange(ExchangeError::UnknownMarket))?;

        Arc::make_mut(market)
            .restore_pending_stop(order)
            .map_err(ExchangeRestoreError::Market)
    }

    pub(crate) fn restore_next_order_id(
        &mut self,
        next_order_id: u64,
    ) -> Result<(), ExchangeRestoreError> {
        if next_order_id == 0 {
            return Err(ExchangeRestoreError::ZeroNextOrderId);
        }

        self.next_order_id = next_order_id;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
