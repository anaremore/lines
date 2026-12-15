//! Speech-to-text through an OpenAI-compatible server on this machine.
//!
//! Servers such as `whisper-server` (whisper.cpp), `speaches` and `LocalAI` serve
//! `POST /v1/audio/transcriptions` with a `multipart/form-data` body holding a `file` and a
//! `model`, and answer `{"text": "..."}`. The model runs in a process the user started; nothing
//! here downloads anything.
//!
//! The audio is encoded in RAM as 16-bit PCM WAV, in a buffer wiped when dropped, and never written
//! to disk. The server must be on loopback ([`validate_stt_endpoint`]), and the client uses no
//! proxy and follows no redirect, so audio cannot be sent anywhere else.

use std::{fmt, time::Duration};

use serde::Deserialize;
use url::Url;
use zeroize::Zeroizing;

use super::VoiceEngine;
use crate::{SAMPLE_RATE_HZ, VoiceError, VoiceResult, ptt::MAX_PTT_SAMPLES};

/// Path appended to the base URL.
pub const TRANSCRIPTIONS_PATH: &str = "v1/audio/transcriptions";
/// Time allowed for one request, from connecting to the end of the answer.
pub const DEFAULT_STT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest timeout accepted.
const MAX_STT_TIMEOUT: Duration = Duration::from_secs(300);
/// Largest answer read.
pub const MAX_STT_RESPONSE_BYTES: u64 = 64 * 1024;
/// Size of the WAV header [`encode_wav_pcm16`] writes.
const WAV_HEADER_BYTES: usize = 44;
/// Longest model name accepted; it is sent as a form field.
const MAX_MODEL_NAME_CHARS: usize = 128;

/// Checks that `base_url` names a server on this machine and returns
/// `<base_url>/v1/audio/transcriptions`.
///
/// Only `http://` on `127.0.0.1`, `[::1]` or `localhost` is accepted. `@` (user info), `\`, query
/// strings and fragments are refused. Errors name the problem, never the URL.
pub fn validate_stt_endpoint(base_url: &str) -> VoiceResult<Url> {
    let invalid =
        |reason: &str| VoiceError::InvalidConfig(format!("the speech server URL {reason}"));
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(invalid("is empty"));
    }
    if trimmed.contains('@') {
        return Err(invalid("must not contain a user name or password"));
    }
    if trimmed.contains('\\') {
        return Err(invalid("must not contain a backslash"));
    }
    if trimmed.contains(['?', '#']) {
        return Err(invalid("must not contain a query string or fragment"));
    }
    let parsed = Url::parse(trimmed).map_err(|_| invalid("is not a valid URL"))?;
    if parsed.scheme() != "http" {
        return Err(invalid(
            "must use http:// (the server must run on this machine)",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid("must not contain a user name or password"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(invalid("must not contain a query string or fragment"));
    }
    let loopback = match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    };
    if !loopback {
        return Err(invalid("must be on 127.0.0.1, [::1] or localhost"));
    }
    let base_path = parsed.path().trim_end_matches('/');
    let mut endpoint = parsed.clone();
    endpoint.set_path(&format!("{base_path}/{TRANSCRIPTIONS_PATH}"));
    Ok(endpoint)
}

/// Encodes 16 kHz mono `f32` PCM (at most 60 s) as a 16-bit PCM RIFF/WAVE file, in memory wiped
/// when dropped. Samples are clamped to `[-1, 1]`; non-finite samples are refused.
pub fn encode_wav_pcm16(pcm_16k: &[f32]) -> VoiceResult<Zeroizing<Vec<u8>>> {
    if pcm_16k.is_empty() {
        return Err(VoiceError::transcription("no audio"));
    }
    if pcm_16k.len() > MAX_PTT_SAMPLES {
        return Err(VoiceError::transcription("the audio is longer than 60 s"));
    }
    if pcm_16k.iter().any(|s| !s.is_finite()) {
        return Err(VoiceError::transcription("non-finite audio sample"));
    }
    let data_len = u32::try_from(pcm_16k.len() * 2).map_err(VoiceError::transcription)?;
    let mut wav = Zeroizing::new(Vec::with_capacity(WAV_HEADER_BYTES + pcm_16k.len() * 2));
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes()); // fmt chunk size
    wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE_HZ.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE_HZ * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2_u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for &sample in pcm_16k {
        let value = (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
        wav.extend_from_slice(&value.to_le_bytes());
    }
    Ok(wav)
}

/// Settings for [`LocalHttpStt`].
#[derive(Clone, PartialEq, Eq)]
pub struct LocalHttpSttConfig {
    /// Base URL without `/v1`, such as `http://127.0.0.1:8080`.
    pub base_url: String,
    /// Model name sent with each request (`whisper-1` for servers that ignore it).
    pub model: String,
    /// Time allowed for one request.
    pub timeout: Duration,
}

impl LocalHttpSttConfig {
    #[must_use]
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            timeout: DEFAULT_STT_TIMEOUT,
        }
    }
}

// The URL could carry a port someone considers private; keep it out of logs.
impl fmt::Debug for LocalHttpSttConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalHttpSttConfig")
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Speech-to-text through a loopback OpenAI-compatible server.
pub struct LocalHttpStt {
    endpoint: Url,
    model: String,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct TranscriptionAnswer {
    text: String,
}

impl LocalHttpStt {
    /// Checks `config` and builds the client. Makes no request.
    pub fn new(config: &LocalHttpSttConfig) -> VoiceResult<Self> {
        let endpoint = validate_stt_endpoint(&config.base_url)?;
        let model = config.model.trim();
        if model.is_empty()
            || model.chars().count() > MAX_MODEL_NAME_CHARS
            || model.chars().any(|c| c.is_control() || c == '"')
        {
            return Err(VoiceError::InvalidConfig(format!(
                "the speech model name must be 1..={MAX_MODEL_NAME_CHARS} printable characters"
            )));
        }
        if config.timeout.is_zero() || config.timeout > MAX_STT_TIMEOUT {
            return Err(VoiceError::InvalidConfig(
                "the speech timeout must be 1 s..=300 s".to_owned(),
            ));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .timeout_global(Some(config.timeout))
            .build()
            .into();
        Ok(Self {
            endpoint,
            model: model.to_owned(),
            agent,
        })
    }

    /// The full transcription endpoint.
    #[must_use]
    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// The `multipart/form-data` body around `wav`, and its content type.
    fn form(&self, wav: &[u8]) -> (Zeroizing<Vec<u8>>, String) {
        // A boundary that does not occur in the payload.
        let boundary = (0_u32..)
            .map(|n| format!("lines-voice-boundary-{n:08x}"))
            .find(|b| !wav.windows(b.len()).any(|w| w == b.as_bytes()))
            .unwrap_or_default();
        let mut body = Zeroizing::new(Vec::with_capacity(wav.len() + 512));
        for (name, value) in [("model", self.model.as_str()), ("response_format", "json")] {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(wav);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        (body, format!("multipart/form-data; boundary={boundary}"))
    }
}

impl VoiceEngine for LocalHttpStt {
    fn name(&self) -> &str {
        "http"
    }

    fn transcribe(&mut self, pcm_16k: &[f32]) -> VoiceResult<String> {
        let wav = encode_wav_pcm16(pcm_16k)?;
        let (body, content_type) = self.form(&wav);
        drop(wav);
        let mut response = self
            .agent
            .post(self.endpoint.as_str())
            .header("Content-Type", &content_type)
            .header("Accept", "application/json")
            .send(body.as_slice())
            .map_err(|err| VoiceError::Transcription(request_failure(&err).to_owned()))?;
        drop(body);
        let status = response.status().as_u16();
        if status != 200 {
            // Never quote the answer: it may echo what was said.
            return Err(VoiceError::Transcription(format!(
                "the speech server answered HTTP {status}"
            )));
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_STT_RESPONSE_BYTES)
            .read_to_string()
            .map_err(|err| match err {
                ureq::Error::BodyExceedsLimit(_) => {
                    VoiceError::transcription("the speech server's answer is too large")
                }
                _ => VoiceError::transcription("the speech server's answer could not be read"),
            })?;
        let text = Zeroizing::new(text);
        let answer: TranscriptionAnswer = serde_json::from_str(&text).map_err(|_| {
            VoiceError::transcription("the speech server's answer is not JSON text")
        })?;
        Ok(answer.text.trim().to_owned())
    }
}

fn request_failure(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "the speech server timed out",
        ureq::Error::Io(_) | ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => {
            "the speech server is not reachable"
        }
        _ => "the request to the speech server failed",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    use super::*;

    /// A one-thread HTTP/1.1 server on an ephemeral loopback port.
    struct FakeServer {
        url: String,
        hits: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl FakeServer {
        fn spawn(answer: impl Fn(&[u8]) -> String + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!("http://{}", listener.local_addr().expect("address"));
            let hits = Arc::new(AtomicUsize::new(0));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (hits_in, requests_in) = (Arc::clone(&hits), Arc::clone(&requests));
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let request = read_request(&mut stream);
                    hits_in.fetch_add(1, Ordering::SeqCst);
                    let reply = answer(&request);
                    requests_in.lock().expect("lock").push(request);
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
            Self {
                url,
                hits,
                requests,
            }
        }

        fn json(text: &str) -> Self {
            let body = serde_json::json!({ "text": text }).to_string();
            Self::spawn(move |_| reply("200 OK", &body))
        }
    }

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut data = Vec::new();
        let mut buf = [0_u8; 8192];
        loop {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return data;
            }
            data.extend_from_slice(&buf[..n]);
            let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= end + 4 + len {
                return data;
            }
        }
    }

    fn engine(url: &str) -> LocalHttpStt {
        LocalHttpStt::new(&LocalHttpSttConfig::new(url, "whisper-1")).expect("engine")
    }

    fn tone(samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|i| if i % 2 == 0 { 0.25 } else { -0.25 })
            .collect()
    }

    #[test]
    fn only_plain_http_on_loopback_is_accepted() {
        for good in [
            "http://127.0.0.1:8080",
            "http://localhost:8000/",
            "http://LOCALHOST:1",
            "http://[::1]:9000/base",
        ] {
            let url = validate_stt_endpoint(good).expect(good);
            assert!(url.path().ends_with("/v1/audio/transcriptions"), "{url}");
        }
        assert_eq!(
            validate_stt_endpoint("http://[::1]:9000/base/")
                .expect("ok")
                .path(),
            "/base/v1/audio/transcriptions"
        );
        for bad in [
            "",
            "https://127.0.0.1:8080",
            "http://example.com",
            "http://10.0.0.5:8080",
            "http://127.0.0.2:8080",
            "http://user:pw@127.0.0.1:8080",
            "http://127.0.0.1@evil.example",
            "http://127.0.0.1:8080/?x=1",
            "http://127.0.0.1:8080/#frag",
            "http:\\\\127.0.0.1\\x",
            "http://localhost.evil.example",
            "ftp://127.0.0.1",
            "not a url",
        ] {
            let err = validate_stt_endpoint(bad).expect_err(bad);
            if !bad.is_empty() {
                assert!(!err.to_string().contains(bad), "the URL is quoted: {err}");
            }
        }
    }

    #[test]
    fn bad_models_and_timeouts_are_refused() {
        let base = "http://127.0.0.1:1";
        assert!(LocalHttpStt::new(&LocalHttpSttConfig::new(base, "")).is_err());
        assert!(LocalHttpStt::new(&LocalHttpSttConfig::new(base, "a\"b")).is_err());
        assert!(LocalHttpStt::new(&LocalHttpSttConfig::new(base, "x".repeat(129))).is_err());
        let mut config = LocalHttpSttConfig::new(base, "m");
        config.timeout = Duration::ZERO;
        assert!(LocalHttpStt::new(&config).is_err());
        config.timeout = Duration::from_secs(301);
        assert!(LocalHttpStt::new(&config).is_err());
        assert!(!format!("{config:?}").contains("127.0.0.1"));
    }

    #[test]
    fn wav_is_16_khz_mono_pcm16() {
        let wav = encode_wav_pcm16(&[0.0, 0.5, -1.0, 2.0]).expect("wav");
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().expect("4")), 36 + 8);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1, "mono");
        assert_eq!(
            u32::from_le_bytes(wav[24..28].try_into().expect("4")),
            16_000
        );
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16, "bits");
        assert_eq!(&wav[36..40], b"data");
        let samples: Vec<i16> = wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        assert_eq!(samples, vec![0, 16_384, -32_768, 32_767]);
        assert!(encode_wav_pcm16(&[]).is_err());
        assert!(encode_wav_pcm16(&[f32::NAN]).is_err());
        assert!(encode_wav_pcm16(&vec![0.0; MAX_PTT_SAMPLES + 1]).is_err());
    }

    #[test]
    fn transcribes_with_a_multipart_wav() {
        let server = FakeServer::json("  buy ten micro e s ");
        let mut stt = engine(&server.url);
        assert_eq!(
            stt.transcribe(&tone(1_600)).expect("text"),
            "buy ten micro e s"
        );
        let requests = server.requests.lock().expect("lock");
        let request = String::from_utf8_lossy(&requests[0]);
        assert!(
            request.starts_with("POST /v1/audio/transcriptions HTTP/1.1"),
            "{request}"
        );
        assert!(request.contains("multipart/form-data; boundary="));
        assert!(request.contains("name=\"model\"\r\n\r\nwhisper-1"));
        assert!(request.contains("name=\"file\"; filename=\"speech.wav\""));
        assert!(request.contains("RIFF"));
        assert_eq!(stt.name(), "http");
    }

    #[test]
    fn redirects_are_refused_not_followed() {
        let elsewhere = FakeServer::json("leaked");
        let location = format!("{}/v1/audio/transcriptions", elsewhere.url);
        let redirecting = FakeServer::spawn(move |_| {
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )
        });
        let err = engine(&redirecting.url)
            .transcribe(&tone(1_600))
            .expect_err("a redirect is a failure");
        assert!(err.to_string().contains("307"), "{err}");
        assert_eq!(redirecting.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            elsewhere.hits.load(Ordering::SeqCst),
            0,
            "redirect followed"
        );
    }

    #[test]
    fn failures_never_quote_the_answer() {
        let secret = "sell everything at market";
        let body = serde_json::json!({ "error": secret }).to_string();
        let server = FakeServer::spawn(move |_| reply("500 Internal Server Error", &body));
        let err = engine(&server.url).transcribe(&tone(800)).expect_err("500");
        assert!(err.to_string().contains("500"));
        assert!(!err.to_string().contains(secret));
        let not_json = FakeServer::spawn(|_| reply("200 OK", "sell everything"));
        let err = engine(&not_json.url)
            .transcribe(&tone(800))
            .expect_err("not json");
        assert!(!err.to_string().contains("sell"));
    }

    #[test]
    fn oversized_answers_are_refused() {
        let big = serde_json::json!({ "text": "x".repeat(70 * 1024) }).to_string();
        let server = FakeServer::spawn(move |_| reply("200 OK", &big));
        let err = engine(&server.url)
            .transcribe(&tone(800))
            .expect_err("too large");
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn nothing_listening_is_a_clean_error() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("address").port()
        };
        let err = engine(&format!("http://127.0.0.1:{port}"))
            .transcribe(&tone(800))
            .expect_err("refused");
        assert!(matches!(err, VoiceError::Transcription(_)));
    }
}
