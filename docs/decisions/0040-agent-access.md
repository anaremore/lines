# Decision 0040: Agent Access (MCP Server + Shared Control Layer)

- **Status:** Accepted (2026-11-28)
- **Amends / relates to:** 0001 (dedicated Tokio runtime), 0004 (paper = live broker trait), 0006 (risk in OMS), 0012 (OMS independent of UI), 0014 (public core / private connectors), 0018 (one trading surface), 0020 (extensions), 0025 & 0027 (strategies & strategy gate), 0030 & 0035 (OS keychain secrets, never shown again), 0031 (single-executable in-app updates)

## Context

External coding and research agents (Claude Code, Codex, and similar MCP clients) are useful alongside Lines for inspecting positions, orders, fills, quotes, logs, and strategy state, and later for staging simulated orders under human supervision. An in-app assistant pane may also be useful later. Both surfaces must share one security boundary so that every read bound, untrusted-data envelope, approval card, hard limit, kill switch, and audit log lives in one place.

Lines already has the structural prerequisites:
- Every order enters one typed command pipeline (`lines_trading::command::Command`) into a single-threaded `TradingService` independent of the GPUI frame loop (`crates/lines-trading/src/service.rs`, `crates/lines-app/src/trading.rs`).
- Pre-trade risk (`RiskLimits`), guardrails (`Guardrails`), automated-origin tagging (`Origin::Automated`), and an automated-source gate (`strategy_gate.rs`) already live inside `lines-trading`.
- Secrets live in the OS keychain via `keyring` (`crates/lines-app/src/connections.rs`, Decision 0035), logs rotate and redact on a background thread (`crates/lines-app/src/logs.rs`, `redact.rs`), and deterministic simulation (`PaperBroker` + `Clock::Manual`) is built in.

## Decision

1. **Shared GPUI-free control layer (`crates/lines-agent`):**
   - Owns tool schemas, bounded read serializers, the untrusted-data envelope (`Untrusted<T>`), scope/capability checks, approval-request state machine, and audit logging.
   - Runs its IPC listener on its own dedicated Tokio runtime thread (Decision 0001). Never blocks the GPUI UI thread or `TradingService`.
   - External/user-authored strings (broker reject messages, journal notes/tags, calendar titles, strategy pause reasons, log lines) are wrapped in an explicit untrusted-data envelope before reaching any model.
   - Secrets (`keyring`, raw `settings.json`, `connections`, environment variables) and arbitrary file/shell execution are never exposed.

2. **Local-only transport + single-binary packaging (`lines mcp`):**
   - Ship the MCP stdio bridge as `lines mcp` on the existing single `lines` executable (exiting before GPUI initializes), preserving `.github/workflows/release.yml` packaging and Decision 0031 single-executable signed updates.
   - `lines mcp` speaks newline-delimited JSON-RPC 2.0 (hand-rolled minimal MCP subset over `serde_json`, avoiding extra SDK dependency churn under `deny.toml`) on stdio and proxies to the running app over OS-local IPC — **no TCP port, no localhost HTTP, no debug port**:
     - Windows: Named Pipe with `FILE_FLAG_FIRST_PIPE_INSTANCE` and an explicit current-user-only DACL (`SECURITY_ATTRIBUTES`).
     - macOS / Linux: Unix domain socket inside a `0700` directory with `0600` socket permissions and peer UID check (`peer_cred().uid() == geteuid()`).
   - Layered authentication: OS user isolation + per-run 256-bit random session token in an owner-only token file (`<data_dir>/agent.token`, deleted on shutdown) + peer PID inspection + in-app connection approval card (M1).
   - Off by default; never bound in screenshot, benchmark, or headless runs.

3. **Phased scope (MCP first; defer in-app assistant and live acting):**
   - **M0 (Transport spike):** `crates/lines-agent`, `lines mcp` stdio ↔ local IPC bridge, OS user ACL + token handshake + peer PID verification, and a `ping_app` smoke tool tested end-to-end on Windows, macOS, and Linux.
   - **M1 (Read-only MCP):** 9 bounded read-only tools (`get_accounts`, `get_positions`, `get_orders`, `get_fills`, `get_quote`, `get_bars`, `get_strategies`, `get_logs`, `get_workspace_summary`), untrusted envelope, Settings toggle, in-app connection approval card, redaction tests. External/paid level sources are excluded by default in M1.
   - **M2 (Paper/Sim acting only):** `Source::Agent(AgentId)` (`Origin::Automated`) + `AgentLimits` enforced inside `TradingCore::handle` before any broker dispatch, `Command::StopAgent` (`always_allowed`), in-app order approval card (`popover::Kind::AgentApproval`, click-outside never approves, TTL + price-drift check), and append-only `agent-audit.jsonl`. `ArmStrategy`, `SetGuardrails`, `SetRules`, `SetMaxOrderQty`, `ResetPaper`, `Reverse`, and `GroupPlace` are never offered to agents.
   - **Deferred:** `PaneKind::Assistant` (in-app chat pane, BYOK via `keyring`) and **M3 (live acting)** are deferred until M1 and M2 prove daily value. Live acting is **not** committed; if ever added, it requires an explicit opt-in flag, per-session manual arming, and two independent security reviews (Tier C).

4. **Default `AgentLimits` (fail-closed, enforced in `TradingCore` regardless of UI approval):**
   - `allowed_products = []` (deny all until explicitly allowlisted)
   - `max_order_qty = 1`, `max_position = 2`
   - `max_notional = 500_000`
   - `max_submits_per_min = 6`, `max_modifies_per_min = 12`
   - `max_daily_loss = 500` (realised + unrealised on `Source::Agent` fills; breaching it trips `StopAgent`)
   - `allow_live = false` (hard-off in M2; `AccountKind::Unknown` treated as live)

## Consequences

- External MCP clients (Claude Code, Codex) can connect to a running Lines instance with zero open network ports and zero changes to single-binary release packaging.
- Every acting path in M2+ is testable with gate-removal unit tests and deterministic end-to-end tests against `PaperBroker` + `Clock::Manual`.
- Future in-app assistant work can drop into `PaneKind::Assistant` and call `lines_agent::ControlLayer` in-process without duplicating any tool, bound, approval, or audit logic.
