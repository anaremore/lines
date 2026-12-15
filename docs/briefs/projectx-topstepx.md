# ProjectX Gateway (TopstepX) connector: engineering brief

Status: brief for decision 0041 (**Proposed**). Nothing here is built, and nothing may be built
until the owner accepts 0041. All code goes in the private `lines-connectors` repo (decisions
0014, 0020). This public brief names the protocol only, never keys, account ids, usernames or
recorded data (0010).

## Verify first (before any code)

The claims below come from public vendor docs and reports to the planning thread. Each one is
checked against the vendor's live documentation and recorded in the connector's private notes
before the slice that depends on it starts. A claim that turns out wrong goes back to the
planning thread. Don't code around it.

| # | Claim | Blocks |
|---|-------|--------|
| V1 | Lines pays no vendor fee. The trader's API subscription covers every account under the profile. | Owner go (money and terms: tier C) |
| V2 | Real-time L1 and depth are included, and Lines needs no CME sub-vendor (ILA) license to show them on the trader's own machine. | Slice 2 |
| V3 | Orders must come from the trader's device (no VPS). Lines never relays orders through a server. | Design only (already how Lines works) |
| V4 | Auth: `POST /api/Auth/loginKey` `{userName, apiKey}` returns a token valid about 24 h. `POST /api/Auth/validate` renews it. | Slice 1 |
| V5 | Hubs are `…/hubs/market` and `…/hubs/user`, using SignalR JSON protocol v1 with the token as `access_token` on the URL. | Slice 1 |
| V6 | How the market hub treats a second session for the same user (the notice name reported as `GatewayMarketDataReplaced`, or a close). | Slice 2 |
| V7 | Rate limits: `History/retrieveBars` (reported 50 per 30 s) and everything else (reported 200 per 60 s); a limit hit answers HTTP 429. | Slices 2, 4 |
| V8 | Accounts carry an explicit simulated marker, and a field that tells **practice** apart from **combine (evaluation)** and **funded**. Record the exact field names and values. | Slice 4 (account kinds); stage 2 stays closed without the practice field |
| V9 | `Order/place` accepts a per-account unique `customTag`, and the user hub echoes it. | Slice 5 (idempotency) |
| V10 | Bracket fields on `Order/place` (stop-loss and take-profit in ticks): whether the venue holds them after the client disconnects, and whether one leg's fill cancels or shrinks the other. | Slice 6 (`server_brackets`, `oco`) |

## Where it plugs in

```
lines-connectors/
  crates/projectx/
    src/auth.rs        token holder: login, renew, invalidate (no I/O in tests: a fake clock)
    src/signalr.rs     SignalR JSON v1 framer (pure: bytes in, messages out) + fuzz target
    src/transport.rs   DynTransport: WebSocket + REST, token injection, 429 backoff
    src/session.rs     ProviderSession (I/O-free): quotes, trades, depth, history
    src/symbols.rs     ContractKey <-> ProjectX contract id ("CON.F.US.<root>.<M><Y>")
    src/source.rs      SourceExtension "projectx"
    src/broker/        BrokerExtension "projectx": accounts, orders, reconcile, audit
    src/attribution.rs Attribution, if the vendor's terms ask for one
```

The official binary registers both extensions with `Extensions::with_source` and the broker
registration (0020). The public app's names stay generic.

### Settings › Connections fields (0030 §3, 0035)

```rust
vec![
    Field { key: "username", label: "Username", kind: FieldKind::Text,
            required: true, env: Some("LINES_PROJECTX_USER"), keychain: None },
    Field { key: "api-key", label: "API key", kind: FieldKind::Secret,
            required: true, env: Some("LINES_PROJECTX_KEY"), keychain: None },
]
```

- The broker reads the source's fields by the same owner name (`field_setting("projectx", …)`)
  so the trader enters them once. If the app needs a broker field list of its own, it repeats
  these two with the same keys.
- The saved key shows "Configured", its origin and its last 4 characters, never the value
  (0035). **Test** runs `loginKey` and reports "signed in" or the vendor's refusal, in plain words.
- `plan()` (no I/O) reports what the last successful login learned, for example "live CME
  futures, depth · 3 accounts". Before that it reports nothing.

### Token lifecycle

- One `TokenHolder` per process, shared by the source and the broker (`Arc`).
- Login happens on the first `connect` or broker `open`, on the feed's Tokio runtime (0001),
  never on the UI thread.
- Renewal runs at 20 h, or at the first 401, whichever comes first, through `validate`. If
  that fails, it logs in again. If that fails too, both extensions report "refused: <reason>",
  and the source stops trying until Connect (`ActionKind::Connect`) clears the block. A wrong
  key never loops.
- The token appears only in the WebSocket URL and in `Authorization` headers built inside
  `transport.rs`. A test checks that no frame given to the session and no recorded byte
  contains the token or the key (feed them a known sentinel and search the recording).

## SignalR JSON v1, the subset Lines needs

Everything is text WebSocket frames. One frame can hold several records, and a record can span
frames. Each record ends with `0x1E`.

1. **Negotiate:** skipped. Connect straight to `wss://…/hubs/market?access_token=…` (the
   vendor's docs use `skipNegotiation` with WebSockets only). If V5 shows negotiation is
   required, add a `POST …/negotiate?negotiateVersion=1` before connecting and use its
   `connectionToken`.
2. **Handshake:** send `{"protocol":"json","version":1}\x1e`. Expect `{}\x1e`, or
   `{"error":"…"}\x1e` (fatal: report it).
3. **Message types** (`"type"` field):
   - **1, Invocation:** the server calls a client method (`{"type":1,"target":"GatewayQuote",
     "arguments":[contractId, {...}]}`), and the client calls hub methods the same way
     (`SubscribeContractQuotes`, `SubscribeContractTrades`, `SubscribeContractMarketDepth`, and
     the `Unsubscribe…` methods). Client invocations carry no `invocationId` unless a
     completion is wanted.
   - **3, Completion:** the answer to an invocation with an id. An `error` field is reported.
   - **6, Ping:** sent every 15 s when there's no other traffic (`Timing::keepalive_every`).
     Silence for `idle_timeout` (30 s) means the connection is dead.
   - **7, Close:** read `error` and `allowReconnect`. `allowReconnect: false`, or a
     replaced-session notice (V6), stops reconnecting and shows the reason.
   - Types 2, 4 and 5 (streaming) are not used. An unknown type is ignored and counted.
4. **Framer API (pure, in `signalr.rs`):**
   `Framer::push(&mut self, bytes: &[u8], out: &mut Vec<HubMessage>) -> Result<(), FrameError>`
   keeps the partial tail. `encode(&HubMessage) -> String` appends `0x1E`. A fuzz target (same
   style as `lines-fuzz`) feeds arbitrary bytes, and must never panic or grow memory without
   bound. The tail is capped at 1 MiB, and anything past that is a protocol error.

The transport splits records and hands the session **one `Frame::text` per record** with the
`0x1E` removed. A recording therefore holds one hub message per frame, and a replay rebuilds
exactly what the session saw.

## Market data session (`ProviderSession`, 0011)

- `start`:
  1. Send the three `Subscribe…` invocations for the contract (`symbols.rs` maps
     `ContractKey` to the contract id by rule, 0013).
  2. Ask for history as an `Outgoing::HttpGet("projectx:bars?contract=…&unit=2&n=1&start=…&end=…&partial=true")`.

  The transport turns that pseudo-URL into the authenticated `POST /api/History/retrieveBars`
  and returns the JSON body as an `Http` frame.
- **Quotes** (`GatewayQuote`) carry best bid and ask with sizes, and last.
- **Trades** (`GatewayTrade`, an array) become one `MarketEvent` trade each, with the
  aggressor side from the trade's side field when it has one, otherwise none (never guessed).
- **Depth** (`GatewayDepth`, an array of `{price, volume, type, …}`) rebuilds the book:
  - a reset entry clears the side or the book;
  - a bid or ask entry sets that level's size, and size 0 removes it;
  - best-bid and best-ask entries only confirm the top, and never invent a level the updates
    didn't give;
  - the book is emitted once per message (one atomic batch, as for every provider).

  Until the first reset or full snapshot arrives, the book is shown as building, never as a
  thin market (0030 §5).
- **Exact parsing (0002):** arguments are kept as `&RawValue`. Prices go through
  the product's `PriceScale::parse_decimal` on the raw text, followed by a separate tick check
  (`parse_decimal` checks the grid, not the tick). Sizes go through
  `QtyFormat::parse_decimal`. A number in exponent form, or off the grid or tick, is counted in the session's
  `unrepresentable` counter and dropped. No `f64` anywhere on this path.
- **History stitch:** the bars answer becomes `MarketEvent::History { bars, as_of }`, where
  `as_of` is the end time asked for. `HistoryComplete` follows once every page has arrived
  (pages of at most 20,000 bars, oldest first). `lines_core::stitch` joins them with live
  trades, as for Databento. A page refused with 429 is retried after the server's
  `Retry-After`, or 30 s, and the gap is shown as `HistoryGap` until it is filled.
- **Timing:** `keepalive_every` 15 s, `idle_timeout` 30 s, `stale_after` 5 s (the defaults
  except keepalive).
- **One session per user (V6):** a replaced-session notice ends the connection with
  `on_end`, and the status reads "market data in use by another app on this login". The
  session reports it as an error that isn't retryable (`ConnectionError::is_retryable` is
  `false`, in `lines-feed/src/connection.rs`), so the driver stops reconnecting; the card's
  Connect retries. A hub close with a 429 backs off and never hammers the server.
- **Local store and recordings:** nothing special. `local_store()` is `true`, and
  `decodes(provider, protocol)` matches `projectx` / `signalr-json-1`. Recordings made from it
  are marked as licensed data (0030 consequences) and never leave the machine (0010).

### Tests (all synthetic, built in code)

- Framer: split and joined records, a partial UTF-8 sequence across frames, the tail cap,
  pings, and a close carrying `allowReconnect`.
- Session: a scripted sequence of hub messages (quotes, depth reset, updates, removes, a trade
  burst, a history page), checked against the resulting `MarketEvent`s, with replay equality
  (same frames, same events).
- Exactness: `5012.25` and `5012.2500000001` (the second counted, not rounded), and `1e3`
  (counted).
- Token hygiene: the sentinel key and token never appear in a recording.

## Execution (`BrokerExtension` "projectx")

### Accounts (`AccountSource`)

- `Account/search` with `onlyActiveAccounts: true`, then the user hub's `SubscribeAccounts`.
- **Account class** (connector-internal): Practice, Evaluation, Funded or Unknown, from the
  explicit venue field V8 finds, **never from names**. A missing field or an unknown value
  gives Unknown.
- `ExtensionAccount.kind`, from the class only:

  | Class | Kind | Badge |
  |-------|------|-------|
  | Practice | `Simulated` | SIM |
  | Evaluation (combine) | `Live`, even if the venue calls it simulated money | LIVE |
  | Funded | `Live` | LIVE |
  | Unknown | `Unknown` (treated as live, 0006) | LIVE |

  So the app's live-only protections (0024 alignment, the live gate) cover every prop
  account, and SIM never appears on one.
- `tradable`:
  - `Err("observe only")` in stage 1;
  - in stage 2, `Err("practice accounts only")` for any account whose class isn't Practice
    (Unknown included). Without V8's practice field, stage 2 can't be turned on;
  - `Err("the venue says this account can't trade")` when the venue reports it can't;
  - stage 3 is ok only for accounts on the live allowlist.
- `label` reveals only what the owner chooses (default: the account's display name with its
  number shortened to its last 4 characters). The account id is never logged (CLAUDE.md
  "Never").
- An account is listed only once its positions and open orders are known (`external_fills`
  contract in `BrokerCaps`).

### Orders

| Lines | ProjectX |
|-------|----------|
| `Place` limit, market, stop, stop-limit | `Order/place` with type and side; prices as exact decimals rendered from `Price` (never `f64`) |
| `Modify` | `Order/modify` (size, limit, stop) |
| `Cancel` | `Order/cancel` |
| `Flatten` | `Position/closeContract`, then cancel that account's working orders on the contract |
| client order id | `customTag` = a Lines-made id, unique per account (V9) |
| order and fill events | user hub `GatewayUserOrder`, `GatewayUserTrade`, `GatewayUserPosition`, `GatewayUserAccount` |

- **Idempotency: an order is never re-placed automatically.** If an `Order/place` or
  `Order/modify` call times out or its answer is lost:
  1. The broker searches **every** order state by `customTag`: open, filled, canceled,
     rejected and expired (`Order/search` over the session, not `Order/searchOpen`). A market
     order that filled is no longer open.
  2. If it finds the order, it adopts that state and its fills.
  3. If the search is inconclusive (not found, or the search itself fails), the command's
     outcome is reported as **unknown** ("order state unknown: check the venue"). The account
     chip warns until the user hub or a later search settles it.
  4. The trader decides whether to place again. Placing again blind could double a position.
- **Rejections vs denials (0018):** a vendor refusal is `BrokerEvent::Rejected` with the
  vendor's words. A stage or allowlist refusal is `Broker::admit` returning `Err`, so nothing
  is sent.
- **Rate limits:** a token bucket per endpoint class (V7) inside the broker. A command that
  would exceed it is denied with "venue rate limit". It is never queued behind the trader's
  back.
- **`BrokerCaps`** (starting values; slice 6 raises them only with V10 proven by a Practice
  test the owner ran):

```rust
BrokerCaps { market_orders: true, stop_orders: true, modify: true,
             server_brackets: false, oco: false, fractional_qty: false,
             external_fills: true }
```

### Startup reconciliation (0012, 0023)

On every (re)connect, before listing accounts:
1. Load accounts.
2. For each account, load open orders (`Order/searchOpen`), positions (`Position/searchOpen`)
   and today's trades (`Trade/search`, from the last fill the journal saw).
3. Adopt open orders as externally placed unless their `customTag` is one of Lines'.
4. Subscribe the user hub (`SubscribeOrders`, `SubscribePositions`, `SubscribeTrades` per
   account).
5. Fills that arrived between step 2 and the subscription are deduplicated by trade id.

Local state is a cache. The venue's report wins.

### Quit and disconnect

The public API has no quit hook for brokers today. `Drop` on the connector's `Broker` closes
the hubs (cancel the WebSocket, don't await). **Working orders are never canceled on quit**:
they belong to the trader's account, and the venue holds them. If a later slice needs an
orderly quit (flushing the audit log), it adds `BrokerExtension::shutdown(&self)` with a
default no-op in the public crate, in a PR with its `lines-connectors` companion.

### Audit log (0023)

Every order action is appended to a local log beside the trading file, never synced: command,
account label (not id), contract, stage, request, the venue's answer, and timestamps.

### Staged safety gate (0023, adapted)

| Stage | What is sent | Who turns it on |
|-------|--------------|-----------------|
| 1 Observe (default) | Nothing. Accounts, orders, positions and fills are read. | On by default once the key is set |
| 2 TopstepX Practice | Orders only to accounts whose class is Practice (never Evaluation, Funded or Unknown, even when `Simulated`) | Owner (tier C: first order to a venue) |
| 3 Evaluation and funded | Orders to allowlisted accounts only. Needs a typed `LIVE` confirmation and contract alignment (0024: pane contract = resolver = venue contract id, exact). Switching from Practice to Live locks entry until confirmed again. | Owner only, in the app; agents never |

Flatten and Cancel all work in stages 2 and 3, for the accounts that stage covers.

## Slices (each one PR in `lines-connectors`, plus a public PR only where noted)

1. Auth and framer: `TokenHolder`, `signalr.rs`, fuzz target, Test button. No market data.
2. Market data: session, depth, history, recordings. Headless check:
   `lines --source projectx --headless 5` on the official build.
3. Symbols and picker: contract ids, front month, entitlements text (0030 §5).
4. Broker in observe mode: accounts, positions, orders, fills, reconciliation, journal.
5. Practice order entry (owner go): place, modify, cancel, flatten, audit, `customTag`.
6. Brackets and OCO, only if V10 holds. Then chart exits become possible there.
7. Evaluation and funded behind the live gate (owner go, and the owner runs the first order).

## Surfaces checklist (CLAUDE.md "Hit every surface")

- **Entry points:** Settings › Connections card (fields, Test, Connect and Disconnect), the
  picker (source tag), the account list (its section header is `short_label`, plus " · Sim" only when every
  tradable account is SIM: `account_menu::sections`). Showing the class ("Practice",
  "Combine", "Funded") needs no public change: the connector puts it in each account's
  `label`.
- **Panes:** chart, DOM and T&S on the source; "unavailable" when it isn't set up; stale when
  the hub goes quiet; the replaced-session status.
- **Saved state:** a pane saves `projectx` as its source (0030 §6). The account choice is
  saved by broker name. No new public saved format.
- **Reverse states:** Connect and Disconnect; stage up needs the owner, stage down is
  immediate.
- **Trading:** paper on ProjectX data works from slice 2 (0030 §11). `pnl_display` off hides
  venue P&L as it does for paper.
