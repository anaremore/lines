//! Frame transports. Sessions only see [`Frame`]s, so the real WebSocket, the in-process
//! CQG mock, and file replay are interchangeable for every provider.
//!
//! `recv` implementations must be **cancel-safe**: the connection loop races `recv` against
//! timers, so no frame may be lost if the future is dropped mid-await.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use lines_core::UtcMillis;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::provider::{Frame, FrameKind};
use crate::recording::{Direction, Header, Loaded, Reader, Record, Recorder};

pub trait Transport: Send {
    fn send(&mut self, frame: Frame) -> impl Future<Output = Result<()>> + Send;
    /// Next inbound frame; `Ok(None)` = clean end of stream.
    fn recv(&mut self) -> impl Future<Output = Result<Option<Frame>>> + Send;
    /// Start an HTTP GET. The body is delivered later by `recv` as a [`FrameKind::Http`]
    /// frame, so it is recorded and replayed in order with everything else.
    fn request_http(&mut self, url: String) {
        tracing::warn!("transport cannot fetch {url}");
    }
    /// Recorded time of the most recent frame (replay's frozen clock); `None` = live.
    fn clock(&self) -> Option<UtcMillis> {
        None
    }
}

// ---------------------------------------------------------------------------------------
// Real WebSocket (+ HTTP GETs on the side).

pub struct WsTransport {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    http_tx: mpsc::UnboundedSender<Result<Frame, String>>,
    http_rx: mpsc::UnboundedReceiver<Result<Frame, String>>,
}

/// TLS config with the `ring` provider and the OS certificate store (so corporate
/// TLS-inspecting proxies with a locally-installed root keep working).
pub fn tls_config() -> Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        tracing::warn!("native cert store: {e}");
    }
    let (added, ignored) = roots.add_parsable_certificates(native.certs);
    tracing::debug!(added, ignored, "loaded OS root certificates");
    if roots.is_empty() {
        return Err(anyhow!("no usable root certificates found in the OS store"));
    }
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

impl WsTransport {
    pub async fn connect(url: &str, timeout: Duration) -> Result<Self> {
        if !url.starts_with("wss://") {
            return Err(anyhow!("only wss:// is supported (got {url})"));
        }
        let connector = Connector::Rustls(Arc::new(tls_config()?));
        let (ws, _resp) = tokio::time::timeout(
            timeout,
            tokio_tungstenite::connect_async_tls_with_config(url, None, true, Some(connector)),
        )
        .await
        .map_err(|_| anyhow!("connect to {url} timed out"))?
        .with_context(|| format!("connect to {url}"))?;
        let (http_tx, http_rx) = mpsc::unbounded_channel();
        Ok(WsTransport {
            ws,
            http_tx,
            http_rx,
        })
    }
}

fn http_get(url: &str) -> Result<Vec<u8>, String> {
    // ureq: rustls with the `ring` provider; blocking, so it runs on spawn_blocking.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent(concat!("lines/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?;
    resp.body_mut()
        .read_to_vec()
        .map_err(|e| format!("GET {url}: {e}"))
}

impl Transport for WsTransport {
    async fn send(&mut self, frame: Frame) -> Result<()> {
        let msg = match frame.kind {
            FrameKind::Binary => Message::Binary(frame.data),
            FrameKind::Text => Message::Text(
                String::from_utf8(frame.data.to_vec())
                    .map_err(|_| anyhow!("text frame is not UTF-8"))?
                    .into(),
            ),
            FrameKind::Http => return Err(anyhow!("cannot send an HTTP frame over a websocket")),
        };
        self.ws.send(msg).await.context("websocket send")
    }

    async fn recv(&mut self) -> Result<Option<Frame>> {
        // Both branches are cancel-safe (StreamExt::next, mpsc::recv).
        loop {
            tokio::select! {
                http = self.http_rx.recv() => match http {
                    Some(Ok(frame)) => return Ok(Some(frame)),
                    Some(Err(e)) => return Err(anyhow!(e)),
                    None => unreachable!("we hold a sender"),
                },
                msg = self.ws.next() => match msg {
                    None => return Ok(None),
                    Some(msg) => match msg.context("websocket recv")? {
                        Message::Binary(b) => return Ok(Some(Frame::binary(b))),
                        Message::Text(t) => return Ok(Some(Frame { kind: FrameKind::Text, data: t.into() })),
                        Message::Close(_) => return Ok(None),
                        // tungstenite answers pings itself.
                        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                    },
                },
            }
        }
    }

    fn request_http(&mut self, url: String) {
        let tx = self.http_tx.clone();
        tokio::task::spawn_blocking(move || {
            // The frame carries its request URL as the first line, so a response is
            // self-describing in recordings and replays (see `provider::split_http`).
            let _ = tx.send(http_get(&url).map(|body| {
                let mut data = Vec::with_capacity(url.len() + 1 + body.len());
                data.extend_from_slice(url.as_bytes());
                data.push(b'\n');
                data.extend_from_slice(&body);
                Frame::http(data)
            }));
        });
    }
}

// ---------------------------------------------------------------------------------------
// Recording wrapper: tees every inbound frame (incl. HTTP bodies) to a `.lfr` file. An
// outbound frame is recorded as its time only (empty data): its bytes can carry credentials
// (a CQG logon's user name and password; decision 0020: no credentials in recordings), and
// replay needs only when it was sent (the clock `start()` sees, below).

pub struct Recording<'r, T> {
    inner: T,
    recorder: &'r Recorder,
}

impl<'r, T: Transport> Recording<'r, T> {
    pub fn new(inner: T, recorder: &'r Recorder) -> Self {
        Recording { inner, recorder }
    }
}

impl<T: Transport> Transport for Recording<'_, T> {
    async fn send(&mut self, frame: Frame) -> Result<()> {
        self.recorder.record(
            Direction::ToServer,
            &Frame {
                kind: frame.kind,
                data: Default::default(),
            },
        );
        self.inner.send(frame).await
    }

    async fn recv(&mut self) -> Result<Option<Frame>> {
        let r = self.inner.recv().await?;
        if let Some(f) = &r {
            self.recorder.record(Direction::FromServer, f);
        }
        Ok(r)
    }

    fn request_http(&mut self, url: String) {
        self.inner.request_http(url);
    }

    fn clock(&self) -> Option<UtcMillis> {
        self.inner.clock()
    }
}

// ---------------------------------------------------------------------------------------
// Replay: yields recorded inbound frames with their original timing (scaled by `speed`).

pub struct ReplayTransport {
    reader: Records,
    /// `0` or negative = as fast as possible.
    speed: f64,
    /// Stop (end of stream) before the first frame recorded after this time.
    stop_at: Option<UtcMillis>,
    started: Instant,
    /// Read but not yet delivered (keeps `recv` cancel-safe across the timing sleep).
    pending: Option<(Duration, i64, Frame)>,
    clock: Option<UtcMillis>,
    /// The replay bar's control: it paces frames instead of `speed`.
    control: Option<std::sync::Arc<crate::replay_control::ReplayControl>>,
}

impl ReplayTransport {
    /// Paced by the replay bar's `control` (if any) instead of the fixed speed.
    pub fn controlled(
        mut self,
        control: Option<std::sync::Arc<crate::replay_control::ReplayControl>>,
    ) -> Self {
        if let (Some(c), Some((_, wall, _))) = (&control, &self.pending) {
            c.set_first(UtcMillis(*wall));
        }
        self.control = control;
        self
    }

    pub fn open(path: &Path, speed: f64, stop_at: Option<UtcMillis>) -> Result<Self> {
        // A recording the replay helper has read into memory (`index_recording`) replays from
        // there: a jump back reads no file.
        let mut reader = match indexed(path) {
            Some(loaded) => Records::Memory { loaded, next: 0 },
            None => Records::File(
                Reader::open(path).with_context(|| format!("open recording {}", path.display()))?,
            ),
        };
        // Before any frame is delivered, the clock reads the time of the first recorded frame
        // (normally the session's own logon/subscribe, recorded as its time only: when
        // start() ran live), so
        // sessions computing time windows in start() behave exactly as they did live.
        let mut clock = Some(UtcMillis(reader.header().start_wall_ms));
        let mut pending = None;
        if let Some(first) = reader.next_record()? {
            let wall = first.wall_ms;
            clock = Some(UtcMillis(wall));
            if first.direction == Direction::FromServer && stop_at.is_none_or(|t| wall <= t.0) {
                pending = Some((first.since_start, wall, first.frame));
            }
        }
        Ok(ReplayTransport {
            reader,
            speed,
            stop_at,
            started: Instant::now(),
            pending,
            clock,
            control: None,
        })
    }

    pub fn header(&self) -> &Header {
        self.reader.header()
    }

    /// Whether the frames come from the in-memory index, not the file (tests).
    pub fn from_memory(&self) -> bool {
        matches!(self.reader, Records::Memory { .. })
    }

    /// At the end of a replay: how many recorded frames were skipped for a time that doesn't
    /// fit (`recording::wall_ms`).
    fn report_unrepresentable(&self) {
        let n = self.reader.unrepresentable();
        if n > 0 {
            tracing::warn!(
                "replay: {n} recorded frames had a time that doesn't fit and were skipped"
            );
        }
    }
}

/// Where a replay's records come from: the file, or the in-memory index of it.
enum Records {
    File(Reader<std::io::BufReader<std::fs::File>>),
    Memory { loaded: Arc<Loaded>, next: usize },
}

impl Records {
    fn header(&self) -> &Header {
        match self {
            Records::File(r) => &r.header,
            Records::Memory { loaded, .. } => &loaded.header,
        }
    }

    /// As [`Reader::next_record`]: the same records in the same order.
    fn next_record(&mut self) -> std::io::Result<Option<Record>> {
        match self {
            Records::File(r) => r.next_record(),
            Records::Memory { loaded, next } => {
                let r = loaded.records.get(*next).cloned();
                *next += usize::from(r.is_some());
                Ok(r)
            }
        }
    }

    /// Records skipped for a time that doesn't fit, so far (the whole file's at its end).
    fn unrepresentable(&self) -> u64 {
        match self {
            Records::File(r) => r.unrepresentable(),
            Records::Memory { loaded, next } if *next >= loaded.records.len() => {
                loaded.unrepresentable
            }
            Records::Memory { .. } => 0,
        }
    }
}

/// The most frames' bytes one recording's in-memory index holds. Past it the replay reads the
/// file again for every jump back, as before.
pub const INDEX_BUDGET: usize = 1 << 30;

/// The file as it was when read: a change (a recording still being written, a file replaced)
/// means the index no longer matches it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl Stamp {
    fn of(path: &Path) -> Option<Stamp> {
        let m = std::fs::metadata(path).ok()?;
        Some(Stamp {
            len: m.len(),
            modified: m.modified().ok(),
        })
    }
}

/// The recordings held in memory, oldest first, their frames together within
/// [`INDEX_BUDGET`] (a run replays one file; a screenshot's `--also-replay` a few).
static INDEX: std::sync::Mutex<Vec<(std::path::PathBuf, Stamp, Arc<Loaded>)>> =
    std::sync::Mutex::new(Vec::new());

/// The in-memory copy of `path`, if one was read and the file hasn't changed since.
fn indexed(path: &Path) -> Option<Arc<Loaded>> {
    let held = INDEX.lock().unwrap_or_else(|e| e.into_inner());
    let (_, stamp, loaded) = held.iter().find(|(p, ..)| p == path)?;
    (Stamp::of(path).as_ref() == Some(stamp)).then(|| loaded.clone())
}

/// Hold `loaded` for `path` (replacing an older copy), dropping the oldest others past the
/// budget.
fn hold(path: &Path, stamp: Stamp, loaded: Loaded, budget: usize) {
    let mut held = INDEX.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, ..)| p != path);
    held.push((path.to_path_buf(), stamp, Arc::new(loaded)));
    while held.len() > 1 && held.iter().map(|(.., l)| l.bytes).sum::<usize>() > budget {
        held.remove(0);
    }
}

/// Read a recording to its end (the replay helper thread, for the timeline's end) and keep it
/// in memory when its frames fit [`INDEX_BUDGET`], so a jump back replays from memory instead
/// of reading the file from its start again. The newest inbound frame's time (`None`: no
/// inbound frame).
pub fn index_recording(path: &Path) -> std::io::Result<Option<i64>> {
    index_recording_within(path, INDEX_BUDGET)
}

fn index_recording_within(path: &Path, budget: usize) -> std::io::Result<Option<i64>> {
    let before = Stamp::of(path);
    let (last, loaded) = crate::recording::load(Reader::open(path)?, budget)?;
    // Kept only when the file didn't change while it was read.
    if let (Some(loaded), Some(stamp)) = (loaded, before)
        && Stamp::of(path).as_ref() == Some(&stamp)
    {
        tracing::debug!(
            bytes = loaded.bytes,
            records = loaded.records.len(),
            "replay: recording held in memory for jumps back"
        );
        hold(path, stamp, loaded, budget);
    }
    Ok(last)
}

/// Read only the header of a recording or stored session (to pick the provider and
/// instrument).
pub fn read_header(path: &Path) -> Result<Header> {
    if crate::disk::is_stored(path) {
        // A stored contract or day (decision 0019): replayed through the `lines` provider.
        return crate::disk::replay::header(path);
    }
    Ok(Reader::open(path)
        .with_context(|| format!("open recording {}", path.display()))?
        .header)
}

impl Transport for ReplayTransport {
    async fn send(&mut self, _frame: Frame) -> Result<()> {
        Ok(()) // Nobody is listening; the recorded server replies drive the session.
    }

    async fn recv(&mut self) -> Result<Option<Frame>> {
        if self.pending.is_none() {
            loop {
                match self.reader.next_record()? {
                    None => {
                        self.report_unrepresentable();
                        return Ok(None);
                    }
                    Some(r) if r.direction == Direction::FromServer => {
                        let wall = r.wall_ms;
                        if self.stop_at.is_some_and(|t| wall > t.0) {
                            self.report_unrepresentable();
                            return Ok(None);
                        }
                        self.pending = Some((r.since_start, wall, r.frame));
                        break;
                    }
                    Some(_) => continue,
                }
            }
        }
        if let Some(c) = &self.control {
            let (_, wall, _) = self.pending.as_ref().expect("set above");
            if c.pace(*wall).await == crate::replay_control::Pace::Rewind {
                return Ok(None);
            }
        } else if self.speed > 0.0 {
            let (at, _, _) = self.pending.as_ref().expect("set above");
            tokio::time::sleep_until(self.started + paced_delay(*at, self.speed)).await;
        }
        Ok(self.pending.take().map(|(_, wall, f)| {
            self.clock = Some(UtcMillis(wall));
            f
        }))
    }

    fn request_http(&mut self, _url: String) {
        // The recorded response is already in the stream.
    }

    fn clock(&self) -> Option<UtcMillis> {
        self.clock
    }
}

/// How long after the replay's start a frame recorded `at` into it is due at `speed` (> 0):
/// at most a year, as in `replay_control` (a tiny `--speed` or a corrupt offset would
/// overflow `Duration` or `Instant`).
fn paced_delay(at: Duration, speed: f64) -> Duration {
    const YEAR_S: f64 = 31_536_000.0;
    Duration::from_secs_f64((at.as_secs_f64() / speed).clamp(0.0, YEAR_S))
}

#[cfg(test)]
mod recording_tests {
    use super::*;
    use crate::recording::Reader;

    /// Sends nothing anywhere; yields one inbound frame.
    struct Echo(Option<Frame>);

    impl Transport for Echo {
        async fn send(&mut self, _frame: Frame) -> Result<()> {
            Ok(())
        }
        async fn recv(&mut self) -> Result<Option<Frame>> {
            Ok(self.0.take())
        }
    }

    /// Audit finding 5: a logon sent through a recording connection never reaches the file
    /// (outbound frames are recorded as their time only); inbound frames still are.
    #[test]
    fn outbound_frames_such_as_a_logon_are_never_recorded() {
        let dir = lines_core::scratch::Scratch::new("rec-out");
        let path = dir.join("logon.lfr");
        let rec = Recorder::create(&path, "cqg", "cqg-webapi-2", "ES", None).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut t = Recording::new(Echo(Some(Frame::binary(b"market data".to_vec()))), &rec);
            t.send(Frame::binary(
                b"logon user_name=jsmith password=hunter2".to_vec(),
            ))
            .await
            .unwrap();
            assert!(t.recv().await.unwrap().is_some());
        });
        rec.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(
            !has(b"hunter2") && !has(b"jsmith"),
            "no credentials in the file"
        );
        let mut r = Reader::new(&bytes[..]).unwrap();
        let first = r.next_record().unwrap().unwrap();
        assert_eq!(first.direction, Direction::ToServer);
        assert!(
            first.frame.data.is_empty(),
            "the logon's time only, so replay's start clock is the live one"
        );
        let second = r.next_record().unwrap().unwrap();
        assert_eq!(second.direction, Direction::FromServer);
        assert_eq!(&second.frame.data[..], b"market data");
        assert!(r.next_record().unwrap().is_none());
    }

    /// Replay's clock before any delivery is the first outbound marker's time (when start()
    /// ran live), not the first reply's: a session's time windows (Coinbase's bar cutoff)
    /// match the live run.
    #[test]
    fn replay_starts_at_the_outbound_marker() {
        use crate::recording::{Header, Writer};
        let dir = lines_core::scratch::Scratch::new("rec-clock");
        let path = dir.join("c.lfr");
        let header = Header {
            start_wall_ms: 1_000_000,
            provider: "coinbase".into(),
            protocol: "x".into(),
            product: "BTC/USD".into(),
            contract: None,
            version: crate::recording::FORMAT_VERSION,
        };
        let mut w = Writer::create(&path, &header).unwrap();
        w.write(Direction::ToServer, Duration::ZERO, &Frame::text(""))
            .unwrap();
        w.write(
            Direction::FromServer,
            Duration::from_millis(5_000),
            &Frame::text("{}"),
        )
        .unwrap();
        w.finish().unwrap();
        let replay = ReplayTransport::open(&path, 1.0, None).unwrap();
        assert_eq!(replay.clock(), Some(UtcMillis(1_000_000)));
    }

    /// A synthetic recording: an outbound marker, then inbound frames (some text, some HTTP)
    /// with an outbound frame among them, `n` in all.
    fn synthetic(path: &Path, n: u64, salt: &str) {
        use crate::recording::{Header, Writer};
        let header = Header {
            start_wall_ms: 1_700_000_000_000,
            provider: "coinbase".into(),
            protocol: "x".into(),
            product: "BTC/USD".into(),
            contract: None,
            version: 3,
        };
        let mut w = Writer::create(path, &header).unwrap();
        w.write(Direction::ToServer, Duration::ZERO, &Frame::text(""))
            .unwrap();
        for i in 0..n {
            let at = Duration::from_millis(250 + i * 137);
            let frame = match i % 5 {
                3 => Frame::http(format!("https://x/{i}\n{salt}{i}").into_bytes()),
                4 => {
                    w.write(Direction::ToServer, at, &Frame::text("")).unwrap();
                    Frame::text(format!("{{\"n\":{i},\"s\":\"{salt}\"}}"))
                }
                _ => Frame::binary(format!("{salt}-{i}").into_bytes()),
            };
            w.write(Direction::FromServer, at, &frame).unwrap();
        }
        w.finish().unwrap();
    }

    /// Every frame a replay delivers and the clock after each (max speed, under a control as
    /// the replay bar runs it), and whether it came from memory.
    fn deliveries(
        path: &Path,
        stop_at: Option<UtcMillis>,
    ) -> (Vec<(Frame, Option<UtcMillis>)>, bool) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let control = Arc::new(crate::replay_control::ReplayControl::new(0.0));
            let mut t = ReplayTransport::open(path, 0.0, stop_at)
                .unwrap()
                .controlled(Some(control));
            let memory = t.from_memory();
            let mut out = vec![(Frame::text("start"), t.clock())];
            while let Some(f) = t.recv().await.unwrap() {
                out.push((f, t.clock()));
            }
            (out, memory)
        })
    }

    /// The fast jump back: once the helper has read a recording, a replay of it (every jump
    /// back reopens it) delivers from memory exactly the frames and clocks the file gives,
    /// whole or cut at a time, and the scan's end time is the newest inbound frame's.
    #[test]
    fn a_replay_from_memory_is_the_file_replay_exactly() {
        let dir = lines_core::scratch::Scratch::new("rec-index");
        let path = dir.join("i.lfr");
        synthetic(&path, 400, "a");
        let cut = UtcMillis(1_700_000_000_000 + 250 + 211 * 137);
        let (file, memory) = deliveries(&path, None);
        assert!(!memory, "not read yet: from the file");
        let (file_cut, _) = deliveries(&path, Some(cut));

        let last = index_recording(&path).unwrap();
        assert_eq!(last, Some(1_700_000_000_000 + 250 + 399 * 137));
        let (mem, memory) = deliveries(&path, None);
        assert!(memory, "read by the helper: from memory");
        assert_eq!(mem, file, "the same frames at the same times");
        assert_eq!(mem.len(), 401);
        let (mem_cut, memory) = deliveries(&path, Some(cut));
        assert!(memory);
        assert_eq!(mem_cut, file_cut, "a cut replay too");
        assert_eq!(mem_cut.last().unwrap().1, Some(cut));
    }

    /// A file that changed after it was read (still being recorded, replaced) is read again,
    /// never replayed from a stale copy; a recording over the budget is held nowhere but its
    /// end time is still found.
    #[test]
    fn a_changed_or_too_large_recording_is_read_from_the_file() {
        let dir = lines_core::scratch::Scratch::new("rec-index-stale");
        let path = dir.join("s.lfr");
        synthetic(&path, 50, "old");
        index_recording(&path).unwrap();
        assert!(deliveries(&path, None).1);
        synthetic(&path, 60, "newer");
        let (frames, memory) = deliveries(&path, None);
        assert!(!memory, "changed since: the file");
        assert_eq!(frames.len(), 61);

        let big = dir.join("big.lfr");
        synthetic(&big, 50, "big");
        let last = index_recording_within(&big, 64).unwrap();
        assert_eq!(last, Some(1_700_000_000_000 + 250 + 49 * 137));
        assert!(!deliveries(&big, None).1, "over the budget: not held");
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    /// OCR finding 50: a tiny speed or a corrupt offset is a wait of at most a year, never an
    /// overflow panic.
    #[test]
    fn paced_delays_are_bounded() {
        assert_eq!(
            paced_delay(Duration::from_secs(10), 2.0),
            Duration::from_secs(5)
        );
        let year = Duration::from_secs(31_536_000);
        assert_eq!(paced_delay(Duration::from_secs(1), 1e-30), year);
        assert_eq!(paced_delay(Duration::MAX, 0.001), year);
        assert_eq!(
            paced_delay(Duration::from_secs(1), f64::INFINITY),
            Duration::ZERO
        );
        // Due times stay representable.
        let _ = Instant::now() + paced_delay(Duration::MAX, f64::MIN_POSITIVE);
    }
}
