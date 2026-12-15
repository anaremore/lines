//! [`VoiceWorker`]: one dedicated thread that loads a speech engine and runs every transcription,
//! so the UI thread never waits on a model load or an inference.
//!
//! Each request gets a monotonic id. [`VoiceWorker::cancel`] cancels every request made so far: a
//! queued one is skipped, a running one has its result replaced by [`VoiceError::Cancelled`].
//! Requests made after the cancel are untouched. Dropping the worker cancels everything and
//! closes its queue, so the thread answers what is left with [`VoiceError::Cancelled`] and exits.
//! A panic in the engine is caught and answered as an error; the engine is not used again.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use zeroize::Zeroizing;

use super::VoiceEngine;
use crate::{VoiceError, VoiceResult};

/// Builds the engine on the worker thread.
pub type EngineFactory = Box<dyn FnOnce() -> VoiceResult<Box<dyn VoiceEngine>> + Send + 'static>;

/// The answer to one request.
#[derive(Debug)]
pub struct Transcription {
    /// The request this answers.
    pub id: u64,
    /// Raw engine text, or why there is none.
    pub result: VoiceResult<String>,
}

/// A request in flight: its id and where its answer arrives.
#[derive(Debug)]
pub struct TranscriptionTicket {
    pub id: u64,
    pub answer: mpsc::Receiver<Transcription>,
}

struct Job {
    id: u64,
    pcm: Zeroizing<Vec<f32>>,
    reply: Box<dyn FnOnce(Transcription) + Send + 'static>,
}

/// A speech engine on its own thread. Dropping it stops the thread once its current request is
/// done.
pub struct VoiceWorker {
    jobs: mpsc::Sender<Job>,
    next_id: AtomicU64,
    cancelled_through: Arc<AtomicU64>,
}

impl VoiceWorker {
    /// Starts the `lines-voice` thread, which builds the engine with `make_engine` at once (a model
    /// load takes seconds) and then serves requests. If the engine cannot be built, every request
    /// gets that error.
    pub fn spawn(make_engine: EngineFactory) -> VoiceResult<Self> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let cancelled_through = Arc::new(AtomicU64::new(0));
        let cancelled = Arc::clone(&cancelled_through);
        thread::Builder::new()
            .name("lines-voice".to_owned())
            .spawn(move || serve(make_engine, &inbox, &cancelled))
            .map_err(|err| VoiceError::Runtime(format!("cannot start the voice thread: {err}")))?;
        Ok(Self {
            jobs,
            next_id: AtomicU64::new(0),
            cancelled_through,
        })
    }

    /// Queues `pcm_16k` and calls `reply` on the worker thread with the answer. Returns the
    /// request id.
    pub fn transcribe_with(
        &self,
        pcm_16k: Zeroizing<Vec<f32>>,
        reply: impl FnOnce(Transcription) + Send + 'static,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::AcqRel) + 1;
        let job = Job {
            id,
            pcm: pcm_16k,
            reply: Box::new(reply),
        };
        if let Err(mpsc::SendError(job)) = self.jobs.send(job) {
            (job.reply)(Transcription {
                id,
                result: Err(VoiceError::Runtime(
                    "the voice thread has stopped".to_owned(),
                )),
            });
        }
        id
    }

    /// Queues `pcm_16k`; the answer arrives on the ticket's channel. Never blocks.
    pub fn transcribe_async(&self, pcm_16k: Zeroizing<Vec<f32>>) -> TranscriptionTicket {
        let (tx, answer) = mpsc::sync_channel(1);
        let id = self.transcribe_with(pcm_16k, move |done| {
            let _ = tx.try_send(done);
        });
        TranscriptionTicket { id, answer }
    }

    /// Cancels every request made so far. Returns the newest id it covers.
    pub fn cancel(&self) -> u64 {
        let through = self.next_id.load(Ordering::Acquire);
        self.cancelled_through.fetch_max(through, Ordering::AcqRel);
        through
    }

    /// Whether request `id` was cancelled.
    #[must_use]
    pub fn is_cancelled(&self, id: u64) -> bool {
        id <= self.cancelled_through.load(Ordering::Acquire)
    }
}

impl Drop for VoiceWorker {
    fn drop(&mut self) {
        // Everything queued is answered as cancelled; then `jobs` drops, the queue closes and the
        // thread returns (after the request it is running, if any).
        self.cancel();
    }
}

fn serve(make_engine: EngineFactory, inbox: &mpsc::Receiver<Job>, cancelled: &AtomicU64) {
    let mut engine = catch_unwind(AssertUnwindSafe(make_engine))
        .unwrap_or_else(|_| Err(VoiceError::Runtime("the speech engine panicked".to_owned())))
        .map_err(|err| err.to_string());
    if let Err(err) = &engine {
        tracing::warn!(error = %err, "speech engine unavailable");
    }
    let is_cancelled = |id: u64| id <= cancelled.load(Ordering::Acquire);
    for job in inbox {
        let result = if is_cancelled(job.id) {
            Err(VoiceError::Cancelled)
        } else {
            match engine.as_mut() {
                Ok(running) => {
                    match catch_unwind(AssertUnwindSafe(|| running.transcribe(&job.pcm))) {
                        Ok(result) => result,
                        Err(_) => {
                            // Its state is unknown after a panic: never run it again.
                            let message = "the speech engine panicked".to_owned();
                            tracing::warn!("speech engine panicked; it is stopped");
                            engine = Err(message.clone());
                            Err(VoiceError::Runtime(message))
                        }
                    }
                }
                Err(err) => Err(VoiceError::Runtime(err.clone())),
            }
        };
        drop(job.pcm);
        let result = if is_cancelled(job.id) {
            Err(VoiceError::Cancelled)
        } else {
            result
        };
        (job.reply)(Transcription { id: job.id, result });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, SyncSender};

    use super::*;

    /// Echoes the sample count; optionally waits for a go-ahead before each answer.
    struct FakeEngine {
        gate: Option<(SyncSender<()>, Receiver<()>)>,
        thread: Option<SyncSender<String>>,
    }

    /// Panics on one-sample input; reports when it is dropped.
    struct PanickyEngine {
        dropped: SyncSender<()>,
    }

    impl VoiceEngine for PanickyEngine {
        fn name(&self) -> &str {
            "panicky"
        }

        fn transcribe(&mut self, pcm: &[f32]) -> VoiceResult<String> {
            assert!(pcm.len() != 1, "engine bug");
            Ok(format!("{} samples", pcm.len()))
        }
    }

    impl Drop for PanickyEngine {
        fn drop(&mut self) {
            let _ = self.dropped.try_send(());
        }
    }

    impl VoiceEngine for FakeEngine {
        fn name(&self) -> &str {
            "fake"
        }

        fn transcribe(&mut self, pcm: &[f32]) -> VoiceResult<String> {
            if let Some(tx) = self.thread.take() {
                let _ = tx.send(thread::current().name().unwrap_or_default().to_owned());
            }
            if let Some((started, go)) = &self.gate {
                let _ = started.send(());
                let _ = go.recv();
            }
            Ok(format!("{} samples", pcm.len()))
        }
    }

    fn pcm(n: usize) -> Zeroizing<Vec<f32>> {
        Zeroizing::new(vec![0.0; n])
    }

    #[test]
    fn requests_run_on_the_voice_thread_in_order() {
        let (name_tx, name_rx) = mpsc::sync_channel(1);
        let worker = VoiceWorker::spawn(Box::new(move || {
            Ok(Box::new(FakeEngine {
                gate: None,
                thread: Some(name_tx),
            }) as Box<dyn VoiceEngine>)
        }))
        .expect("spawn");
        let first = worker.transcribe_async(pcm(3));
        let second = worker.transcribe_async(pcm(5));
        assert!(second.id > first.id);
        let a = first.answer.recv().expect("first");
        let b = second.answer.recv().expect("second");
        assert_eq!(
            (a.id, a.result.expect("ok")),
            (first.id, "3 samples".to_owned())
        );
        assert_eq!(
            (b.id, b.result.expect("ok")),
            (second.id, "5 samples".to_owned())
        );
        assert_eq!(name_rx.recv().expect("name"), "lines-voice");
    }

    #[test]
    fn a_failed_engine_answers_every_request_with_its_error() {
        let worker = VoiceWorker::spawn(Box::new(|| {
            Err(VoiceError::Missing("the Parakeet model files".to_owned()))
        }))
        .expect("spawn");
        for _ in 0..2 {
            let answer = worker
                .transcribe_async(pcm(1))
                .answer
                .recv()
                .expect("answer");
            assert!(
                answer
                    .result
                    .expect_err("error")
                    .to_string()
                    .contains("Parakeet")
            );
        }
    }

    #[test]
    fn cancel_drops_queued_and_running_requests_but_not_newer_ones() {
        let (started_tx, started_rx) = mpsc::sync_channel(4);
        let (go_tx, go_rx) = mpsc::sync_channel(4);
        let worker = VoiceWorker::spawn(Box::new(move || {
            Ok(Box::new(FakeEngine {
                gate: Some((started_tx, go_rx)),
                thread: None,
            }) as Box<dyn VoiceEngine>)
        }))
        .expect("spawn");
        let running = worker.transcribe_async(pcm(1));
        let queued = worker.transcribe_async(pcm(2));
        started_rx.recv().expect("the first is running");
        let through = worker.cancel();
        assert_eq!(through, queued.id);
        assert!(worker.is_cancelled(running.id) && worker.is_cancelled(queued.id));
        let newer = worker.transcribe_async(pcm(3));
        assert!(!worker.is_cancelled(newer.id));
        go_tx.send(()).expect("finish the running one");
        assert!(matches!(
            running.answer.recv().expect("answer").result,
            Err(VoiceError::Cancelled)
        ));
        assert!(matches!(
            queued.answer.recv().expect("answer").result,
            Err(VoiceError::Cancelled)
        ));
        started_rx.recv().expect("the newer one runs");
        go_tx.send(()).expect("finish it");
        assert_eq!(
            newer.answer.recv().expect("answer").result.expect("ok"),
            "3 samples"
        );
    }

    #[test]
    fn dropping_the_worker_cancels_and_stops_its_thread() {
        let (dropped_tx, dropped_rx) = mpsc::sync_channel(1);
        let worker = VoiceWorker::spawn(Box::new(move || {
            Ok(Box::new(PanickyEngine {
                dropped: dropped_tx,
            }) as Box<dyn VoiceEngine>)
        }))
        .expect("spawn");
        let ticket = worker.transcribe_async(pcm(2));
        drop(worker);
        // The thread returned (its engine dropped) and the request still got an answer.
        dropped_rx.recv().expect("the thread exited");
        let answer = ticket.answer.recv().expect("answered");
        assert!(matches!(answer.result, Ok(_) | Err(VoiceError::Cancelled)));
    }

    #[test]
    fn an_engine_panic_is_an_error_and_the_engine_is_not_used_again() {
        let (dropped_tx, _dropped_rx) = mpsc::sync_channel(1);
        let worker = VoiceWorker::spawn(Box::new(move || {
            Ok(Box::new(PanickyEngine {
                dropped: dropped_tx,
            }) as Box<dyn VoiceEngine>)
        }))
        .expect("spawn");
        let panicked = worker
            .transcribe_async(pcm(1))
            .answer
            .recv()
            .expect("answer");
        assert!(
            matches!(panicked.result, Err(VoiceError::Runtime(ref m)) if m.contains("panicked"))
        );
        let after = worker
            .transcribe_async(pcm(2))
            .answer
            .recv()
            .expect("answer");
        assert!(matches!(after.result, Err(VoiceError::Runtime(ref m)) if m.contains("panicked")));
    }

    #[test]
    fn a_panicking_engine_factory_is_an_error() {
        let worker = VoiceWorker::spawn(Box::new(|| -> VoiceResult<Box<dyn VoiceEngine>> {
            panic!("factory bug")
        }))
        .expect("spawn");
        let answer = worker
            .transcribe_async(pcm(1))
            .answer
            .recv()
            .expect("answer");
        assert!(matches!(answer.result, Err(VoiceError::Runtime(ref m)) if m.contains("panicked")));
    }
}
