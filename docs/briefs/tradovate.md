# Tradovate connector and cross-source execution: engineering brief

Status: brief for decision 0042 (**Proposed**). Nothing here is built, and nothing may be built
until the owner accepts 0042. The connector goes in the private `lines-connectors` repo
(decisions 0014, 0020). The cross-source badge, alignment and price sanity are public and
vendor-neutral.

## Verify first

| # | Claim | Blocks |
|---|-------|--------|
| T1 | Personal API access needs a funded retail account and a monthly add-on, and isn't available on prop-firm accounts. | Stage B scope (owner) |
| T2 | Streaming Tradovate market data in a third-party app requires a CME sub-vendor license. Execution only (orders, fills, positions, account state) does not. | Stage B design |
| T3 | The OAuth partner program lets prop-firm users connect with no API add-on. Partner `cid` and `sec` are per app. | Stage A (owner) |
| T4 | Hosts: `demo.tradovateapi.com` and `live.tradovateapi.com` (REST `/v1`, WebSocket `/v1/websocket`). The market data host isn't used. | Slice 1 |
| T5 | Token lifetime (reported about 90 min) and `auth/renewaccesstoken`. | Slice 1 |
| T6 | Penalty responses carry `p-ticket`, `p-time` (seconds) and possibly `p-captcha`. With `p-captcha`, no automated retry is allowed. | Slice 1 |
| T7 | `orderStrategy` brackets: held by the server after the client disconnects; one exit's fill cancels the other; partial fills shrink the other exit. | Slice 5 (`oco`) |

## Stage A: vendor partnership (owner)

- The owner applies to NinjaTrader Group's OAuth partner program and handles the agreement,
  fees and review. Agents draft text only if asked.
- If it is granted: `cid` and, only if the vendor requires one, `sec` are never in this repo,
  a log, a recording, a screenshot or an issue.
  - Preferred: a PKCE public-client flow with no `sec` in the app.
  - If a `sec` is required, it comes from the private repo's build secrets and is
    **extractable from the shipped binary**. Whether that is acceptable is the owner's call
    with the vendor (0042 §1).
- The OAuth flow opens the system browser to the vendor's authorize URL. The redirect comes
  back to a loopback listener on `127.0.0.1` with a random port and a PKCE verifier if the
  vendor supports one. The resulting tokens go in the OS keychain (`FieldKind::Secret`
  semantics: never shown, 0035).

## Stage B: execution-only broker

### Settings › Connections fields

- **Personal access (before OAuth):**
  - `username` (Text, required);
  - `password` (Secret, required);
  - `environment`: `FieldKind::Choice(&["demo", "live"])`, default `demo`.

  Live is also gated by the stage (below), not by this field alone.
- **After Stage A:** a Sign in button runs the OAuth flow instead, and the username and
  password fields go away.
- `plan()`: "Orders only: prices from <the pane's source>".

### WebSocket protocol (private `tradovate/src/ws.rs`, pure framer plus fuzz target)

- **Server frames** (first byte):
  - `o`: open;
  - `h`: server heartbeat;
  - `a[...]`: a JSON array of messages;
  - `c[code,"reason"]`: close.
- **Client request:** `endpoint\nrequestId\nquery\nbody`, with an empty line for an empty part.
  Authorize first: `authorize\n0\n\n<accessToken>`.
- **Responses** in `a[...]` carry `{"i": requestId, "s": status, "d": data}`. Events carry
  `{"e": "props" | "shutdown" | …, "d": …}`.
- **Heartbeat:** the client sends `[]` every 2.5 s from the connector's own task (brokers have
  no `Timing`; that is a `SourceExtension` setting). No server frame for 10 s means the
  connection is dead.
- **Request ids** are a per-connection counter. Each pending id maps to its waiting operation,
  and an answer to an unknown id is counted and ignored.

### Penalty-ticket rate limiting

Any request, REST or WebSocket, can come back with `p-ticket` and `p-time`:
1. The **whole connection's** request queue pauses for `p-time` seconds. Nothing else is sent
   to the venue in that time.
2. What happens to the request that drew the penalty depends on what it is:
   - **Order entry** (`placeorder`, `modifyorder`, `startOrderStrategy`,
     `modifyOrderStrategy`) is **never resent**. The command is answered as denied ("venue
     rate limit: retry in Ns"), and the trader decides again on current prices.
   - **Reads, the sync request and ways out** (cancel, interrupt strategy, liquidate) are sent
     again after `p-time` with `p-ticket` added to the body. A cancel arriving late is still
     safe, because it can only reduce exposure.
3. A response with `p-captcha` stops all automated requests. The account chip shows "venue
   asks to sign in again (rate limit)", and only a manual Connect resumes.
4. A trader command that arrives during a pause is **denied** with "venue rate limit: retry in
   Ns". It is never queued silently: a stale order is worse than a refused one.

Write this as a pure state machine (`Penalty { until, ticket }`) driven by a manual clock in
tests.

### Startup snapshot

- `user/syncrequest` with `{"users": [userId]}` returns accounts, positions, orders, fills,
  order strategies and cash balances in one answer. Props events then stream changes.
- Reconciliation follows the ProjectX brief's order: adopt open orders not placed by Lines,
  seed positions, and deduplicate fills by id between the snapshot and the first events.
  List an account only after this (`external_fills` contract).

### Accounts

- **Personal demo-environment accounts** (the trader's own, no prop firm) are `Simulated`.
- **Prop-firm accounts** (signed in through Stage A OAuth, or carrying the venue's
  prop/firm marker) are `Live` whatever environment hosts them, including evaluations on demo
  servers. They are never `Simulated`, and never get stage 2 entry (the same rule as 0041 §6).
- On the live environment: `Live`; `Unknown` when the account record lacks the fields Lines
  reads.
- Prop accounts are never inferred from names.

### Orders

| Lines | Tradovate |
|-------|-----------|
| `Place` limit, market, stop, stop-limit | `order/placeorder` (`orderType`, `action` Buy/Sell, `orderQty`, `price`, `stopPrice`), with prices rendered from `Price` exactly |
| `PlaceBracket` | `orderStrategy/startOrderStrategy` (`orderStrategyTypeId` for brackets; params JSON with entry, exits in ticks or prices) |
| `Modify` (single) | `order/modifyorder` |
| `Modify` (bracket leg) | `orderStrategy/modifyOrderStrategy` |
| `Cancel` | `order/cancelorder` (strategy: `orderStrategy/interruptOrderStrategy`) |
| `Flatten` | `order/liquidateposition` |
| client order id | `customTag50` (unique per account). A lost answer is settled by searching every order state for the tag, never by placing again; inconclusive means "order state unknown" (as in the ProjectX brief) |

- **Starting `BrokerCaps`:**

```rust
BrokerCaps { market_orders: true, stop_orders: true, modify: true,
             server_brackets: false, oco: false, fractional_qty: false,
             external_fills: true }
```

- `server_brackets` and `oco` become `true` only after T7 is proven by a Sim test the owner
  runs. Then `Order::oco` and `reduce_only` map onto order strategies, and chart exits work
  there.

### Prices from another source

- The broker's `market()` ignores pane data, like every live broker.
- The **public** cross-source layer (below) checks every order before `admit`.

## Public part: cross-source execution (decisions 0018, 0024 generalized)

Vendor-neutral. It applies to every broker account whose pane source isn't the broker's own
data.

1. **Knowing a broker's own source:** add `fn own_source(&self) -> Option<&str>` to
   `BrokerExtension`, with a default of `None`. `None` means the broker has no data of its
   own, so every pairing is cross-source. This is an additive public change, shipped with its
   `lines-connectors` companion PR.
2. **Badge:** `trading.rs` already knows each account's venue. A pane whose source isn't the
   account's broker's own source shows a header badge, "prices: <source label>", using theme
   warning tokens with a glyph so it isn't color alone (design.md). The account chip shows it
   too. It shows in the main window, in popped-out panes, and on chart, DOM and T&S. Hidden
   tabs do no paint work.
3. **Override:** the first order from such a pairing asks once per account and source per
   session ("Trade <account> on prices from <source>?"). The answer is kept for the session
   only. Paper accounts never ask (0018).
4. **Alignment** (0024 generalized, at order time, never cached across a roll): the pane's
   contract = the resolver's (unless pinned) = the broker's definition of the routed symbol,
   by product, year, month and price scale. The broker side comes from a new optional
   `Broker::contract_of(&ContractKey) -> Option<ContractCheck>` (default `None`: no check
   possible, so a live order is blocked and a Sim order gets a warning).
5. **Price sanity:** see 0042 §3.
6. **Broker card actions:** `BrokerExtension` has no actions, Test or Connect/Disconnect
   today (those are `SourceExtension`'s). The Sign in, Test and Connect/Disconnect buttons
   need an additive `fn actions(&self) -> Vec<SourceAction>` and
   `fn run_action(&self, key: &str) -> Result<String>` on `BrokerExtension` (defaults: none),
   mirroring the source's. They ship with `own_source` and `contract_of` in one public PR,
   with its `lines-connectors` companion.
7. **Tests:** pure functions for the badge decision and alignment, plus a screenshot of the
   badge on dark and light, standard and colorblind palettes, with the gallery entry.

## Slices

1. Framer, penalty state machine, auth (demo). Fuzz target.
2. Observe: `syncrequest`, props events, accounts, positions, fills, journal.
3. Public cross-source badge, override and alignment, with screenshots (this repo, tier B).
4. Demo-environment orders (owner go): place, modify, cancel, liquidate, audit log.
5. Order strategies (brackets and OCO) once T7 holds.
6. Stage A OAuth sign-in, when the partnership is granted.
7. Live accounts behind the 0023 live gate (owner only).

## Surfaces checklist

- **Entry points:** the Connections card (fields, plus Sign in, Test, Connect and Disconnect
  once the broker-actions addition in item 6 lands),
  the account list (section header `short_label`, plus " · Sim" only when every tradable
  account is SIM; the environment goes in each account's `label`), the palette's account
  switch.
- **Panes:** chart, DOM, T&S, popped-out windows, narrow widths (the badge's short form
  "prices: DB"), hidden tabs.
- **Themes:** dark and light, standard and colorblind, at DPI 1.0 and 2.0 (screenshots).
- **Sources:** paired with Databento, Rithmic, or an extension source; the pane's source
  stale or unavailable blocks the order with that reason.
- **Saved state:** nothing new saved, except an optional per-account preferred data source
  (an optional settings field, no migration).
- **Reverse states:** the override can be withdrawn by switching the pane to another source;
  Disconnect stops the broker.
