//! Shared GPUI-free control layer (decision 0040).
//!
//! Both the local MCP server and any future in-app assistant call [`ControlLayer`].
//! In M1 it exposes `ping_app` plus 9 bounded read-only tools over [`ReadProvider`], with
//! every external/user-authored string wrapped in [`Untrusted`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::ipc::PeerInfo;
use crate::protocol::{
    ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, PROTOCOL_VERSION, Request,
    Response,
};
use crate::state::{
    DEFAULT_BARS, DEFAULT_DEPTH_LEVELS, DEFAULT_FILLS, DEFAULT_LOGS, DEFAULT_ORDERS,
    DEFAULT_POSITIONS, MAX_BARS, MAX_DEPTH_LEVELS, MAX_FILLS, MAX_LOGS, MAX_ORDERS, MAX_POSITIONS,
    NullReadProvider, ReadProvider,
};

/// Which surface is calling the control layer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClientKind {
    Mcp,
    InApp,
}

/// Capability scope granted to a connection.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    ReadOnly,
}

/// Static app metadata exposed by `initialize` and `ping_app`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppMeta {
    pub name: String,
    pub version: String,
    pub pid: u32,
}

impl AppMeta {
    pub fn current(version: impl Into<String>) -> Self {
        AppMeta {
            name: "lines".to_owned(),
            version: version.into(),
            pid: std::process::id(),
        }
    }
}

/// One MCP tool definition returned by `tools/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

/// Explicit untrusted-data envelope for any external or user-authored content returned to a
/// model (market text, broker reject messages, journal notes, calendar titles, log lines).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Untrusted<T> {
    pub trust: &'static str,
    pub data: T,
}

impl<T> Untrusted<T> {
    pub const TRUST_LABEL: &'static str = "untrusted_external_data";

    pub fn new(data: T) -> Self {
        Untrusted {
            trust: Self::TRUST_LABEL,
            data,
        }
    }
}

impl Untrusted<String> {
    /// Wrap a string, stripping ASCII control characters (except `\n` and `\t`) and truncating
    /// cleanly on a UTF-8 char boundary to at most `max_bytes`.
    pub fn sanitize(raw: &str, max_bytes: usize) -> Self {
        let mut clean = String::with_capacity(raw.len().min(max_bytes));
        for ch in raw.chars() {
            let keep = !ch.is_control() || ch == '\n' || ch == '\t';
            if !keep {
                continue;
            }
            if clean.len() + ch.len_utf8() > max_bytes {
                break;
            }
            clean.push(ch);
        }
        Untrusted::new(clean)
    }
}

/// The shared agent control layer.
pub struct ControlLayer {
    meta: AppMeta,
    reader: Arc<dyn ReadProvider>,
}

impl ControlLayer {
    pub fn new(meta: AppMeta) -> Self {
        ControlLayer {
            meta,
            reader: Arc::new(NullReadProvider),
        }
    }

    pub fn with_reader(meta: AppMeta, reader: Arc<dyn ReadProvider>) -> Self {
        ControlLayer { meta, reader }
    }

    /// Tools available under `scope`.
    pub fn tools(&self, _scope: Scope) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "ping_app".to_owned(),
                description:
                    "Check connectivity to the running Lines instance (read-only health check)."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_accounts".to_owned(),
                description:
                    "List configured trading accounts (paper, sim, live), balances, PnL, and guardrail status."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_positions".to_owned(),
                description:
                    "List open positions across accounts (optionally filtered by account id, bounded)."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "account": { "type": "string", "description": "Optional account id filter." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_POSITIONS, "default": DEFAULT_POSITIONS }
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_orders".to_owned(),
                description:
                    "List open (and optionally recently finished) orders, bounded."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "account": { "type": "string", "description": "Optional account id filter." },
                        "include_finished": { "type": "boolean", "default": false },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_ORDERS, "default": DEFAULT_ORDERS }
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_fills".to_owned(),
                description: "List recent execution fills, newest first, bounded.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "account": { "type": "string", "description": "Optional account id filter." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_FILLS, "default": DEFAULT_FILLS }
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_quote".to_owned(),
                description:
                    "Get the latest quote (last trade, bid, ask, bounded top-of-book depth) for an active subscribed symbol."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "required": ["symbol"],
                    "properties": {
                        "symbol": { "type": "string", "description": "Product or contract symbol (e.g. ES, NQ, BTC/USD)." },
                        "depth_levels": { "type": "integer", "minimum": 0, "maximum": MAX_DEPTH_LEVELS, "default": DEFAULT_DEPTH_LEVELS }
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_bars".to_owned(),
                description:
                    "Get the newest OHLCV bars for an active subscribed symbol, bounded."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "required": ["symbol"],
                    "properties": {
                        "symbol": { "type": "string", "description": "Product or contract symbol (e.g. ES, NQ, BTC/USD)." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_BARS, "default": DEFAULT_BARS }
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_strategies".to_owned(),
                description:
                    "List registered strategy instances, their armed/paused state, and fault reasons."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_logs".to_owned(),
                description:
                    "Read recent redacted application log lines (wrapped as untrusted external data), bounded."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LOGS, "default": DEFAULT_LOGS },
                        "filter": { "type": "string", "description": "Optional case-insensitive substring filter." }
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "get_workspace_summary".to_owned(),
                description:
                    "Summarize the open workspace (windows, tabs, panes, active symbols and feeds). Excludes credentials and paid level sources."
                        .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        ]
    }

    /// Handle one JSON-RPC 2.0 request. Returns `None` for notifications.
    pub fn handle(
        &self,
        _client: ClientKind,
        scope: Scope,
        peer: &PeerInfo,
        req: Request,
    ) -> Option<Response> {
        if req.jsonrpc != "2.0" {
            return req
                .id
                .map(|id| Response::err(id, ERR_INVALID_REQUEST, "jsonrpc must be \"2.0\""));
        }
        // Notifications have no `id` and must not receive a response.
        let id = req.id?;

        let resp = match req.method.as_str() {
            "initialize" => Response::ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": self.meta.name,
                        "version": self.meta.version
                    }
                }),
            ),
            "ping" => Response::ok(id, json!({})),
            "tools/list" => Response::ok(id, json!({ "tools": self.tools(scope) })),
            "tools/call" => self.call_tool(id, scope, peer, req.params),
            other => Response::err(id, ERR_METHOD_NOT_FOUND, format!("unknown method: {other}")),
        };
        Some(resp)
    }

    fn call_tool(
        &self,
        id: Value,
        _scope: Scope,
        peer: &PeerInfo,
        params: Option<Value>,
    ) -> Response {
        let Some(params) = params.and_then(|v| v.as_object().cloned()) else {
            return Response::err(
                id,
                ERR_INVALID_PARAMS,
                "tools/call params must be an object",
            );
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Response::err(id, ERR_INVALID_PARAMS, "tools/call missing tool name");
        };
        let args = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => {
                return Response::err(
                    id,
                    ERR_INVALID_PARAMS,
                    "tools/call arguments must be an object",
                );
            }
        };

        let result = match name {
            "ping_app" => Ok(json!({
                "app": self.meta.name,
                "version": self.meta.version,
                "pid": self.meta.pid,
                "protocol_version": PROTOCOL_VERSION,
                "peer_pid": peer.pid,
            })),
            "get_accounts" => {
                let accounts = self.reader.accounts();
                Ok(json!({ "accounts": accounts }))
            }
            "get_positions" => {
                let account = opt_str(&args, "account");
                let limit = opt_usize(&args, "limit", DEFAULT_POSITIONS, 1, MAX_POSITIONS);
                let (positions, truncated) = self.reader.positions(account, limit);
                Ok(json!({ "positions": positions, "truncated": truncated }))
            }
            "get_orders" => {
                let account = opt_str(&args, "account");
                let include_finished = args
                    .get("include_finished")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let limit = opt_usize(&args, "limit", DEFAULT_ORDERS, 1, MAX_ORDERS);
                let (orders, truncated) = self.reader.orders(account, include_finished, limit);
                Ok(json!({ "orders": orders, "truncated": truncated }))
            }
            "get_fills" => {
                let account = opt_str(&args, "account");
                let limit = opt_usize(&args, "limit", DEFAULT_FILLS, 1, MAX_FILLS);
                let (fills, truncated) = self.reader.fills(account, limit);
                Ok(json!({ "fills": fills, "truncated": truncated }))
            }
            "get_quote" => match req_str(&args, "symbol") {
                Ok(symbol) => {
                    let depth = opt_usize(
                        &args,
                        "depth_levels",
                        DEFAULT_DEPTH_LEVELS,
                        0,
                        MAX_DEPTH_LEVELS,
                    );
                    match self.reader.quote(symbol, depth) {
                        Some(q) => Ok(json!(q)),
                        None => Ok(json!({
                            "found": false,
                            "symbol": symbol,
                            "message": "no active feed subscription for symbol"
                        })),
                    }
                }
                Err(msg) => Err(msg),
            },
            "get_bars" => match req_str(&args, "symbol") {
                Ok(symbol) => {
                    let limit = opt_usize(&args, "limit", DEFAULT_BARS, 1, MAX_BARS);
                    match self.reader.bars(symbol, limit) {
                        Some(b) => Ok(json!(b)),
                        None => Ok(json!({
                            "found": false,
                            "symbol": symbol,
                            "message": "no active feed subscription for symbol"
                        })),
                    }
                }
                Err(msg) => Err(msg),
            },
            "get_strategies" => {
                let strategies = self.reader.strategies();
                Ok(json!({ "strategies": strategies }))
            }
            "get_logs" => {
                let limit = opt_usize(&args, "limit", DEFAULT_LOGS, 1, MAX_LOGS);
                let filter = opt_str(&args, "filter");
                let lines = self.reader.logs(limit, filter);
                Ok(json!({ "lines": lines, "count": lines.len() }))
            }
            "get_workspace_summary" => {
                let summary = self.reader.workspace_summary();
                Ok(json!(summary))
            }
            unknown => {
                return Response::err(id, ERR_INVALID_PARAMS, format!("unknown tool: {unknown}"));
            }
        };

        match result {
            Ok(payload) => tool_ok(id, &payload),
            Err(msg) => Response::err(id, ERR_INVALID_PARAMS, msg),
        }
    }
}

fn tool_ok(id: Value, payload: &Value) -> Response {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    Response::ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
    )
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    opt_str(args, key).ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn opt_usize(
    args: &Map<String, Value>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(max).clamp(min, max))
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        AccountSummary, BarItem, BarsSnapshot, BookLevel, FillSummary, OrderSummary, PaneSummary,
        PositionSummary, QuoteSnapshot, StrategySummary, WorkspaceSummary,
    };

    struct MockReader;

    impl ReadProvider for MockReader {
        fn accounts(&self) -> Vec<AccountSummary> {
            vec![AccountSummary {
                id: "paper".into(),
                name: Untrusted::sanitize("Paper 1", 64),
                badge: "PAPER".into(),
                paper: true,
                read_only_reason: None,
                balance: Some("50000.00".into()),
                realised_pnl: Some("125.00".into()),
                unrealised_pnl: Some("-25.00".into()),
                equity: Some("50100.00".into()),
                open_orders: 1,
                unresolved_orders: 0,
                strategies_armed: 0,
                guard_tripped: None,
            }]
        }
        fn positions(&self, _account: Option<&str>, limit: usize) -> (Vec<PositionSummary>, bool) {
            let mut out = vec![PositionSummary {
                account: "paper".into(),
                contract: "ESZ26".into(),
                qty: "2".into(),
                avg_price: Some("6000.25".into()),
                unrealised_pnl: Some("-25.00".into()),
                realised_pnl: "125.00".into(),
                mark_price: Some("6000.00".into()),
            }];
            let trunc = out.len() > limit;
            out.truncate(limit);
            (out, trunc)
        }
        fn orders(
            &self,
            _account: Option<&str>,
            _include_finished: bool,
            limit: usize,
        ) -> (Vec<OrderSummary>, bool) {
            let mut out = vec![OrderSummary {
                id: 7,
                account: "paper".into(),
                contract: "ESZ26".into(),
                side: "buy".into(),
                kind: "limit".into(),
                qty: "1".into(),
                filled: "0".into(),
                remaining: "1".into(),
                price: Some("5995.00".into()),
                stop_price: None,
                state: "working".into(),
                unresolved: false,
                origin: "manual".into(),
                reject_reason: None,
            }];
            let trunc = out.len() > limit;
            out.truncate(limit);
            (out, trunc)
        }
        fn fills(&self, _account: Option<&str>, limit: usize) -> (Vec<FillSummary>, bool) {
            let mut out = vec![FillSummary {
                order_id: 5,
                account: "paper".into(),
                contract: "ESZ26".into(),
                side: "buy".into(),
                qty: "1".into(),
                price: "6000.25".into(),
                fee: "2.10".into(),
                time_ms: 1_700_000_000_000,
                origin: "manual".into(),
            }];
            let trunc = out.len() > limit;
            out.truncate(limit);
            (out, trunc)
        }
        fn quote(&self, symbol: &str, depth_levels: usize) -> Option<QuoteSnapshot> {
            if symbol.eq_ignore_ascii_case("ES") {
                Some(QuoteSnapshot {
                    symbol: "ES".into(),
                    contract: Some("ESZ26".into()),
                    provider: "mock".into(),
                    status: "live".into(),
                    last_trade: Some("6000.00".into()),
                    bid: Some("5999.75".into()),
                    ask: Some("6000.00".into()),
                    market_time_ms: Some(1_700_000_000_000),
                    stale_secs: Some(0),
                    bids: vec![BookLevel {
                        price: "5999.75".into(),
                        qty: "12".into(),
                    }]
                    .into_iter()
                    .take(depth_levels)
                    .collect(),
                    asks: vec![BookLevel {
                        price: "6000.00".into(),
                        qty: "15".into(),
                    }]
                    .into_iter()
                    .take(depth_levels)
                    .collect(),
                })
            } else {
                None
            }
        }
        fn bars(&self, symbol: &str, limit: usize) -> Option<BarsSnapshot> {
            if symbol.eq_ignore_ascii_case("ES") {
                Some(BarsSnapshot {
                    symbol: "ES".into(),
                    contract: Some("ESZ26".into()),
                    provider: "mock".into(),
                    period_ms: 60_000,
                    total_available: 1,
                    truncated: false,
                    bars: vec![BarItem {
                        time_ms: 1_700_000_000_000,
                        open: "5999.00".into(),
                        high: "6001.00".into(),
                        low: "5998.50".into(),
                        close: "6000.00".into(),
                        volume: "420".into(),
                    }]
                    .into_iter()
                    .take(limit)
                    .collect(),
                })
            } else {
                None
            }
        }
        fn strategies(&self) -> Vec<StrategySummary> {
            vec![StrategySummary {
                id: 1,
                label: Untrusted::sanitize("Demo Strat", 64),
                strategy: "demo".into(),
                version: "1.0".into(),
                account: "paper".into(),
                contract: "ESZ26".into(),
                state: "disarmed".into(),
                reason: None,
                fault: None,
                rolled: false,
                decisions_count: 3,
            }]
        }
        fn logs(&self, limit: usize, _filter: Option<&str>) -> Vec<Untrusted<String>> {
            vec![Untrusted::sanitize("INFO lines_app: started", 256)]
                .into_iter()
                .take(limit)
                .collect()
        }
        fn workspace_summary(&self) -> WorkspaceSummary {
            WorkspaceSummary {
                workspace_name: Some(Untrusted::sanitize("Main", 64)),
                window_count: 1,
                tab_count: 1,
                pane_count: 1,
                panes: vec![PaneSummary {
                    kind: "chart".into(),
                    symbol: Some("ES".into()),
                    source: Some("mock".into()),
                    link_group: Some(1),
                    active: true,
                }],
                active_feeds: vec!["ES (mock)".into()],
            }
        }
    }

    fn call(ctl: &ControlLayer, name: &str, args: Value) -> Value {
        let resp = ctl
            .handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &PeerInfo { pid: Some(99) },
                Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: "tools/call".into(),
                    params: Some(json!({ "name": name, "arguments": args })),
                },
            )
            .unwrap();
        assert!(resp.error.is_none(), "tool {name} failed: {:?}", resp.error);
        let text = resp.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn untrusted_strips_control_chars_and_truncates_utf8_safely() {
        let u = Untrusted::sanitize("hello\x00\x07\nworld—ééé", 15);
        assert_eq!(u.trust, "untrusted_external_data");
        assert!(u.data.len() <= 15);
        assert!(!u.data.contains('\x00'));
        assert!(u.data.starts_with("hello\nworld"));
    }

    #[test]
    fn initialize_tools_list_and_ping_app_work() {
        let ctl = ControlLayer::new(AppMeta {
            name: "lines".into(),
            version: "0.3.31".into(),
            pid: 42,
        });
        let peer = PeerInfo { pid: Some(99) };

        let init = ctl
            .handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &peer,
                Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: "initialize".into(),
                    params: Some(json!({})),
                },
            )
            .unwrap();
        assert_eq!(init.result.unwrap()["protocolVersion"], PROTOCOL_VERSION);

        // Notification returns None.
        assert!(
            ctl.handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &peer,
                Request {
                    jsonrpc: "2.0".into(),
                    id: None,
                    method: "notifications/initialized".into(),
                    params: None,
                },
            )
            .is_none()
        );

        let list = ctl
            .handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &peer,
                Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(2)),
                    method: "tools/list".into(),
                    params: None,
                },
            )
            .unwrap();
        let tools = list.result.unwrap()["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 10);
        assert_eq!(tools[0]["name"], "ping_app");

        let payload = call(&ctl, "ping_app", json!({}));
        assert_eq!(payload["app"], "lines");
        assert_eq!(payload["pid"], 42);
        assert_eq!(payload["peer_pid"], 99);
    }

    #[test]
    fn all_nine_m1_read_tools_return_bounded_enveloped_json() {
        let ctl = ControlLayer::with_reader(
            AppMeta {
                name: "lines".into(),
                version: "0.3.31".into(),
                pid: 42,
            },
            Arc::new(MockReader),
        );

        let accounts = call(&ctl, "get_accounts", json!({}));
        assert_eq!(accounts["accounts"][0]["id"], "paper");
        assert_eq!(
            accounts["accounts"][0]["name"]["trust"],
            Untrusted::<String>::TRUST_LABEL
        );

        let positions = call(&ctl, "get_positions", json!({ "limit": 10 }));
        assert_eq!(positions["positions"][0]["contract"], "ESZ26");

        let orders = call(&ctl, "get_orders", json!({ "include_finished": true }));
        assert_eq!(orders["orders"][0]["id"], 7);

        let fills = call(&ctl, "get_fills", json!({}));
        assert_eq!(fills["fills"][0]["order_id"], 5);

        let quote = call(
            &ctl,
            "get_quote",
            json!({ "symbol": "ES", "depth_levels": 1 }),
        );
        assert_eq!(quote["last_trade"], "6000.00");
        assert_eq!(quote["bids"].as_array().unwrap().len(), 1);

        let bars = call(&ctl, "get_bars", json!({ "symbol": "ES", "limit": 5 }));
        assert_eq!(bars["bars"][0]["close"], "6000.00");

        let strats = call(&ctl, "get_strategies", json!({}));
        assert_eq!(
            strats["strategies"][0]["label"]["trust"],
            "untrusted_external_data"
        );

        let logs = call(&ctl, "get_logs", json!({ "limit": 5 }));
        assert_eq!(logs["lines"][0]["trust"], "untrusted_external_data");

        let ws = call(&ctl, "get_workspace_summary", json!({}));
        assert_eq!(ws["workspace_name"]["trust"], "untrusted_external_data");
        assert_eq!(ws["pane_count"], 1);
    }
}
