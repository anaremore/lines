//! Stdio ↔ local-IPC proxy for the `lines mcp` subcommand (decision 0040).
//!
//! Runs without GPUI, connects to the running `lines` instance over OS-local IPC, authenticates
//! with the per-run session token, and forwards newline-delimited JSON-RPC 2.0 frames between
//! stdin/stdout and the IPC stream.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::ipc::{Endpoint, connect, read_token};
use crate::protocol::{
    HandshakeRequest, HandshakeResponse, MAX_FRAME_BYTES, read_frame, write_frame,
};

/// Configuration for [`run_stdio_bridge`].
#[derive(Clone, Debug)]
pub struct BridgeConfig {
    pub endpoint: Endpoint,
    pub token_path: PathBuf,
}

/// Run the blocking stdio MCP bridge (builds a single-thread Tokio runtime, exits cleanly on EOF).
pub fn run_stdio_bridge(cfg: BridgeConfig) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create tokio runtime for lines mcp")?;
    rt.block_on(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        let mut stdout = tokio::io::stdout();
        run_bridge_io(&cfg, &mut stdin, &mut stdout).await
    })
}

/// Async bridge core over arbitrary streams (also used by end-to-end tests).
pub async fn run_bridge_io<R, W>(cfg: &BridgeConfig, input: &mut R, output: &mut W) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let token = read_token(&cfg.token_path)?;
    let stream = connect(&cfg.endpoint).await?;
    let (ipc_read, mut ipc_write) = tokio::io::split(stream);
    let mut ipc_reader = BufReader::new(ipc_read);

    // Authenticate with the running app's per-run token.
    write_frame(
        &mut ipc_write,
        &HandshakeRequest {
            token,
            client: "lines-mcp".to_owned(),
        },
    )
    .await?;
    let Some(hs_line) = read_frame(&mut ipc_reader, MAX_FRAME_BYTES).await? else {
        bail!("agent IPC closed during handshake");
    };
    let hs: HandshakeResponse =
        serde_json::from_str(&hs_line).context("decode handshake response")?;
    if !hs.ok {
        bail!(
            "agent IPC refused connection: {}",
            hs.error.unwrap_or_else(|| "unauthorized".into())
        );
    }

    // Forward frames bidirectionally. When stdin reaches EOF (e.g. piped batch input), keep
    // reading from the IPC stream until all in-flight request responses have been flushed.
    let mut stdin_closed = false;
    let mut in_flight: usize = 0;
    loop {
        if stdin_closed {
            if in_flight == 0 {
                break;
            }
            let next = tokio::time::timeout(
                std::time::Duration::from_secs(70),
                read_frame(&mut ipc_reader, MAX_FRAME_BYTES),
            )
            .await;
            match next {
                Ok(Ok(Some(line))) => {
                    let mut bytes = line.into_bytes();
                    bytes.push(b'\n');
                    output.write_all(&bytes).await.context("write to stdout")?;
                    output.flush().await.context("flush stdout")?;
                    in_flight = in_flight.saturating_sub(1);
                }
                Ok(Ok(None)) | Err(_) => break,
                Ok(Err(e)) => return Err(e),
            }
            continue;
        }
        tokio::select! {
            in_res = read_frame(input, MAX_FRAME_BYTES) => {
                match in_res? {
                    Some(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        if expects_response(&line) {
                            in_flight += 1;
                        }
                        let mut bytes = line.into_bytes();
                        bytes.push(b'\n');
                        ipc_write.write_all(&bytes).await.context("forward to agent IPC")?;
                        ipc_write.flush().await.context("flush agent IPC")?;
                    }
                    None => {
                        stdin_closed = true;
                    }
                }
            }
            out_res = read_frame(&mut ipc_reader, MAX_FRAME_BYTES) => {
                match out_res? {
                    Some(line) => {
                        let mut bytes = line.into_bytes();
                        bytes.push(b'\n');
                        output.write_all(&bytes).await.context("write to stdout")?;
                        output.flush().await.context("flush stdout")?;
                        in_flight = in_flight.saturating_sub(1);
                    }
                    None => break,
                }
            }
        }
    }
    Ok(())
}

/// Whether a JSON-RPC 2.0 input line expects a response frame from the server.
/// Notifications (`{"jsonrpc":"2.0","method":...}` with no `"id"` key) expect none;
/// requests with an `"id"` and malformed JSON (which returns `ERR_PARSE`) expect one.
fn expects_response(line: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(serde_json::Value::Object(map)) => map.contains_key("id"),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tokio::io::{AsyncWriteExt, BufReader};

    use super::*;
    use crate::control::{AppMeta, ControlLayer};
    use crate::ipc::{Endpoint, TokenFile};
    use crate::protocol::PROTOCOL_VERSION;
    use crate::server::{AgentServer, ServerConfig};

    fn test_paths(tag: &str) -> (Endpoint, PathBuf, lines_core::scratch::Scratch) {
        let dir = lines_core::scratch::Scratch::new(&format!("agent-{tag}"));
        let token_path = dir.join("agent.token");
        #[cfg(windows)]
        let endpoint = Endpoint::NamedPipe(format!(
            r"\\.\pipe\lines-agent-test-{tag}-{}",
            std::process::id()
        ));
        #[cfg(unix)]
        let endpoint = Endpoint::UnixSocket(dir.join("agent.sock"));
        (endpoint, token_path, dir)
    }

    #[tokio::test]
    async fn end_to_end_ipc_rejects_bad_token_and_serves_ping_app() {
        let (endpoint, token_path, dir) = test_paths("e2e");
        let ctl = Arc::new(ControlLayer::new(AppMeta::current("0.3.31-test")));
        let server = AgentServer::start(
            ServerConfig {
                endpoint: endpoint.clone(),
                token_path: token_path.clone(),
            },
            ctl,
        )
        .expect("start agent server");

        // 1. Bad token must be rejected.
        let bad_token_path = dir.join("bad.token");
        let bad = TokenFile::create(bad_token_path.clone()).unwrap();
        let mut empty_in = BufReader::new(&b""[..]);
        let mut sink_out = Vec::<u8>::new();
        let err = run_bridge_io(
            &BridgeConfig {
                endpoint: endpoint.clone(),
                token_path: bad.path().to_path_buf(),
            },
            &mut empty_in,
            &mut sink_out,
        )
        .await
        .expect_err("bad token must fail");
        assert!(err.to_string().contains("unauthorized"), "{err}");
        drop(bad);

        // 2. Good token completes initialize -> tools/list -> tools/call(ping_app) over real IPC.
        let (mut client_in_w, client_in_r) = tokio::io::duplex(4096);
        let (client_out_w, client_out_r) = tokio::io::duplex(4096);
        let bridge_cfg = BridgeConfig {
            endpoint: endpoint.clone(),
            token_path: token_path.clone(),
        };
        let bridge_task = tokio::spawn(async move {
            let mut r = BufReader::new(client_in_r);
            let mut w = client_out_w;
            run_bridge_io(&bridge_cfg, &mut r, &mut w).await
        });

        let mut out_reader = BufReader::new(client_out_r);
        for req in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ping_app","arguments":{}}}),
        ] {
            let mut line = serde_json::to_vec(&req).unwrap();
            line.push(b'\n');
            client_in_w.write_all(&line).await.unwrap();
            client_in_w.flush().await.unwrap();
        }
        // Read the 3 responses (notification gets none).
        let r1: Value = serde_json::from_str(
            &read_frame(&mut out_reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r1["result"]["protocolVersion"], PROTOCOL_VERSION);

        let r2: Value = serde_json::from_str(
            &read_frame(&mut out_reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["tools"][0]["name"], "ping_app");

        let r3: Value = serde_json::from_str(
            &read_frame(&mut out_reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(r3["id"], 3);
        let text = r3["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["app"], "lines");
        assert_eq!(payload["version"], "0.3.31-test");
        assert_eq!(payload["pid"], std::process::id());
        assert_eq!(payload["peer_pid"], std::process::id());

        drop(client_in_w);
        bridge_task.await.unwrap().unwrap();
        drop(server);
        assert!(
            !token_path.exists(),
            "session token file must be deleted on server drop"
        );
    }

    /// A second server on a taken endpoint (a second instance, a replay window) fails without
    /// touching the running server's token file, so its clients keep connecting.
    #[test]
    fn second_server_leaves_the_running_token_alone() {
        let (endpoint, token_path, _dir) = test_paths("second");
        let cfg = || ServerConfig {
            endpoint: endpoint.clone(),
            token_path: token_path.clone(),
        };
        let ctl = || Arc::new(ControlLayer::new(AppMeta::current("0.3.31-test")));
        let first = AgentServer::start(cfg(), ctl()).expect("start the first server");
        let token = std::fs::read_to_string(&token_path).unwrap();
        assert!(AgentServer::start(cfg(), ctl()).is_err());
        assert_eq!(
            std::fs::read_to_string(&token_path).ok().as_deref(),
            Some(token.as_str()),
            "the running server's token was replaced or deleted"
        );
        drop(first);
        assert!(!token_path.exists());
    }
}
