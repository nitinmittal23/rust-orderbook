//! The on-disk representation of one numbered trading command.

use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

use crate::{
    application::{
        admin::{CreateAsset, CreateMarket, DepositFunds},
        trading::{
            CancelOrder, EngineCommand, PlaceLimitOrder, PlaceMarketOrder, PlaceStopLimitOrder,
        },
        user::CreateUser,
    },
    domain::{
        asset::{Asset, AssetSymbol},
        order::Side,
        pair::TradingPair,
        primitives::{AssetAmount, OrderId, Price, Quantity, UserId},
    },
    exchange::MarketOrderRequest,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CommandRecord {
    V1 {
        sequence: NonZeroU64,
        user_id: u64,
        base: String,
        quote: String,
        action: Action,
    },
    DepositV1 {
        sequence: NonZeroU64,
        reference_id: String,
        user_id: u64,
        asset: String,
        amount: u128,
    },
    AssetV1 {
        sequence: NonZeroU64,
        symbol: String,
        name: String,
        decimals: u8,
    },
    MarketV1 {
        sequence: NonZeroU64,
        base: String,
        quote: String,
        price_tick: u128,
        quantity_step: u128,
    },
    UserV1 {
        sequence: NonZeroU64,
        display_name: String,
        email: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Limit {
        client_order_id: String,
        buy: bool,
        quantity: u128,
        price: u128,
    },
    Market {
        client_order_id: String,
        request: MarketAction,
    },
    StopLimit {
        client_order_id: String,
        buy: bool,
        quantity: u128,
        stop_price: u128,
        limit_price: u128,
    },
    Cancel {
        order_id: u64,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MarketAction {
    Buy {
        quantity: u128,
        max_quote_amount: u128,
    },
    Sell {
        quantity: u128,
    },
}

#[derive(Debug)]
pub enum CommandRecordError {
    Json(serde_json::Error),
    InvalidPair,
    InvalidAsset,
    InvalidUser,
    InvalidPrice,
}

pub fn encode_command(
    sequence: NonZeroU64,
    command: &EngineCommand,
) -> Result<String, serde_json::Error> {
    let (user_id, pair, action) = match command {
        EngineCommand::Limit(order) => (
            order.user_id,
            &order.pair,
            Action::Limit {
                client_order_id: order.client_order_id.clone(),
                buy: order.side == Side::Buy,
                quantity: order.quantity.value(),
                price: order.price.value(),
            },
        ),
        EngineCommand::Market(order) => {
            let request = match order.request {
                MarketOrderRequest::Buy {
                    quantity,
                    max_quote_amount,
                } => MarketAction::Buy {
                    quantity: quantity.value(),
                    max_quote_amount: max_quote_amount.value(),
                },
                MarketOrderRequest::Sell { quantity } => MarketAction::Sell {
                    quantity: quantity.value(),
                },
            };
            (
                order.user_id,
                &order.pair,
                Action::Market {
                    client_order_id: order.client_order_id.clone(),
                    request,
                },
            )
        }
        EngineCommand::StopLimit(order) => (
            order.user_id,
            &order.pair,
            Action::StopLimit {
                client_order_id: order.client_order_id.clone(),
                buy: order.side == Side::Buy,
                quantity: order.quantity.value(),
                stop_price: order.stop_price.value(),
                limit_price: order.limit_price.value(),
            },
        ),
        EngineCommand::Cancel(cancel) => (
            cancel.user_id,
            &cancel.pair,
            Action::Cancel {
                order_id: cancel.order_id.value(),
            },
        ),
        EngineCommand::Deposit(deposit) => {
            return serde_json::to_string(&CommandRecord::DepositV1 {
                sequence,
                reference_id: deposit.reference_id.clone(),
                user_id: deposit.user_id.value(),
                asset: deposit.asset.as_str().to_owned(),
                amount: deposit.amount.value(),
            });
        }
        EngineCommand::CreateAsset(create) => {
            return serde_json::to_string(&CommandRecord::AssetV1 {
                sequence,
                symbol: create.asset.symbol().as_str().to_owned(),
                name: create.name.clone(),
                decimals: create.asset.decimals(),
            });
        }
        EngineCommand::CreateMarket(create) => {
            return serde_json::to_string(&CommandRecord::MarketV1 {
                sequence,
                base: create.pair.base().as_str().to_owned(),
                quote: create.pair.quote().as_str().to_owned(),
                price_tick: create.price_tick.value(),
                quantity_step: create.quantity_step.value(),
            });
        }
        EngineCommand::CreateUser(user) => {
            return serde_json::to_string(&CommandRecord::UserV1 {
                sequence,
                display_name: user.display_name.clone(),
                email: user.email.clone(),
            });
        }
    };

    serde_json::to_string(&CommandRecord::V1 {
        sequence,
        user_id: user_id.value(),
        base: pair.base().as_str().to_owned(),
        quote: pair.quote().as_str().to_owned(),
        action,
    })
}

pub fn decode_command(json: &str) -> Result<(NonZeroU64, EngineCommand), CommandRecordError> {
    let record = serde_json::from_str(json).map_err(CommandRecordError::Json)?;
    let (sequence, user_id, base, quote, action) = match record {
        CommandRecord::V1 {
            sequence,
            user_id,
            base,
            quote,
            action,
        } => (sequence, user_id, base, quote, action),
        CommandRecord::DepositV1 {
            sequence,
            reference_id,
            user_id,
            asset,
            amount,
        } => {
            let asset = AssetSymbol::new(&asset).map_err(|_| CommandRecordError::InvalidAsset)?;
            return Ok((
                sequence,
                EngineCommand::Deposit(DepositFunds {
                    reference_id,
                    user_id: UserId::new(user_id),
                    asset,
                    amount: AssetAmount::new(amount),
                }),
            ));
        }
        CommandRecord::AssetV1 {
            sequence,
            symbol,
            name,
            decimals,
        } => {
            let symbol = AssetSymbol::new(&symbol).map_err(|_| CommandRecordError::InvalidAsset)?;
            let asset =
                Asset::new(symbol, decimals).map_err(|_| CommandRecordError::InvalidAsset)?;
            return Ok((
                sequence,
                EngineCommand::CreateAsset(CreateAsset { asset, name }),
            ));
        }
        CommandRecord::MarketV1 {
            sequence,
            base,
            quote,
            price_tick,
            quantity_step,
        } => {
            let pair = decode_pair(&base, &quote)?;
            let price_tick =
                Price::new(price_tick).map_err(|_| CommandRecordError::InvalidPrice)?;
            return Ok((
                sequence,
                EngineCommand::CreateMarket(CreateMarket {
                    pair,
                    price_tick,
                    quantity_step: Quantity::new(quantity_step),
                }),
            ));
        }
        CommandRecord::UserV1 {
            sequence,
            display_name,
            email,
        } => {
            let command = CreateUser::new(&display_name, &email)
                .map_err(|_| CommandRecordError::InvalidUser)?;
            return Ok((sequence, EngineCommand::CreateUser(command)));
        }
    };

    let pair = decode_pair(&base, &quote)?;
    let user_id = UserId::new(user_id);

    let command = match action {
        Action::Limit {
            client_order_id,
            buy,
            quantity,
            price,
        } => EngineCommand::Limit(PlaceLimitOrder {
            client_order_id,
            user_id,
            pair,
            side: if buy { Side::Buy } else { Side::Sell },
            quantity: Quantity::new(quantity),
            price: Price::new(price).map_err(|_| CommandRecordError::InvalidPrice)?,
        }),
        Action::Market {
            client_order_id,
            request,
        } => {
            let request = match request {
                MarketAction::Buy {
                    quantity,
                    max_quote_amount,
                } => MarketOrderRequest::Buy {
                    quantity: Quantity::new(quantity),
                    max_quote_amount: AssetAmount::new(max_quote_amount),
                },
                MarketAction::Sell { quantity } => MarketOrderRequest::Sell {
                    quantity: Quantity::new(quantity),
                },
            };
            EngineCommand::Market(PlaceMarketOrder {
                client_order_id,
                user_id,
                pair,
                request,
            })
        }
        Action::StopLimit {
            client_order_id,
            buy,
            quantity,
            stop_price,
            limit_price,
        } => EngineCommand::StopLimit(PlaceStopLimitOrder {
            client_order_id,
            user_id,
            pair,
            side: if buy { Side::Buy } else { Side::Sell },
            quantity: Quantity::new(quantity),
            stop_price: Price::new(stop_price).map_err(|_| CommandRecordError::InvalidPrice)?,
            limit_price: Price::new(limit_price).map_err(|_| CommandRecordError::InvalidPrice)?,
        }),
        Action::Cancel { order_id } => EngineCommand::Cancel(CancelOrder {
            user_id,
            pair,
            order_id: OrderId::new(order_id),
        }),
    };

    Ok((sequence, command))
}

fn decode_pair(base: &str, quote: &str) -> Result<TradingPair, CommandRecordError> {
    let base = AssetSymbol::new(base).map_err(|_| CommandRecordError::InvalidPair)?;
    let quote = AssetSymbol::new(quote).map_err(|_| CommandRecordError::InvalidPair)?;
    TradingPair::new(base, quote).map_err(|_| CommandRecordError::InvalidPair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_record_preserves_full_width_atomic_amounts() {
        let pair = TradingPair::new(
            AssetSymbol::new("ETH").unwrap(),
            AssetSymbol::new("USD").unwrap(),
        )
        .unwrap();
        let sequence = NonZeroU64::new(u64::MAX).unwrap();
        for request in [
            MarketOrderRequest::Buy {
                quantity: Quantity::new(u128::MAX),
                max_quote_amount: AssetAmount::new(u128::MAX - 1),
            },
            MarketOrderRequest::Sell {
                quantity: Quantity::new(u128::MAX),
            },
        ] {
            let command = EngineCommand::Market(PlaceMarketOrder {
                client_order_id: "order-1".to_owned(),
                user_id: UserId::new(7),
                pair: pair.clone(),
                request,
            });
            let json = encode_command(sequence, &command).unwrap();
            let (decoded_sequence, EngineCommand::Market(decoded)) = decode_command(&json).unwrap()
            else {
                panic!("expected a market order");
            };
            assert_eq!(decoded_sequence, sequence);
            assert_eq!(decoded.request, request);
            assert_eq!(decoded.client_order_id, "order-1");
            assert_eq!(decoded.user_id, UserId::new(7));
            assert_eq!(decoded.pair, pair);
        }
    }

    #[test]
    fn deposit_record_round_trips_the_reference_and_exact_amount() {
        let sequence = NonZeroU64::new(8).unwrap();
        let command = EngineCommand::Deposit(DepositFunds {
            reference_id: "reference-7".into(),
            user_id: UserId::new(10),
            asset: AssetSymbol::new("USD").unwrap(),
            amount: AssetAmount::new(u128::MAX),
        });
        let json = encode_command(sequence, &command).unwrap();
        let (decoded_sequence, EngineCommand::Deposit(deposit)) = decode_command(&json).unwrap()
        else {
            panic!("expected a deposit");
        };
        assert_eq!(decoded_sequence, sequence);
        assert_eq!(deposit.reference_id, "reference-7");
        assert_eq!(deposit.user_id, UserId::new(10));
        assert_eq!(deposit.asset.as_str(), "USD");
        assert_eq!(deposit.amount, AssetAmount::new(u128::MAX));
    }

    #[test]
    fn command_record_rejects_an_unknown_version_or_zero_sequence() {
        let record = r#"{"v1":{"sequence":1,"user_id":2,"base":"ETH","quote":"USD","action":{"cancel":{"order_id":42}}}}"#;
        assert!(decode_command(record).is_ok());
        assert!(decode_command(&record.replace("v1", "v2")).is_err());
        assert!(decode_command(&record.replace("\"sequence\":1", "\"sequence\":0")).is_err());
    }
}
