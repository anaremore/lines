//! Shared GPUI-free control layer (decision 0040).
//!
//! Both the local MCP server and any future in-app assistant call [`ControlLayer`].
//! In M0 it exposes one read-only smoke tool (`ping_app`) and the [`Untrusted`] envelope
//! wrapper; M1 adds the full read-only tool set and M2 adds paper/sim acting behind UI
//! approvals and `TradingCore` hard limits.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ipc::PeerInfo;
use crate::protocol::{
    ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, PROTOCOL_VERSION, Request,
    Response,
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
}

impl ControlLayer {
    pub fn new(meta: AppMeta) -> Self {
        ControlLayer { meta }
    }

    /// Tools available under `scope`.
    pub fn tools(&self, _scope: Scope) -> Vec<ToolDef> {
        vec![ToolDef {
            name: "ping_app".to_owned(),
            description:
                "Check connectivity to the running Lines instance (read-only M0 health check)."
                    .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }]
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
        match name {
            "ping_app" => {
                let payload = json!({
                    "app": self.meta.name,
                    "version": self.meta.version,
                    "pid": self.meta.pid,
                    "protocol_version": PROTOCOL_VERSION,
                    "peer_pid": peer.pid,
                });
                let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
                Response::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    }),
                )
            }
            unknown => Response::err(id, ERR_INVALID_PARAMS, format!("unknown tool: {unknown}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "ping_app");

        let call = ctl
            .handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &peer,
                Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(3)),
                    method: "tools/call".into(),
                    params: Some(json!({ "name": "ping_app", "arguments": {} })),
                },
            )
            .unwrap();
        let text = call.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["app"], "lines");
        assert_eq!(parsed["pid"], 42);
        assert_eq!(parsed["peer_pid"], 99);
    }
}
