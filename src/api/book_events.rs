use std::convert::Infallible;

use axum::{
    extract::{Path, State},
    response::sse::{Event, KeepAlive, Sse},
};
use futures_util::{Stream, StreamExt, stream};
use tokio::sync::broadcast::error::RecvError;

use crate::domain::{asset::AssetSymbol, pair::TradingPair};

use super::{error::ApiError, state::AppState};

pub(super) async fn stream(
    State(state): State<AppState>,
    Path((base, quote)): Path<(String, String)>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let base = AssetSymbol::new(&base)
        .map_err(|_| ApiError::bad_request("INVALID_BASE_SYMBOL", "invalid base symbol"))?;
    let quote = AssetSymbol::new(&quote)
        .map_err(|_| ApiError::bad_request("INVALID_QUOTE_SYMBOL", "invalid quote symbol"))?;
    let pair = TradingPair::new(base, quote)
        .map_err(|_| ApiError::bad_request("INVALID_TRADING_PAIR", "invalid trading pair"))?;

    if state.exchange.lock().await.market(&pair).is_none() {
        return Err(ApiError::not_found("MARKET_NOT_FOUND", "market not found"));
    }

    let updates = state.trading_service.subscribe_book_updates();
    let events = stream::unfold((updates, pair), |(mut updates, pair)| async move {
        loop {
            match updates.recv().await {
                Ok(updated) if updated != pair => continue,
                // A slow listener can refresh the current book after missing notifications.
                Ok(_) | Err(RecvError::Lagged(_)) => {
                    let event = Event::default().event("book_changed").data("{}");
                    return Some((Ok(event), (updates, pair)));
                }
                Err(RecvError::Closed) => return None,
            }
        }
    });

    // Send a first chunk immediately so the connection opens even on an idle market.
    let connected = stream::once(async { Ok(Event::default().comment("connected")) });
    Ok(Sse::new(connected.chain(events)).keep_alive(KeepAlive::default()))
}
