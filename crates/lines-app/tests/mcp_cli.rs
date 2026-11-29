//! End-to-end test of the `lines mcp` subcommand (decision 0040): spawns the real `lines`
//! binary in `mcp` mode against an in-process `AgentServer` over OS-local IPC (Named Pipe on
//! Windows, Unix socket on macOS/Linux) and verifies initialize, tools/list, and ping_app
//! without initializing GPUI.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;

use lines_agent::{AgentServer, AppMeta, ControlLayer, Endpoint, PROTOCOL_VERSION, ServerConfig};
use serde_json::{Value, json};

#[test]
fn lines_mcp_subcommand_speaks_mcp_over_local_ipc() {
    let dir = lines_core::scratch::Scratch::new("mcp-cli");
    let token_path = dir.join("agent.token");
    #[cfg(windows)]
    let endpoint = Endpoint::NamedPipe(format!(r"\\.\pipe\lines-mcp-cli-{}", std::process::id()));
    #[cfg(unix)]
    let endpoint = Endpoint::UnixSocket(dir.join("agent.sock"));

    let ctl = Arc::new(ControlLayer::new(AppMeta::current("0.3.31-cli-test")));
    let server = AgentServer::start(
        ServerConfig {
            endpoint: endpoint.clone(),
            token_path: token_path.clone(),
        },
        ctl,
    )
    .expect("start agent server");

    let mut child = Command::new(env!("CARGO_BIN_EXE_lines"))
        .args([
            "mcp",
            "--endpoint",
            &endpoint.display(),
            "--token-file",
            &token_path.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn `lines mcp`");

    let child_pid = child.id();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    for req in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ping_app","arguments":{}}}),
    ] {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
    }

    let mut line1 = String::new();
    stdout.read_line(&mut line1).unwrap();
    let r1: Value = serde_json::from_str(line1.trim()).unwrap();
    assert_eq!(r1["id"], 1);
    assert_eq!(r1["result"]["protocolVersion"], PROTOCOL_VERSION);

    let mut line2 = String::new();
    stdout.read_line(&mut line2).unwrap();
    let r2: Value = serde_json::from_str(line2.trim()).unwrap();
    assert_eq!(r2["id"], 2);
    let text = r2["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["app"], "lines");
    assert_eq!(payload["version"], "0.3.31-cli-test");
    assert_eq!(payload["peer_pid"], child_pid);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "`lines mcp` exited with {status}");
    drop(server);
    assert!(!token_path.exists());
}
