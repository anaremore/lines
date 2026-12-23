//! In-app connection approval gate (decision 0040, M1).
//!
//! When [`ConnectionGate::require_approval`] is used (the interactive app default), every new
//! MCP client that passes OS user ACL + 256-bit token authentication must be explicitly
//! approved by the user in-app before any JSON-RPC method is served. Closing the card,
//! pressing Esc, clicking outside, or timing out always denies.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::control::Untrusted;
use crate::ipc::PeerInfo;

/// How long an unattended approval request waits before auto-denying.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// What an approved client may do, in the connection card's words: reading only, or also
/// staging paper orders the user approves one by one (Settings › Agent paper trading, M2).
pub fn access_scope(paper_acting: bool) -> &'static str {
    if paper_acting {
        "Read, and paper orders you approve (M2)"
    } else {
        "Read-only (M1)"
    }
}

/// Snapshot of a pending connection request shown in the in-app approval card. `scope` is
/// what the gate knew when it queued it; the app shows [`access_scope`] as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingConnection {
    pub id: u64,
    pub peer_pid: Option<u32>,
    pub process_name: Option<Untrusted<String>>,
    pub scope: &'static str,
    pub requested_at: Instant,
}

struct Entry {
    info: PendingConnection,
    tx: oneshot::Sender<bool>,
}

/// Outcome of an approval check.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    Denied,
    TimedOut,
}

/// Thread-safe bridge between the background IPC server and the UI approval card.
pub struct ConnectionGate {
    require_approval: bool,
    next_id: AtomicU64,
    active_clients: AtomicUsize,
    queue: Mutex<VecDeque<Entry>>,
}

impl ConnectionGate {
    /// Interactive app policy: every new MCP client requires explicit in-app approval.
    pub fn require_approval() -> Self {
        ConnectionGate {
            require_approval: true,
            next_id: AtomicU64::new(1),
            active_clients: AtomicUsize::new(0),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Headless / automated test policy: clients that pass OS ACL + token are accepted.
    pub fn auto_approve() -> Self {
        ConnectionGate {
            require_approval: false,
            next_id: AtomicU64::new(1),
            active_clients: AtomicUsize::new(0),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub fn requires_approval(&self) -> bool {
        self.require_approval
    }

    /// Number of currently connected, approved MCP clients.
    pub fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::Relaxed)
    }

    pub(crate) fn inc_active(&self) {
        self.active_clients.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn dec_active(&self) {
        self.active_clients.fetch_sub(1, Ordering::Relaxed);
    }

    /// Wait for user approval of `peer` (or return `Approved` immediately if auto-approve).
    pub async fn request(&self, peer: &PeerInfo, timeout: Duration) -> ApprovalOutcome {
        if !self.require_approval {
            return ApprovalOutcome::Approved;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let process_name = peer
            .pid
            .and_then(peer_process_name)
            .map(|n| Untrusted::sanitize(&n, 128));
        let (tx, rx) = oneshot::channel();
        let info = PendingConnection {
            id,
            peer_pid: peer.pid,
            process_name,
            scope: access_scope(false),
            requested_at: Instant::now(),
        };
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(Entry { info, tx });
        }
        // However this wait ends (answered, timed out, or the caller dropped), the card
        // leaves the queue with it.
        let _leave = LeaveQueue::new(&self.queue, id, |e: &Entry| e.info.id);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(true)) => ApprovalOutcome::Approved,
            Ok(Ok(false)) | Ok(Err(_)) => ApprovalOutcome::Denied,
            Err(_) => ApprovalOutcome::TimedOut,
        }
    }

    /// The oldest pending connection request waiting for the user, if any.
    pub fn current_pending(&self) -> Option<PendingConnection> {
        let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.front().map(|e| e.info.clone())
    }

    /// Resolve a pending connection request (`allow = false` denies).
    pub fn decide(&self, id: u64, allow: bool) -> bool {
        let entry = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let pos = q.iter().position(|e| e.info.id == id);
            pos.and_then(|i| q.remove(i))
        };
        if let Some(e) = entry {
            let _ = e.tx.send(allow);
            true
        } else {
            false
        }
    }

    /// Deny every queued request (called when Agent Access is disabled or on shutdown).
    pub fn deny_all_pending(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(e) = q.pop_front() {
            let _ = e.tx.send(false);
        }
    }
}

/// Removes one approval request from its queue when dropped, if it is still there: a request
/// whose waiter is gone (timed out, or its future dropped mid-wait) never stays on the card.
pub(crate) struct LeaveQueue<'a, T> {
    queue: &'a Mutex<VecDeque<T>>,
    id: u64,
    id_of: fn(&T) -> u64,
}

impl<'a, T> LeaveQueue<'a, T> {
    pub(crate) fn new(queue: &'a Mutex<VecDeque<T>>, id: u64, id_of: fn(&T) -> u64) -> Self {
        LeaveQueue { queue, id, id_of }
    }
}

impl<T> Drop for LeaveQueue<'_, T> {
    fn drop(&mut self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|e| (self.id_of)(e) != self.id);
    }
}

/// Best-effort lookup of a local peer's executable name for the approval card.
fn peer_process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    #[cfg(windows)]
    {
        win_process_name(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

#[cfg(windows)]
fn win_process_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    // Safety: OpenProcess / QueryFullProcessImageNameW / CloseHandle use a stack buffer of fixed size.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&full)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gate_approves_and_denies_explicitly() {
        let gate = std::sync::Arc::new(ConnectionGate::require_approval());
        let g1 = std::sync::Arc::clone(&gate);
        let h1 = tokio::spawn(async move {
            g1.request(&PeerInfo { pid: Some(1234) }, Duration::from_secs(5))
                .await
        });
        tokio::task::yield_now().await;
        let pending = gate.current_pending().expect("pending request");
        assert_eq!(pending.peer_pid, Some(1234));
        assert!(gate.decide(pending.id, true));
        assert_eq!(h1.await.unwrap(), ApprovalOutcome::Approved);

        let g2 = std::sync::Arc::clone(&gate);
        let h2 = tokio::spawn(async move {
            g2.request(&PeerInfo { pid: Some(5678) }, Duration::from_secs(5))
                .await
        });
        tokio::task::yield_now().await;
        let pending2 = gate.current_pending().expect("second pending");
        assert!(gate.decide(pending2.id, false));
        assert_eq!(h2.await.unwrap(), ApprovalOutcome::Denied);
    }

    /// A request whose waiter is dropped (its connection closed, the server stopping) leaves
    /// the queue: the card never shows a request nobody waits for.
    #[tokio::test]
    async fn a_dropped_request_leaves_the_queue() {
        let gate = std::sync::Arc::new(ConnectionGate::require_approval());
        let g = std::sync::Arc::clone(&gate);
        let h = tokio::spawn(async move {
            g.request(&PeerInfo { pid: Some(7) }, Duration::from_secs(60))
                .await
        });
        tokio::task::yield_now().await;
        assert!(gate.current_pending().is_some());
        h.abort();
        let _ = h.await;
        assert!(gate.current_pending().is_none());
    }

    #[tokio::test]
    async fn gate_times_out_to_denied() {
        let gate = ConnectionGate::require_approval();
        let res = gate
            .request(&PeerInfo { pid: Some(99) }, Duration::from_millis(30))
            .await;
        assert_eq!(res, ApprovalOutcome::TimedOut);
        assert!(gate.current_pending().is_none());
    }
}
