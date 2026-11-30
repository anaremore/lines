//! Quitting: what must finish before the process exits.
//!
//! A connector (decision 0020) may hold a session outside any feed, e.g. a broker's order
//! connection: it registers [`on_quit`] work (log out, close cleanly). When the app quits,
//! [`quit`] stops every running feed ([`FeedRegistry::stop_all`]: each ends its connection the
//! way it does on any stop) and runs every registered hook, all at once, and waits for them up
//! to a bounded time. Nothing here depends on GPUI; nothing waits unbounded.

use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::registry::FeedRegistry;

/// How long quitting waits, at most, for feeds and hooks to finish.
pub const QUIT_BUDGET: Duration = Duration::from_secs(3);

type Hook = Box<dyn FnOnce() + Send>;

static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// Run `hook` once when the app quits (on its own thread, beside the others). It must finish
/// promptly: quitting waits at most [`QUIT_BUDGET`] for everything.
pub fn on_quit(hook: impl FnOnce() + Send + 'static) {
    HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Box::new(hook));
}

/// Run every registered hook (each once, on its own thread) and wait up to `budget` for all.
/// Returns whether all finished in time.
pub fn run_quit_hooks(budget: Duration) -> bool {
    let hooks = std::mem::take(&mut *HOOKS.lock().unwrap_or_else(|e| e.into_inner()));
    let deadline = Instant::now() + budget;
    let (tx, rx) = mpsc::channel::<()>();
    let mut running = 0;
    for hook in hooks {
        let tx = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("lines-quit-hook".into())
            .spawn(move || {
                hook();
                let _ = tx.send(());
            });
        match spawned {
            Ok(_) => running += 1,
            Err(e) => tracing::warn!("couldn't run a quit hook: {e}"),
        }
    }
    drop(tx);
    for _ in 0..running {
        let left = deadline.saturating_duration_since(Instant::now());
        if rx.recv_timeout(left).is_err() {
            tracing::warn!("quitting before every connector finished (waited {budget:?})");
            return false;
        }
    }
    true
}

/// The app is quitting: stop every running feed of `feeds` and run the quit hooks, at the same
/// time, waiting up to `budget` in all. Returns whether everything finished in time.
pub fn quit(feeds: Option<&FeedRegistry>, budget: Duration) -> bool {
    let hooks = std::thread::Builder::new()
        .name("lines-quit".into())
        .spawn(move || run_quit_hooks(budget));
    let feeds_done = feeds.is_none_or(|f| f.stop_all(budget));
    let hooks_done = match hooks {
        Ok(h) => h.join().unwrap_or(false),
        Err(e) => {
            tracing::warn!("couldn't run the quit hooks: {e}");
            false
        }
    };
    feeds_done && hooks_done
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // One test owns the process-wide hook list (tests run in parallel).
    #[test]
    fn hooks_run_once_together_and_quitting_never_waits_past_the_budget() {
        let ran = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let r = ran.clone();
            on_quit(move || {
                r.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert!(quit(None, Duration::from_secs(30)));
        assert_eq!(ran.load(Ordering::SeqCst), 3);
        // Each runs once: a second quit has nothing to run.
        assert!(run_quit_hooks(Duration::from_secs(1)));
        assert_eq!(ran.load(Ordering::SeqCst), 3);

        // A hook that doesn't finish: quitting stops waiting at the budget.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        on_quit(move || {
            let _ = release_rx.recv();
        });
        assert!(!run_quit_hooks(Duration::from_millis(50)));
        let _ = release_tx.send(());
    }
}
