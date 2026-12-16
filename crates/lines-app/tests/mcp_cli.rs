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

#[test]
fn lines_mcp_respects_in_app_approval_gate_allow_and_deny() {
    let dir = lines_core::scratch::Scratch::new("mcp-cli-gate");
    let token_path = dir.join("agent.token");
    #[cfg(windows)]
    let endpoint = Endpoint::NamedPipe(format!(
        r"\\.\pipe\lines-mcp-cli-gate-{}",
        std::process::id()
    ));
    #[cfg(unix)]
    let endpoint = Endpoint::UnixSocket(dir.join("agent.sock"));

    let ctl = Arc::new(ControlLayer::new(AppMeta::current("0.3.31-gate-test")));
    let gate = Arc::new(lines_agent::ConnectionGate::require_approval());
    let server = AgentServer::start_with_gate(
        ServerConfig {
            endpoint: endpoint.clone(),
            token_path: token_path.clone(),
        },
        ctl,
        gate.clone(),
    )
    .expect("start gated agent server");

    // 1. Spawn `lines mcp` and DENY via the gate -> must exit non-zero without serving tools.
    let mut denied_child = Command::new(env!("CARGO_BIN_EXE_lines"))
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
        .expect("spawn denied `lines mcp`");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let req = loop {
        if let Some(p) = gate.current_pending() {
            break p;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for pending approval"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!(req.peer_pid, Some(denied_child.id()));
    assert!(gate.decide(req.id, false));
    let denied_status = denied_child.wait().unwrap();
    assert!(
        !denied_status.success(),
        "denied `lines mcp` must exit non-zero"
    );

    // 2. Spawn `lines mcp` and ALLOW via the gate -> tools/list returns all 10 M1 tools.
    let mut ok_child = Command::new(env!("CARGO_BIN_EXE_lines"))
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
        .expect("spawn approved `lines mcp`");

    let mut stdin = ok_child.stdin.take().unwrap();
    let mut stdout = BufReader::new(ok_child.stdout.take().unwrap());

    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let req2 = loop {
        if let Some(p) = gate.current_pending() {
            break p;
        }
        assert!(
            std::time::Instant::now() < deadline2,
            "timed out waiting for second approval"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(gate.decide(req2.id, true));

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let resp: Value = serde_json::from_str(line.trim()).unwrap();
    let tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools.len(),
        13,
        "expected 13 M1 tools (ping_app + 9 read-only + 2 journal + chart indicators)"
    );

    drop(stdin);
    let ok_status = ok_child.wait().unwrap();
    assert!(ok_status.success());
    drop(server);
}

#[test]
fn lines_mcp_drains_all_piped_responses_after_immediate_stdin_eof() {
    let dir = lines_core::scratch::Scratch::new("mcp-cli-pipe");
    let token_path = dir.join("agent.token");
    #[cfg(windows)]
    let endpoint = Endpoint::NamedPipe(format!(
        r"\\.\pipe\lines-mcp-cli-pipe-{}",
        std::process::id()
    ));
    #[cfg(unix)]
    let endpoint = Endpoint::UnixSocket(dir.join("agent.sock"));

    let ctl = Arc::new(ControlLayer::new(AppMeta::current("0.3.31-pipe-test")));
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

    {
        // Write all 6 lines and close stdin immediately (same as piping in PowerShell/bash).
        let mut stdin = child.stdin.take().unwrap();
        for req in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_workspace_summary","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_accounts","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_quote","arguments":{"symbol":"ES"}}}),
        ] {
            writeln!(stdin, "{req}").unwrap();
        }
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "`lines mcp` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let ids: Vec<i64> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            v["id"].as_i64().unwrap()
        })
        .collect();
    assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    drop(server);
}
