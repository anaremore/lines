# 0041: A ProjectX Gateway connector for TopstepX: data and execution, private, staged

**Status:** Proposed (drafted 2026-12-14 for the owner; not accepted, nothing built)

**Context:**
- New Topstep accounts have been TopstepX-only since 2025-07-07 (ROADMAP "Vendor access
  status"), so the Rithmic path (decision 0014) doesn't reach them.
- TopstepX runs on ProjectX. As reported to the planning thread, ProjectX narrowed to serving
  TopstepX alone in February 2026. Its **Gateway API** is a REST API plus two SignalR hubs
  (user and market).
- **Commercial terms, as reported (confirm before building, see the brief's "Verify first"):**
  - no vendor fee for Lines;
  - the trader buys the API subscription, which covers every combine, practice and funded
    account under one TopstepX profile;
  - the subscription includes real-time top of book and depth (L2), with no CME sub-vendor
    (ILA) license for Lines;
  - orders must originate from the trader's own device: no VPS or server-side order routing.
- That last term suits Lines exactly: a native desktop app, on the trader's machine, where
  the connector, the keys and the order path all live.
- The seams already exist: `SourceExtension` (`lines_feed::extension`, `API_VERSION` 2;
  decisions 0011, 0020, 0030, 0035) and `BrokerExtension` (`lines_trading::extension`;
  0004, 0018). The Sierra DTC broker (0023, 0024) set the safety pattern for a first venue.

**Decision (proposed):**

1. **Private, like every live connector.** A `projectx` source and a `projectx` broker live in
   the private `lines-connectors` repo and the official build (0014, 0020). The public repo
   gains no vendor name in code. A public interface change it needs ships with its
   `lines-connectors` PR opened alongside.
2. **One login, two extensions.** Both read the same Settings › Connections fields (0030 §3):
   - `username` (`FieldKind::Text`, required);
   - `api-key` (`FieldKind::Secret`, required, OS keychain, never shown again: 0035).

   Both share one token holder inside the connector (`POST /api/Auth/loginKey`). The token is
   renewed well before its 24-hour life ends, and never reaches a frame, a log, a recording or
   diagnostics.
3. **Market data is an I/O-free session (0011).** The connector's `DynTransport`:
   - speaks SignalR JSON protocol v1 over WebSocket (handshake, `0x1E` record separators,
     invocation, ping and close messages), over `tokio-tungstenite` with `rustls` and the
     `ring` provider, never native TLS;
   - hands the session one `Text` frame per SignalR message, with the `0x1E` separator removed
     (no frame ever holds the token);
   - runs REST calls (POST with a bearer token) for the session's `Outgoing::HttpGet` requests
     to `projectx:` pseudo-URLs, and returns each body as an `Http` frame.

   The session is therefore the same code live, recorded (`.lfr`) and replayed, and feeds the
   local store (0019) like Databento and Kraken.
4. **Exact numbers (0002).** Prices and sizes arrive as JSON numbers. They are read from the
   raw JSON text (`serde_json` `RawValue`) with the product's `PriceScale::parse_decimal`, then a
   separate tick check (it doesn't check the tick), and `QtyFormat::parse_decimal` for sizes.
   Never through `f64`. A value off the product's grid or tick is counted and dropped, never
   rounded.
5. **One market session per user.** If the market hub refuses a second session or replaces
   it, Lines shows that as the source's status, in plain words. It never reconnects in a loop
   that steals the session back from the trader's other app. HTTP 429 backs off on the
   server's terms.
6. **Execution is a `BrokerExtension` with the 0023 safety rules, adapted:**
   - **Account class first, then kind, failing closed:** each account gets a class (Practice,
     Evaluation, Funded or Unknown), taken only from an explicit venue field, never from its
     name.
     - **Only class Practice maps to `AccountKind::Simulated`.**
     - Evaluation (combine) and Funded map to `Live`, even when the venue marks them
       simulated money. A prop evaluation is a real commitment to the trader, and a SIM badge
       on it would skip the app's live-only protections (0006: paper and live are
       unmistakable; 0024 alignment).
     - Unknown maps to `Unknown`, which is treated as live.
   - Stage 2 needs the class to be Practice. If the venue has no field that marks practice
     specifically, every account is Unknown, stage 2 stays closed, and practice accounts wait
     for stage 3's gate.
   - **Startup reconciliation:** accounts, open orders, positions and fills are rebuilt from the
     venue before an account is listed (`BrokerCaps::external_fills` contract).
   - **Staged enablement**, each stage a separate owner go:
     1. **Observe:** read only; no order message is ever sent. The default.
     2. **TopstepX Practice:** order entry only on accounts whose class is Practice.
     3. **Evaluation (combine) and funded accounts:** behind the 0023 live gate (allowlist,
        typed confirmation, contract alignment per 0024, audit log). Funded accounts are real
        money to the trader.
   - Flatten and Cancel all are always available in every stage that can place an order.
7. **Capabilities come from what the venue does, not from its name (0018).** `oco` is declared
   only if Lines' `Order::oco` and `reduce_only` semantics hold exactly at the venue. Otherwise
   it stays `false`, and chart exits stay refused there. `server_brackets` is declared only for
   brackets the venue holds after Lines closes.
8. **Attribution** goes through `Attribution` (logos and notices) if the vendor's terms ask for
   it. Lines draws it, as for every connector.

**Alternatives considered:**
- **Wait for Rithmic to reach Topstep.** Rejected: new Topstep accounts aren't on Rithmic, and
  nothing announced says that will change.
- **Route TopstepX orders through Sierra Chart (0023).** Rejected: as far as the planning
  thread knows, Sierra has no TopstepX connection, and a second hop adds a failure point to every order.
- **Use a SignalR client crate.** Not ruled out, but the protocol subset Lines needs (JSON
  hub protocol, no negotiation fallbacks, no long polling) is small, and a hand-written framer
  keeps the transport testable from recorded frames and keeps the TLS stack the one Lines
  already audits (`rustls`, `ring`). Decided in the brief: hand-written, about 300 lines and
  fuzzed.
- **A server component (VPS) for order routing.** Excluded by the vendor's terms as reported
  (V3 in the brief), and by Lines' design either way: the trader's machine is the only place keys and orders live.

**Consequences:**
- The ROADMAP's vendor-access section and milestone 12 gain a ProjectX line when this is
  accepted. Owner only: the API subscription and any vendor agreement.
- No TopstepX path exists until the connector ships. ROADMAP "Vendor access status" already
  says so; when 0041 is accepted, that line points here.
- Decision 0018's cross-source warning badge isn't needed while a pane uses ProjectX's own
  data, which is the default. A pane that pairs a ProjectX account with another source gets
  the badge proposed in 0042 §3.
- The full engineering plan is in `docs/briefs/projectx-topstepx.md`.
