//! The optional local AI order parser (Settings › General › Local AI order parser): when the
//! Commands menu's typed order isn't one the fixed grammar (`order_intent::parse`) reads, a
//! model on this computer may turn it into the same raw-string `ParsedOrderIntent`, which then
//! goes through the same exact resolver. The model never does price math and never sends.
//!
//! - Off by default. Ollama's OpenAI-compatible endpoint, or a custom one, on loopback only:
//!   `127.0.0.1`, `localhost` or `[::1]`, plain `http`. No redirects, no proxy: the typed text
//!   never leaves the computer.
//! - Blocking HTTP on GPUI's background executor, never the UI thread; each request carries
//!   the palette's generation, and an answer for an older query is dropped.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::order_intent::ParsedOrderIntent;

/// Settings › General › Local AI order parser.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalAiMode {
    #[default]
    Off,
    /// Ollama on its default port.
    Ollama,
    /// `local_ai_url` from settings.json (loopback only).
    Custom,
}

impl LocalAiMode {
    pub const ALL: [LocalAiMode; 3] = [LocalAiMode::Off, LocalAiMode::Ollama, LocalAiMode::Custom];
    pub const LABELS: [&'static str; 3] = ["Off", "Ollama", "Custom URL"];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn is_default(&self) -> bool {
        *self == LocalAiMode::Off
    }
}

/// Ollama's OpenAI-compatible chat endpoint.
pub const OLLAMA_URL: &str = "http://127.0.0.1:11434/v1/chat/completions";
/// The model asked when settings name none.
pub const DEFAULT_MODEL: &str = "llama3.2";
/// How long one answer may take.
const TIMEOUT: Duration = Duration::from_secs(12);
/// The largest reply read.
const MAX_REPLY: u64 = 64 * 1024;
/// The longest text sent.
pub const MAX_TEXT: usize = 300;
/// The pause after the last key before the model is asked on its own (Tab asks at once).
pub const DEBOUNCE: Duration = Duration::from_millis(350);

/// Where and what to ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAiConfig {
    pub url: String,
    pub model: String,
}

/// The endpoint for `mode`, checked: `None` when off.
pub fn config(
    mode: LocalAiMode,
    url: Option<&str>,
    model: Option<&str>,
) -> Option<Result<LocalAiConfig, String>> {
    let url = match mode {
        LocalAiMode::Off => return None,
        LocalAiMode::Ollama => OLLAMA_URL.to_owned(),
        LocalAiMode::Custom => match url.map(str::trim).filter(|u| !u.is_empty()) {
            Some(u) => u.to_owned(),
            None => return Some(Err("set local_ai_url in settings.json".into())),
        },
    };
    let model = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(DEFAULT_MODEL)
        .to_owned();
    Some(check_loopback(&url).map(|()| LocalAiConfig { url, model }))
}

/// `http://` to `127.0.0.1`, `localhost` or `[::1]` (a port 1â€“65535, any plain path),
/// nothing else: no user info, no query or fragment, no backslash, no space or control byte
/// (each can make a client read another host than this check did), no other host, no https
/// (a loopback model has no certificate).
pub fn check_loopback(url: &str) -> Result<(), String> {
    let refuse = || Err(format!("{url}: only http://127.0.0.1, localhost or [::1]"));
    let Some(rest) = url.strip_prefix("http://") else {
        return refuse();
    };
    if rest
        .bytes()
        .any(|b| b <= b' ' || b == 0x7f || matches!(b, b'@' | b'\\' | b'?' | b'#'))
    {
        return refuse();
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = authority.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, port)) if port.is_empty() || port_ok(port) => format!("[{h}]"),
            _ => return refuse(),
        }
    } else {
        match authority.split_once(':') {
            Some((h, port)) if port_ok(&format!(":{port}")) => h.to_owned(),
            Some(_) => return refuse(),
            None => authority.to_owned(),
        }
    };
    if matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]"
    ) {
        Ok(())
    } else {
        refuse()
    }
}

fn port_ok(p: &str) -> bool {
    p.strip_prefix(':').is_some_and(|n| {
        n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u16>().is_ok_and(|p| p > 0)
    })
}

const SYSTEM: &str = "You turn one futures order typed by a trader into JSON. Reply with one \
JSON object and nothing else, with these string fields: symbol (product symbol such as MES, \
ES, NQ, MNQ, CL), side (buy or sell), kind (market, limit or stop), qty (whole number), \
entry_price (the limit or stop price exactly as typed, or null for market), stop_leg and \
target_leg (each either a price exactly as typed, a distance such as 10pt or 40t, or null). \
Copy numbers exactly; never compute prices. A price may also name an indicator or level \
listed under Chart (use its label or one of its names, with an offset such as VWAP - 2pt or \
2pt below VWAP; never its value). If the text is not exactly one new order, or it \
is negated or conditional, reply {\"error\":\"not an order\"}.";

/// The longest chart description sent (`ChartRefs::describe`).
pub const MAX_CHART: usize = 2000;

/// The chat request's JSON body.
#[cfg(test)]
pub fn request_body(model: &str, text: &str) -> String {
    request_body_on(model, text, "")
}

/// [`request_body`] with the chart's named prices (`chart_refs::ChartRefs::describe`, capped
/// at [`MAX_CHART`]) for the model to name, never to compute from.
pub fn request_body_on(model: &str, text: &str, chart: &str) -> String {
    let text: String = text.chars().take(MAX_TEXT).collect();
    let chart: String = chart.chars().take(MAX_CHART).collect();
    let system = if chart.trim().is_empty() {
        SYSTEM.to_owned()
    } else {
        format!("{SYSTEM}\n\n{chart}")
    };
    serde_json::json!({
        "model": model,
        "temperature": 0,
        "stream": false,
        "response_format": { "type": "json_object" },
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": text },
        ],
    })
    .to_string()
}

/// The order in a chat reply: the first message's content, as JSON (a code fence or words
/// around the object are tolerated). Every field must be there; no field is guessed.
pub fn parse_reply(body: &str) -> Result<ParsedOrderIntent, String> {
    #[derive(Deserialize)]
    struct Reply {
        choices: Vec<Choice>,
    }
    #[derive(Deserialize)]
    struct Choice {
        message: Message,
    }
    #[derive(Deserialize)]
    struct Message {
        content: String,
    }
    let reply: Reply =
        serde_json::from_str(body).map_err(|_| "the local model's reply isn't a chat answer")?;
    let content = reply
        .choices
        .first()
        .map(|c| c.message.content.as_str())
        .ok_or("the local model sent no answer")?;
    let (Some(start), Some(end)) = (content.find('{'), content.rfind('}')) else {
        return Err("the local model's answer has no order".into());
    };
    let json = content.get(start..=end).unwrap_or("");
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|_| "the local model's answer isn't JSON")?;
    if v.get("error").is_some() {
        return Err("the local model found no single order here".into());
    }
    // Numbers given as JSON numbers keep their text exactly as the model wrote it.
    let field = |k: &str| -> Option<String> {
        match v.get(k)? {
            serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    };
    let need = |k: &str| field(k).ok_or_else(|| format!("the local model's answer has no {k}"));
    Ok(ParsedOrderIntent {
        symbol: need("symbol")?,
        side: need("side")?,
        kind: need("kind")?,
        qty: need("qty")?,
        entry_price: field("entry_price"),
        stop_leg: field("stop_leg"),
        target_leg: field("target_leg"),
    })
}

/// Ask the model (blocking: run it on a background thread).
pub fn ask(cfg: &LocalAiConfig, text: &str, chart: &str) -> Result<ParsedOrderIntent, String> {
    check_loopback(&cfg.url)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .max_redirects(0)
        .proxy(None)
        .http_status_as_error(true)
        .user_agent(concat!("lines/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut resp = agent
        .post(&cfg.url)
        .header("Content-Type", "application/json")
        .send(request_body_on(&cfg.model, text, chart))
        .map_err(|e| format!("local model: {e}"))?;
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_REPLY)
        .read_to_string()
        .map_err(|e| format!("local model: {e}"))?;
    parse_reply(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_http_is_allowed() {
        for ok in [
            "http://127.0.0.1:11434/v1/chat/completions",
            "http://localhost:8080/v1/chat/completions",
            "http://LOCALHOST/v1",
            "http://[::1]:11434/v1/chat/completions",
            "http://127.0.0.1:65535/v1",
            "http://127.0.0.1:1",
        ] {
            assert_eq!(check_loopback(ok), Ok(()), "{ok}");
        }
        for bad in [
            "https://127.0.0.1:11434/v1",
            "http://example.com/v1",
            "http://127.0.0.1.example.com/v1",
            "http://user@127.0.0.1/v1",
            "http://localhost@evil.test/v1",
            "http://10.0.0.5:11434/v1",
            "http://[::2]/v1",
            "http://127.0.0.1:abc/v1",
            "ftp://127.0.0.1/",
            "http://127.0.0.1:11434/v1?x=1",
            "http://127.0.0.1:11434/v1#frag",
            "http://127.0.0.1:11434/v1\\foo",
            "http://127.0.0.1?@evil.com",
            "http://127.0.0.1\\@evil.com/v1",
            "http://127.0.0.1:0/v1",
            "http://127.0.0.1:99999/v1",
            "http://127.0.0.1:65536/v1",
            "http://127.0.0.1:/v1",
            "http://[::1]:0/v1",
            "http://127.0.0.1:11434/v1 x",
            "http://127.0.0.1:11434/v1\tx",
            "http://127.0.0.1:11434/v1\nx",
            "http://127.0.0.1:11434/v1\u{7f}",
        ] {
            assert!(check_loopback(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn config_is_off_by_default_and_checks_custom_urls() {
        assert_eq!(config(LocalAiMode::Off, None, None), None);
        assert_eq!(
            config(LocalAiMode::Ollama, None, None),
            Some(Ok(LocalAiConfig {
                url: OLLAMA_URL.into(),
                model: DEFAULT_MODEL.into()
            }))
        );
        assert!(matches!(
            config(LocalAiMode::Custom, None, None),
            Some(Err(_))
        ));
        assert!(matches!(
            config(LocalAiMode::Custom, Some("http://example.com/v1"), None),
            Some(Err(_))
        ));
    }

    #[test]
    fn a_reply_becomes_raw_strings_never_numbers_computed() {
        let body = serde_json::json!({
            "choices": [{ "message": { "content":
                "```json\n{\"symbol\":\"MES\",\"side\":\"buy\",\"kind\":\"limit\",\"qty\":10,\
                 \"entry_price\":\"7700\",\"stop_leg\":\"10pt\",\"target_leg\":\"10pt\"}\n```"
            }}]
        })
        .to_string();
        let p = parse_reply(&body).unwrap();
        assert_eq!(p.qty, "10");
        assert_eq!(p.entry_price.as_deref(), Some("7700"));
        assert_eq!(p.stop_leg.as_deref(), Some("10pt"));
        let refused = serde_json::json!({
            "choices": [{ "message": { "content": "{\"error\":\"not an order\"}" }}]
        })
        .to_string();
        assert!(parse_reply(&refused).is_err());
        assert!(parse_reply("not json").is_err());
        let missing = serde_json::json!({
            "choices": [{ "message": { "content": "{\"symbol\":\"MES\",\"side\":\"buy\"}" }}]
        })
        .to_string();
        assert!(parse_reply(&missing).is_err());
    }

    #[test]
    fn the_request_is_capped_and_asks_for_json() {
        let long = "x".repeat(MAX_TEXT * 2);
        let body: serde_json::Value = serde_json::from_str(&request_body("m", &long)).unwrap();
        assert_eq!(body["model"], "m");
        assert_eq!(
            body["messages"][1]["content"].as_str().unwrap().len(),
            MAX_TEXT
        );
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn the_charts_names_ride_in_the_system_prompt_capped() {
        let chart = format!(
            "Chart MES:\n- ETH VWAP = 6948.50 (names: vwap){}",
            "x".repeat(5000)
        );
        let body: serde_json::Value =
            serde_json::from_str(&request_body_on("m", "buy 2 mes at vwap", &chart)).unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with(SYSTEM));
        assert!(system.contains("ETH VWAP = 6948.50"));
        assert!(system.len() <= SYSTEM.len() + 2 + MAX_CHART);
        // No chart: the prompt as before.
        let plain: serde_json::Value = serde_json::from_str(&request_body("m", "x")).unwrap();
        assert_eq!(plain["messages"][0]["content"], SYSTEM);
    }
}
