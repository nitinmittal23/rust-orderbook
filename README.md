# Rust Order Book

A small exchange backend built with Rust, Axum, Tokio, and PostgreSQL. It accepts orders, matches buyers and sellers, updates their balances, and serves the order book and trade history over HTTP.

Matching happens in memory. PostgreSQL saves both the instructions the engine needs to recover and the results of each completed instruction. The API shows order book changes after the database commits them.

## Run locally

You need a recent Rust toolchain, PostgreSQL, and the SQLx CLI with PostgreSQL support. Create an empty development database named `orderbook`, then run these commands from the repo root. Replace the database username and password with your own.

```sh
export DATABASE_URL='postgres://your_user:your_password@localhost:5432/orderbook'
sqlx migrate run
cargo run
```

The server listens on `http://127.0.0.1:3000`. You can also put `DATABASE_URL` in a local `.env` file. Run the migrations before starting the server. The server does not run them at startup. If you already run this project, apply the pending migrations, including [the order request receipt migration](migrations/202609280008_add_order_request_receipts.sql).

```sh
curl -fsS http://127.0.0.1:3000/health
cargo test
```

### Run a standby locally

Leave the active backend running. In a second terminal, use the same `DATABASE_URL` and run:

```sh
cargo run -- --standby
```

The standby takes a snapshot of the saved exchange and prints the command number it started from. Place or cancel an order through the active backend and watch the standby terminal for the new command number. The standby reads PostgreSQL and updates its own copy in memory. The active process serves HTTP and saves results. Use Ctrl+C to stop the standby.

To try automatic takeover on the same machine, start the second terminal with `cargo run -- --standby --auto-promote`. Use a database role that can write when it becomes active. Stop the original active process and leave the standby running. After it acquires both PostgreSQL locks, it reloads the latest saved exchange, settles unfinished journal commands, and starts serving HTTP on the same port.

## Place your first order

Run this against a fresh development database. The script uses `jq` to read the new user's ID and `uuidgen` to create an order request ID. The simple market below trades ETH for USD, with a minimum increment of one dollar for price and one ETH for quantity.

```sh
api=http://127.0.0.1:3000

curl -fsS -H 'Content-Type: application/json' -d \
  '{"symbol":"ETH","name":"Ether","decimals":0}' "$api/admin/assets"
curl -fsS -H 'Content-Type: application/json' -d \
  '{"symbol":"USD","name":"US Dollar","decimals":0}' "$api/admin/assets"
curl -fsS -H 'Content-Type: application/json' -d \
  '{"base":"ETH","quote":"USD","price_tick":"1","quantity_step":"1"}' "$api/admin/markets"

user_id=$(curl -fsS -H 'Content-Type: application/json' -d \
  '{"display_name":"Alice","email":"alice@example.test"}' "$api/users" | jq -er '.id')
curl -fsS -H 'Content-Type: application/json' -d \
  '{"asset":"USD","amount":"1000","reference_id":"demo-deposit-1"}' \
  "$api/admin/users/$user_id/deposits"

request_id=$(uuidgen)
curl -fsS -H 'Content-Type: application/json' -H "X-User-Id: $user_id" \
  -H "Idempotency-Key: $request_id" -d \
  '{"base":"ETH","quote":"USD","side":"buy","price":"100","quantity":"2"}' \
  "$api/orders/limit"

curl -fsS "$api/markets/ETH/USD/depth"
curl -fsS -H "X-User-Id: $user_id" "$api/account/balances"
curl -fsS -H "X-User-Id: $user_id" "$api/account/order-requests/$request_id"
```

With no seller yet, the buy stays in the book as a bid for 2 ETH at 100 USD. Alice has 800 USD available and 200 USD locked for that order. Prices, quantities, and amounts in the API are decimal strings. The engine converts them to whole numbers in the asset's smallest unit for calculations.

## What happens when an order comes in?

1. **The API puts the instruction in line.** The handler creates an `EngineCommand`, such as placing a limit order or cancelling an existing order. [`TradingService::execute_with_request_id`](src/application/trading.rs) waits for space in a bounded queue, gives the command a sequence number, and sends it. The HTTP call waits on a one-shot channel, a private channel for that command's single reply.
2. **The journal writer saves the instruction.** [`write_journal`](src/application/trading.rs) encodes each command as JSON and writes up to 32 available commands at once into the PostgreSQL journal. It sends saved commands to the matcher through a second queue. The queues move work between workers, and the journal lets the engine find unfinished work after a restart.
3. **The matcher works out what should change.** It checks the user, assets, market, and client order ID in memory. The journal writer passes the current catalog revision along with each batch. When configuration changes, the matcher reloads the catalog before preparing commands that saw the newer revision. It then matches on its own working copy. Each order stages only its market and the balances it touches. [`PendingOrder`](src/application/trading.rs) carries the proposed changes and the data needed to save the result.
4. **The settlement worker saves the result.** [`run_settlement`](src/application/trading.rs) receives the prepared work through a small queue. It writes orders, trades, balances, balance movements, and the journal outcome in a transaction. Successful orders also get a [versioned settlement record](src/application/settlement_record.rs) in the journal that can be read back alongside the original command and any request receipt. If two ready orders share a commit and the first is rejected, the second is recalculated if it depended on the first.
5. **The live book changes and the API replies.** The settlement worker publishes successful changes to the shared exchange after PostgreSQL commits. While the write is waiting on PostgreSQL, book readers can still see the last published book. The matcher then sends the result back to the API handler. A client that disconnected can look up a saved result later.

A limit order trades at its price or better, and any unfilled quantity can stay in the book. A market order trades against available prices now. A market buy also specifies `max_quote_amount` to cap spending. A stop-limit order becomes a limit order once its stop price is triggered. Cancelling an open order releases the balance reserved for its remaining quantity.

## Restarts and safe retries

At startup, [`load_exchange`](src/application/loader.rs) rebuilds the exchange from committed PostgreSQL rows. The recovery worker then decodes journal entries that still have no outcome and processes them by sequence number before opening the HTTP listener.

- **The server stopped before the journal write.** A command that existed only in the first queue is lost. The client can submit it again with the same request ID.
- **The server stopped after the journal write.** The unfinished command is recovered from PostgreSQL and finished after restart.
- **PostgreSQL committed but the reply was lost.** The saved result is available by request ID. Recovery skips completed commands.

### Order request receipts

Send an optional UUID in `Idempotency-Key` with any placement or cancellation. This gives the request a handle even if the first response never arrives. Look it up with the same `X-User-Id` you used for the order.

| Receipt lookup | What it means |
| --- | --- |
| `202` with `state: pending` | The journal has the command. Check again later. |
| `200` with `state: applied` or `rejected` | The receipt contains the original `http_status` and response `body`. |
| `404 REQUEST_NOT_FOUND` | No journal entry is visible yet. If you retry, send the same request with the same key. |

Reusing a key already in the journal for the same user returns `409 DUPLICATE_REQUEST_ID`. A separate field, `client_order_id`, identifies a placement and rejects another placement for that user with the same ID. The two IDs solve different problems. The request key helps recover the API result for placements and cancellations. The client order ID helps prevent creating the same order twice. Errors caught by the HTTP handler before queuing have no journal receipt.

## API at a glance

| What you want | Endpoints |
| --- | --- |
| Create setup data | `POST /admin/assets`, `POST /admin/markets`, `POST /users`, `POST /admin/users/{user_id}/deposits` |
| Place orders | `POST /orders/limit`, `POST /orders/market`, `POST /orders/stop-limit` |
| Cancel an order | `DELETE /markets/{base}/{quote}/orders/{order_id}` |
| Read a market | `GET /markets`, plus `GET /markets/{base}/{quote}/` followed by `book-ticker`, `depth`, `trades`, `candles`, or `stats` |
| Read an account | `GET /account/orders`, `GET /account/trades`, `GET /account/balances`, `GET /balances/{asset}`, `GET /markets/{base}/{quote}/orders` |
| Look up a request | `GET /account/order-requests/{request_id}` |
| Check the server | `GET /health`, `GET /metrics` |

For candles, try `GET /markets/ETH/USD/candles?interval=1m&limit=50`. Order writes and account reads use `X-User-Id` to select the account. This header is a development shortcut. Use the API in a trusted development environment.

## What changed in the 23-step backend update?

| Steps | What you get |
| --- | --- |
| 1–4 | Limit, market, stop-limit, and cancel actions now use the same command path. Commands get numbers and wait in order for the worker. |
| 5–7 | Commands can be encoded and decoded, the journal saves them in batches, and recovery uses the same matching logic as live trading. Tests check that replay gives the same results. |
| 8–10 | Trading validation uses one query. Each order stages only its own market and touched balances. |
| 11–13 | Balance updates and balance movement records use grouped writes. Prometheus measures queue waits and processing time by stage. |
| 14–16 | Deposits and the creation of assets, markets, and users use the same ordered journal. A later order sees setup changes in the order they were submitted to the engine. |
| 17–20 | The matcher hands a smaller package of proposed changes and results to a settlement worker. Duplicate client order IDs are rejected before matching. The public book updates only after a successful database commit. |
| 21–23 | A private working copy lets the matcher prepare one order ahead. Two ready order commands can share a PostgreSQL commit, and request receipts let clients recover lost responses. |

## Background accounting writer

`cargo run -- --project-orders` starts a worker that reads orders waiting for accounting writes. It saves the order, trades, and balances and marks that entry complete in the same transaction. If the process exits mid-write, the next worker can retry that entry.

To try deferred accounting after running the migrations, set `ORDERBOOK_ASYNC_ACCOUNTING=1` on the trading instances and run the worker in a separate terminal with the same database URL:

```sh
ORDERBOOK_ASYNC_ACCOUNTING=1 cargo run -- --standby --auto-promote
cargo run -- --project-orders
```

The API replies after the result is durable in the journal. The live book, order list, and available balances can show it before the accounting write completes. Trade history and charts may lag until the writer catches up. A newly active matcher finishes outstanding accounting work before accepting orders. Deposits and setup commands also wait for earlier accounting writes. The default trading mode saves the accounting rows before replying.

## Where to look in the code

| Area | Location |
| --- | --- |
| HTTP routes, JSON inputs and outputs, and errors | [`src/api/`](src/api/) |
| Queue, journal writer, matcher, and settlement worker | [`src/application/trading.rs`](src/application/trading.rs) |
| Saved command format | [`src/application/command_record.rs`](src/application/command_record.rs) |
| Exchange state and changes prepared by matching | [`src/exchange/`](src/exchange/) |
| Order books and matching rules | [`src/matching/`](src/matching/) |
| Available and locked balances | [`src/accounting/`](src/accounting/) |
| SQL queries and schema changes | [`src/persistence/postgres/`](src/persistence/postgres/) and [`migrations/`](migrations/) |

## Measure the backend

`GET /metrics` exports Prometheus metrics. `orderbook_trading_stage_seconds` tracks time in the journal and matcher queues, validation, matching, settlement writes, and the final commit. `orderbook_trading_command_sequence` shows the last sequence the worker reached. `orderbook_trading_lookahead_total` counts completed preparations during settlement, and `orderbook_settlement_batch_size` shows how many order commands shared a commit.

The optional local dashboard can be started with `docker compose -f docker-compose.observability.yml up -d`. Grafana is at `http://localhost:3100` and Prometheus is at `http://localhost:9090`. The bundled scrape target is `host.docker.internal:3000`, so the Prometheus container needs to reach the backend there.

The backend uses an LMAX-inspired pipeline with bounded Tokio channels and a single active matcher enforced by PostgreSQL advisory locks. It recovers by replaying unfinished commands. Standby mode follows the journal, and automatic takeover is opt-in.
