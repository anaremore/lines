//! In-app local IPC server running on its own dedicated Tokio runtime thread (decision 0001).

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use tokio::io::BufReader;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::approval::{APPROVAL_TIMEOUT, ApprovalOutcome, ConnectionGate};
use crate::control::{ClientKind, ControlLayer, Scope};
use crate::ipc::{Endpoint, Listener, PeerInfo, ServerStream, TokenFile};
use crate::protocol::{
    ERR_PARSE, HandshakeRequest, HandshakeResponse, MAX_FRAME_BYTES, Request, Response,
    eq_const_time, read_frame, write_frame,
};

/// Configuration for starting [`AgentServer`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub endpoint: Endpoint,
    pub token_path: PathBuf,
}

/// Running local IPC agent server. Dropping it stops the listener, disconnects active clients,
/// joins the thread, and removes the session token file (and Unix socket).
pub struct AgentServer {
    endpoint: Endpoint,
    token_path: PathBuf,
    gate: Arc<ConnectionGate>,
    shutdown: Option<watch::Sender<bool>>,
    thread: Option<JoinHandle<()>>,
}

impl AgentServer {
    /// Start the agent IPC listener with auto-approval (used by headless/CLI tests).
    pub fn start(cfg: ServerConfig, control: Arc<ControlLayer>) -> Result<Self> {
        Self::start_with_gate(cfg, control, Arc::new(ConnectionGate::auto_approve()))
    }

    /// Start the agent IPC listener using an explicit [`ConnectionGate`] (the interactive app
    /// passes [`ConnectionGate::require_approval`]).
    pub fn start_with_gate(
        cfg: ServerConfig,
        control: Arc<ControlLayer>,
        gate: Arc<ConnectionGate>,
    ) -> Result<Self> {
        let endpoint = cfg.endpoint.clone();
        let token_path = cfg.token_path.clone();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        let ep_for_thread = endpoint.clone();
        let token_path_for_thread = token_path.clone();
        let gate_for_thread = gate.clone();
        let thread = std::thread::Builder::new()
            .name("lines-agent".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                };
                rt.block_on(async move {
                    // Bind first: a second instance (or any run that loses the endpoint)
                    // must fail here, before it touches the token file the running
                    // instance's clients read. Writing the token after a failed bind would
                    // replace that file, and dropping it would delete it. The cost: a client
                    // in the moment between bind and write reads no token (or a crashed run's
                    // stale one) and is refused; it connects on a retry.
                    let mut listener = match Listener::bind(&ep_for_thread) {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let token_file = match TokenFile::create(token_path_for_thread) {
                        Ok(t) => {
                            let _ = ready_tx.send(Ok(()));
                            t
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    info!(endpoint = %ep_for_thread.display(), "agent IPC listener started");
                    let expected_token: Arc<str> = Arc::from(token_file.token());
                    loop {
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    info!("agent IPC listener shutting down");
                                    break;
                                }
                            }
                            accepted = listener.accept() => {
                                match accepted {
                                    Ok((stream, peer)) => {
                                        let ctl = control.clone();
                                        let tok = expected_token.clone();
                                        let g = gate_for_thread.clone();
                                        let conn_shutdown = shutdown_rx.clone();
                                        tokio::spawn(async move {
                                            if let Err(e) = serve_connection(stream, peer, &tok, ctl, g, conn_shutdown).await {
                                                debug!(error = %e, "agent IPC connection closed");
                                            }
                                        });
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "agent IPC accept failed");
                                    }
                                }
                            }
                        }
                    }
                    gate_for_thread.deny_all_pending();
                    drop(listener);
                    drop(token_file);
                });
            })
            .context("spawn lines-agent thread")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(AgentServer {
                endpoint,
                token_path,
                gate,
                shutdown: Some(shutdown_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                anyhow::bail!("lines-agent thread exited before binding");
            }
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn token_path(&self) -> &PathBuf {
        &self.token_path
    }

    pub fn gate(&self) -> &Arc<ConnectionGate> {
        &self.gate
    }
}

impl Drop for AgentServer {
    fn drop(&mut self) {
        self.gate.deny_all_pending();
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

struct ActiveGuard(Arc<ConnectionGate>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.dec_active();
    }
}

async fn serve_connection(
    stream: ServerStream,
    peer: PeerInfo,
    expected_token: &str,
    control: Arc<ControlLayer>,
    gate: Arc<ConnectionGate>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    // First frame must be the internal token handshake.
    let Some(first) = read_frame(&mut reader, MAX_FRAME_BYTES).await? else {
        return Ok(());
    };
    let hs: HandshakeRequest = match serde_json::from_str(&first) {
        Ok(h) => h,
        Err(_) => {
            let _ = write_frame(
                &mut write_half,
                &HandshakeResponse {
                    ok: false,
                    error: Some("invalid handshake".into()),
                },
            )
            .await;
            return Ok(());
        }
    };
    if !eq_const_time(hs.token.as_bytes(), expected_token.as_bytes()) {
        warn!(peer_pid = ?peer.pid, client = %hs.client, "agent IPC rejected bad session token");
        let _ = write_frame(
            &mut write_half,
            &HandshakeResponse {
                ok: false,
                error: Some("unauthorized".into()),
            },
        )
        .await;
        return Ok(());
    }

    // In-app connection approval gate (decision 0040, M1).
    match gate.request(&peer, APPROVAL_TIMEOUT).await {
        ApprovalOutcome::Approved => {}
        ApprovalOutcome::Denied => {
            info!(peer_pid = ?peer.pid, client = %hs.client, "agent IPC connection denied by user");
            let _ = write_frame(
                &mut write_half,
                &HandshakeResponse {
                    ok: false,
                    error: Some("connection denied in Lines".into()),
                },
            )
            .await;
            return Ok(());
        }
        ApprovalOutcome::TimedOut => {
            info!(peer_pid = ?peer.pid, client = %hs.client, "agent IPC connection approval timed out");
            let _ = write_frame(
                &mut write_half,
                &HandshakeResponse {
                    ok: false,
                    error: Some("connection approval timed out".into()),
                },
            )
            .await;
            return Ok(());
        }
    }

    write_frame(
        &mut write_half,
        &HandshakeResponse {
            ok: true,
            error: None,
        },
    )
    .await?;
    gate.inc_active();
    let _active = ActiveGuard(gate);
    info!(peer_pid = ?peer.pid, client = %hs.client, "agent IPC peer authenticated");

    // Authenticated JSON-RPC 2.0 loop.
    loop {
        let maybe_line = tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
            res = read_frame(&mut reader, MAX_FRAME_BYTES) => res?,
        };
        let Some(line) = maybe_line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let err = Response::err(
                    serde_json::Value::Null,
                    ERR_PARSE,
                    format!("parse error: {e}"),
                );
                write_frame(&mut write_half, &err).await?;
                continue;
            }
        };
        if let Some(resp) = control
            .handle_async(ClientKind::Mcp, Scope::ReadOnly, &peer, req)
            .await
        {
            write_frame(&mut write_half, &resp).await?;
        }
    }
    Ok(())
}
