# Settings reference

Every Settings row shows a brief description, always (at most 60 characters; owner, 2026-11-12). This page keeps the full text each row used to show, and the detail the brief one leaves out. Plugin settings describe themselves (Settings › Plugins shows each plugin's own text).

## General

- **Updates**: Automatic: download a newer release in the background and ask to restart (never during a trade). Notify only: say a newer release exists. Off: no request at all.
  Automatic never restarts on its own: it asks, and never while a position or order is open.
- **Time zone**: Times in charts, time & sales, the journal and strategies. Sessions, the VWAP reset and expiries stay on the exchange's clock.
- **Agent access (local MCP)**: Off by default. When on, Lines binds an OS-local IPC endpoint (Windows Named Pipe with current-user DACL, or Unix domain socket with `0600` permissions; never TCP) so local MCP clients (Claude Code, Codex) can connect via `lines mcp` for bounded read-only inspection of accounts, positions, orders, fills, quotes, bars, strategies, redacted logs, and workspace layout. Every new connection requires explicit in-app approval; turning this off disconnects active clients immediately.
- **Agent paper trading**: Off by default. When on (together with Agent access), allows local MCP clients to stage order actions on Lines' paper accounts (`stage_order`, `cancel_order`, `cancel_all_orders`, `flatten_position`) behind explicit in-app approval cards with TTL and price-drift checks (a card names the one contract it acts on, or says ALL; a symbol that means no contract, or several, is refused), plus fail-closed `AgentLimits` enforced inside `TradingCore` and an append-only `agent-audit.jsonl` log. Live, unknown and broker accounts (a broker's Sim accounts too) are always refused. The connection card's Access line says whether an approved client may stage these.
- **Agent allowed products**: Empty by default (deny all). Only products explicitly checked here may be targeted by agent-staged paper orders.
- **Agent max order qty**: 1 by default, up to 100. The largest single order (or bracket entry) an agent may stage; the core's `AgentLimits::max_order_qty`. Raising it asks first, as any loosening does. It can't exceed Agent max position.
- **Agent max position**: 2 by default, up to 200. The largest worst-case position (position plus open orders on the same side) an agent may build per contract; the core's `AgentLimits::max_position`. Changing Agent allowed products keeps both sizes.
- **Local AI order parser**: Off by default. When the Commands menu (Ctrl+Shift+P) reads typed words as an order but its fixed grammar doesn't know a word, a language model on this computer may read them instead (after a short pause, or at once with Tab): Ollama on `http://127.0.0.1:11434`, or Custom URL (`local_ai_url` in `settings.json`, loopback only: `127.0.0.1`, `localhost` or `[::1]`). The model is `llama3.2` unless `local_ai_model` names another. No redirects or proxies are followed. The model only fills in the order's words; prices, ticks and money are resolved exactly by Lines, and nothing is sent without Enter (stage on chart) or Ctrl+Enter (send). Negated, conditional or multi-order text is never sent to the model.

### Voice

Voice input fills the Commands menu's query (Ctrl+Shift+P) from speech. With nothing typed, hold Space to talk and release it to finish; or tap: Alt+V in Commands, its Mic button, or the "Commands: voice input" command (no key by default; Settings › Keys can give it one) listen until you pause (or press Mic, Enter or Space). The words are tidied for trading (spoken numbers, symbols and prices) and read exactly as typed words: the ticket card or the matching command shows, and nothing is staged, sent or run until you press Enter (stage, run) or Ctrl+Enter (send). Hold Shift when you finish to keep the words as said (only cleaned up). Esc cancels a take. The microphone is open only while a take records: Esc, closing Commands, or the window going to the background or minimizing closes it at once. Audio stays in memory, is wiped when done, and is never written to disk or logged.

- **Voice input**: Offline (Parakeet 0.6B) by default; Local HTTP; or Off (Space types a space, no Mic button).
- **Voice model**: Offline only. The NVIDIA Parakeet TDT 0.6B speech model and the ONNX Runtime library it runs on: a download of about 790 MB (the status line gives the exact size). Lines never downloads it by itself: Download voice model fetches the pinned files from their publishers, checks each one's SHA-256 and installs them into `<data folder>/voice`, with Cancel while it runs; it is ready at once, no restart. Lines also uses a pack named by `LINES_VOICE_DIR`, or one a build installed beside itself (only when it is exactly the pinned pack). With none, voice input in Commands says "Voice model not installed" with a Voice settings button.
- **Speech server**: Local HTTP only. An OpenAI-compatible speech server on this computer (`POST <url>/v1/audio/transcriptions`, such as whisper.cpp's server), `http://127.0.0.1:8080` by default; loopback only (`127.0.0.1`, `localhost` or `[::1]`), no redirects or proxies. Click it (or press Enter) to type a URL; Enter keeps it, Esc drops it, empty restores the default.
- **Speech model**: Local HTTP only. The model name sent with each request, `whisper-1` by default.

## Appearance

- **Theme**: System follows the OS light or dark mode.
- **Dark palette**: Up and down colors in the dark theme. Colorblind uses blue and orange; direction also shows by shape.
- **Light palette**: Up and down colors in the light theme.
- **UI zoom**: The size of text, rows, headers, menus and panels in every window (Ctrl+= / Ctrl+− / Ctrl+0). The chart's own time and price zoom stay on the wheel and drag.
- **UI font**: Text in menus, headers, labels and dialogs, in every window. Prices, sizes, times and P&L stay in IBM Plex Mono. A font that is no longer installed shows IBM Plex Sans.

## Keys

- **Key bindings**: Every key and its command. Click a key to change it.

## Charts

- **Bar period**: The timeframe a new chart starts with.
- **Trade history on new charts**: When on, a new chart shows your closed trades on its contract (Alt+E on a chart).
- **Drawing tools on new charts**: When on, a new chart shows the drawing toolbar (each chart: its menu's Show).
- **Drawing tools position**: Where the drawing toolbar sits on every chart: a column at the left or a row on top.
- **Studies**: What a new chart shows: set with "Save as default for new charts" in a chart's studies menu (Ctrl+I).
- **Hollow candles**: Which direction's candle bodies are hollow (the other is filled), so direction never relies on color alone.

## DOM

- **Grouping**: Ticks per row in a new DOM (G cycles them in a DOM).
- **Trail in new DOMs**: A new DOM starts with the price trail column on.
- **Join buttons**: Join bid and Join ask in the DOM's trading panel.
- **Columns**: The columns a new DOM shows. The price column always shows, and the trail column shows while the trail is on. Per DOM: right-click a column header, or the palette's "Columns:" commands.

## Order entry

- **Default quantity**: The order size of a product you haven't set one for, in every open pane.
- **P&L display**: How positions and the trading panel show profit and loss.
- **Order tags on the chart**: Where working orders' tags sit: beside the price axis, or at the plot's left edge with the position's.
- **Bracket presets**: Stop and target pairs per account and product. The DOM panel's Edit… edits the same list in place.
- **Bracket units**: Show bracket distances in ticks or points (stored in ticks, exact).
- **Move stop and target with the entry**: Dragging an unfilled entry moves its stop and target too.
- **Confirm broker orders far from its price**: 40 ticks by default; empty is off. A broker account trading on a pane whose prices come from another source than the broker's own: a limit or stop (or a drag) more than this many ticks from the broker's last price (its newest fill on the contract, else its newest working order the broker acknowledged) waits for the same order again within 4 s (CONFIRM; Esc or any other order drops the wait). Paper accounts, market orders, Flatten and Cancel all are never held. Raising it or turning it off asks for a yes.
- **Copy to Sim accounts**: Off by default. Copy groups may send orders to Sim (simulated broker) accounts; paper followers are always copied, live ones never from here. Turning it on asks for a yes; no command or palette entry sets it (the palette opens the window at it).
- **Disable trading when a DOM loses focus**: Off by default (↺ shows the default): the trading switch stays as you set it.
- **Disable trading on an account change**: Off by default.
- **Disable trading on a contract change**: Off by default (a roll, a picker switch, a linked pane).

## Accounts

- **Account**: The account the page shows (Alt+A or its picker steps through them): paper accounts, plus each broker's (read-only while observed), and its rules.
- **Guardrail lockout**: While locked out you can tighten your guardrails; loosening waits until the session resets.
- **Daily loss limit**: Your own limit per trade date, in whole dollars (realized and open, fees included). Empty: off.
- **Max position**: Contracts per contract month (ES Dec and ES Mar are each capped), worst case: position plus open orders on one side. Empty: off.
- **Largest order**: The most contracts one new order (or a resize) may have on this paper account; the core refuses a larger one from every way in: DOM, chart, trade panel, keys, strategies. Exits that only close the position are never held to it. Empty: no limit. Paper accounts only.
- **Max trades per day**: Round trips per trade date. Empty: off.
- **Cooldown after losses**: Losing trades in a row that start a cooldown. Empty: off.
- **Cooldown length**: How long entries wait after the losing streak, in minutes. A new streak (or a pause after a loss) that ends later extends a cooldown in force; one that ends sooner never shortens it.
- **No entries before the close**: No new entries this many minutes before the session closes. Empty: off.
- **Pause after a loss**: After any losing round trip (P&L net of fees below zero), new entries wait this many seconds on the trading clock (the market's in a replay). With the losing streak's cooldown, the one that ends later holds. Exits, Flatten and cancels are never held. Empty: off.
- **Size after a loss**: After a losing round trip, entries are capped at this many contracts (the position, worst case with open orders, as Max position) until a winning round trip, or the next trade date. Exits are never capped. Empty: off.
- **Ratchet-only stops**: While a position is open, the stops protecting it (any stop on the closing side: a bracket's stop, a reduce-only stop, a plain stop) only move toward profit: dragging one further away, shrinking it below the position, or canceling it is refused ("Ratchet-only stops: stop can only move toward profit"). Cancel All cancels everything else and keeps them. Breakeven, trailing toward profit, Flatten and Reverse always work; to replace a stop, move it toward profit (or place a tighter plain stop first, then cancel the old one). It holds your commands and an agent's or the API's on your behalf; strategies manage their own exits. Turning it off waits for the next session, like every loosening.
- **News blackout**: Around high-importance releases that move the account's product (CPI, the jobs report, FOMC; official schedules bundled with Lines): Warn shows it; Block refuses new entries; Flatten also closes positions in affected products when the window opens. Exits are never blocked. While the calendar can't answer (out of date), Block and Flatten refuse entries.
  The rule fails closed: Warn only warns then, and an exit is any order that only reduces a position.
- **News blackout: minutes before**: The blackout starts this many minutes before the release.
- **News blackout: minutes after**: The blackout ends this many minutes after the release.
- **News blackout: medium releases too**: The blackout also covers PPI, GDP and PCE (charts mark them either way).
- **Prop rules**: Approximations, not a firm's official rules. During a breach rules can be tightened, not loosened, until the session resets.
  A looser preset or override is accepted but applies from the next trade date (always, not only during a breach), so a breach can't be loosened away; a tighter one applies at once.
- **Prop preset**: The preset's rules for this account; the rows below override single values. The account size is fixed.
- **Prop rule values**: The preset's values in force: daily loss, trailing drawdown, max micros, profit target. Override… changes single values.
- **Prop daily loss limit**: Whole dollars per trade date. Empty: the preset's.
- **Prop trailing drawdown**: Whole dollars (the preset's mode stays). Empty: the preset's.
- **Prop max micro contracts**: One standard contract counts as 10. Empty: the preset's.
- **Prop profit target**: Whole dollars; shown in the DOM's rule meters, doesn't restrict orders. Empty: the preset's.
- **Reset paper account**: Flattens and cancels everything on it, then back to its starting balance: today's P&L and prop progress cleared, guardrails and any lockout kept. The old file is kept as a dated .bak. Paper only.
- **Remove paper account**: Takes a paper account out of Lines, once it is flat with no order, trigger, strategy or reset waiting on it (it never flattens by itself), and out of every group it was in. Press twice. Its journal trades stay; its id is never given to another account. The last account can't be removed. Paper only.

## Groups

- **Account groups**: Groups of accounts to act on at once, paper and broker venues' alike; each account keeps its own prop rules, risk limits and guardrails. New group, members (a box per account, with its kind; a member whose broker isn't connected now stays, dimmed, as "name · not connected"), Rename and Delete group (its accounts are untouched). "+ New paper account…" adds one: a name, a starting balance and prop rules (a preset sets the balance to its account size). Groups and accounts are kept in the paper trading file, not in settings.json.
- **Copying** (under a group's members): a **Leader** ("None — group orders only" or a member) makes it a copy group, and **Copy** says how: Fills (a market order after each leader fill, sized from the leader's whole position) or Working orders (the leader's limits and stops rest at each follower). Pause copying / Resume copying for the whole group. Each follower shows its state in words and a glyph (● Copying · 1:2, ! near its ceiling, a paused mark with Paused and why, ○ Not connected), its drift in its own contracts (0, +2 MNQ, −1 NQ, "10/3 MNQ not whole", "unknown": never 0 while a position isn't known) and its newest failure; Match leader (dimmed with a dashed edge and its reason while there is nothing it could do) and, past a consistency ceiling, Resume… (two presses; the first states today's figure: the P&L when the P&L display shows money, its percentage otherwise). Its controls: **Ratio** (1:1, 1:2, 1:5, 1:10, 2:1 or Custom… N:D), **Map** (same product, or micro pairs such as ES → MES), **Ceiling** (Off or a percent, of the profit target or of total profit, Pause or Pause & flatten; needs the account's profit target), **Tiers** (Off or 75 · 50 · 25 %, Custom… CUSHION:N/D; needs its trailing drawdown) and Pause copying for that follower. A paused group or follower still copies exits. Narrow windows drop each state's cause, never the state word.

## Connections

- **Data sources**: Each source connects only when a pane shows one of its symbols. A source's switch applies when Lines restarts; its settings, the next time it connects. Secrets are kept in the system's keychain.
- **Coinbase**: Public crypto prices (BTC/USD, ETH/USD). Connects only while a pane shows one; offline, those panes say so. Applies when Lines next starts.
- **Kraken**: Public crypto prices, spot and perpetuals. Connects only while a pane shows one; offline, those panes say so. Applies when Lines next starts.
- **Databento**: CME futures through your own Databento account, billed by Databento. Off until your API key is set up (DATABENTO_API_KEY, or the OS keychain entry lines-databento); without it Lines makes no Databento requests. Applies when Lines next starts.
  Lines reads the key from, in order: the `DATABENTO_API_KEY` environment variable (one run's override), the OS keychain entry `lines-databento` (where Settings › Connections saves a key entered there), or a file named by `LINES_DATABENTO_KEY_FILE`. The key is never shown, logged or written elsewhere (`crates/lines-databento/README.md`).
- **Databento key**: Whether this run found your Databento API key (DATABENTO_API_KEY, or the OS keychain entry lines-databento; a key added later counts from the next start). The key itself is never shown.

## Plugins

- **Installed plugins**: Settings each installed plugin describes, applied at once.

## Data folder

- **Data folder**: Where the store, recordings, paper accounts, journal, logs and backups live. A new folder is used after restart; moving copies and checks everything, then removes the old copy. Not while a position or order is open.
- **Local store**: Keeps live feeds' trades and best bid/ask per contract in the data folder, for the bars at startup and replays.
- **Store budget**: Beyond it, the oldest trade dates are removed (after lowering it, at the next start).
- **Depth recorded for**: Products whose order book is stored too (large).

## About

- **Version**: Updates are signed and checked before they run; this build updates itself only if it carries the project's update key.
- **Roll back**: Go back to the version the last update replaced, with the settings, workspaces and trading files it had. Waits while anything is trading.
- **Latency HUD**: Feed, paint, order and ack latency in chart headers.
- **Settings and logs folder**: Export diagnostics (palette) bundles the logs with secrets removed.
- **Notices**: Copyright, trademark and license notices: first those a connector (a data source or broker added to this build) requires, with its logos, then Lines' own. A connector that requires its logos on screen also gets a strip at the bottom of every window while Lines shows its data or is connected to it; its Notices link opens this page.
