use sqlx::{PgConnection, types::BigDecimal};

use crate::{
    application::balance_mapping::{delta_to_big_decimal, movement_type},
    domain::{
        asset::{Asset, AssetSymbol},
        pair::TradingPair,
        primitives::{AssetAmount, Price, Quantity, UserId},
    },
    exchange::{Exchange, ExchangeError, PreparedTrade},
    persistence::postgres::{
        assets::{self, AssetRecord},
        balance_movements::{self, BalanceMovementInsert},
        balances,
        deposits::{self, DepositInsert, DepositRecord},
        markets::{self, MarketRecord},
        users,
    },
};

use uuid::Uuid;

#[derive(Clone)]
pub struct DepositFunds {
    pub reference_id: String,
    pub user_id: UserId,
    pub asset: AssetSymbol,
    pub amount: AssetAmount,
}

#[derive(Clone)]
pub struct CreateAsset {
    pub asset: Asset,
    pub name: String,
}

#[derive(Clone)]
pub struct CreateMarket {
    pub pair: TradingPair,
    pub price_tick: Price,
    pub quantity_step: Quantity,
}

pub struct AdminService;

#[derive(Debug)]
pub enum AdminServiceError {
    Exchange(ExchangeError),
    Database(sqlx::Error),
    UnknownBaseAsset,
    UnknownQuoteAsset,
    BaseAssetDisabled,
    QuoteAssetDisabled,
    UnknownUser,
    UserDisabled,
    UnknownAsset,
    AssetDisabled,
    IdentifierOutOfRange,
    UnexpectedEngineOutput,
    InvalidAssetName,
    InvalidDepositReference,
    DepositReferenceConflict,
}

impl AdminService {
    pub(crate) async fn prepare_asset<'a>(
        connection: &mut PgConnection,
        exchange: &'a mut Exchange,
        command: CreateAsset,
    ) -> Result<PreparedTrade<'a, AssetRecord>, AdminServiceError> {
        let CreateAsset { asset, name } = command;
        let name = name.trim();
        if name.is_empty() {
            return Err(AdminServiceError::InvalidAssetName);
        }

        let prepared = exchange
            .prepare_register_asset(asset.clone())
            .map_err(AdminServiceError::Exchange)?;
        let record = assets::insert(connection, &asset, name)
            .await
            .map_err(AdminServiceError::Database)?;

        Ok(prepared.map_result(|()| record))
    }

    pub(crate) async fn prepare_market<'a>(
        connection: &mut PgConnection,
        exchange: &'a mut Exchange,
        command: CreateMarket,
    ) -> Result<PreparedTrade<'a, MarketRecord>, AdminServiceError> {
        let CreateMarket {
            pair,
            price_tick,
            quantity_step,
        } = command;
        let base = assets::find_by_symbol(&mut *connection, pair.base())
            .await
            .map_err(AdminServiceError::Database)?
            .ok_or(AdminServiceError::UnknownBaseAsset)?;

        if !base.enabled {
            return Err(AdminServiceError::BaseAssetDisabled);
        }

        let quote = assets::find_by_symbol(&mut *connection, pair.quote())
            .await
            .map_err(AdminServiceError::Database)?
            .ok_or(AdminServiceError::UnknownQuoteAsset)?;

        if !quote.enabled {
            return Err(AdminServiceError::QuoteAssetDisabled);
        }

        let prepared = exchange
            .prepare_create_market(pair, price_tick, quantity_step)
            .map_err(AdminServiceError::Exchange)?;
        let record = markets::insert(connection, base.id, quote.id, price_tick, quantity_step)
            .await
            .map_err(AdminServiceError::Database)?;

        Ok(prepared.map_result(|()| record))
    }

    pub(crate) async fn prepare_deposit<'a>(
        connection: &mut PgConnection,
        exchange: &'a mut Exchange,
        command: DepositFunds,
    ) -> Result<PreparedTrade<'a, DepositRecord>, AdminServiceError> {
        let DepositFunds {
            reference_id,
            user_id,
            asset,
            amount,
        } = command;
        let reference_id = reference_id.trim();

        if reference_id.is_empty() {
            return Err(AdminServiceError::InvalidDepositReference);
        }

        let database_user_id =
            i64::try_from(user_id.value()).map_err(|_| AdminServiceError::IdentifierOutOfRange)?;
        let user = users::find_by_id(&mut *connection, database_user_id)
            .await
            .map_err(AdminServiceError::Database)?
            .ok_or(AdminServiceError::UnknownUser)?;
        if !user.enabled {
            return Err(AdminServiceError::UserDisabled);
        }

        let asset_record = assets::find_by_symbol(&mut *connection, &asset)
            .await
            .map_err(AdminServiceError::Database)?
            .ok_or(AdminServiceError::UnknownAsset)?;
        if !asset_record.enabled {
            return Err(AdminServiceError::AssetDisabled);
        }

        let operation_id = Uuid::new_v4();
        let amount_atomic = BigDecimal::from(amount.value());

        let deposit_insert = DepositInsert {
            id: operation_id,
            reference_id: reference_id.to_string(),
            user_id: database_user_id,
            asset_id: asset_record.id,
            amount_atomic: amount_atomic.clone(),
            status: "CREDITED".to_string(),
        };

        let deposit_record = match deposits::insert_if_absent(&mut *connection, &deposit_insert)
            .await
            .map_err(AdminServiceError::Database)?
        {
            Some(record) => record,

            None => {
                let existing = deposits::find_by_reference(&mut *connection, reference_id)
                    .await
                    .map_err(AdminServiceError::Database)?
                    .ok_or(AdminServiceError::UnexpectedEngineOutput)?;

                if existing.user_id != database_user_id
                    || existing.asset_id != asset_record.id
                    || existing.amount_atomic != amount_atomic
                {
                    return Err(AdminServiceError::DepositReferenceConflict);
                }

                return Ok(exchange.unchanged(existing));
            }
        };

        let prepared = exchange
            .prepare_deposit(user_id, &asset, amount)
            .map_err(AdminServiceError::Exchange)?;
        let result = prepared.result();

        let movement = result
            .balance_movements()
            .first()
            .ok_or(AdminServiceError::UnexpectedEngineOutput)?;

        let movement_insert = BalanceMovementInsert {
            operation_id: deposit_record.id,
            user_id: database_user_id,
            asset_id: asset_record.id,
            available_delta_atomic: delta_to_big_decimal(movement.available_delta()),
            locked_delta_atomic: delta_to_big_decimal(movement.locked_delta()),
            movement_type: movement_type(movement.reason()).to_string(),
            order_id: None,
            trade_id: None,
        };

        balance_movements::insert(&mut *connection, &movement_insert)
            .await
            .map_err(AdminServiceError::Database)?;

        let snapshot = result
            .balance_snapshots()
            .first()
            .ok_or(AdminServiceError::UnexpectedEngineOutput)?;

        balances::upsert(
            &mut *connection,
            database_user_id,
            asset_record.id,
            snapshot.available(),
            snapshot.locked(),
        )
        .await
        .map_err(AdminServiceError::Database)?;

        Ok(prepared.map_result(|_| deposit_record))
    }
}
