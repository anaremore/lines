//! Minimal MCP / JSON-RPC 2.0 wire framing and internal IPC handshake (decision 0040).
//!
//! All messages on both stdio and the local IPC channel are single-line UTF-8 JSON frames
//! terminated by `\n`, strictly bounded to [`MAX_FRAME_BYTES`].

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// MCP protocol version advertised during `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-03-26";

/// Maximum single frame size (1 MiB) accepted on stdio or local IPC.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Standard JSON-RPC 2.0 error codes.
pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;

/// Internal IPC handshake sent by `lines mcp` as the very first frame on a new pipe/socket
/// connection, before any JSON-RPC traffic flows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeRequest {
    /// Hex-encoded 256-bit per-run session token from `<data_dir>/agent.token`.
    pub token: String,
    /// Client label (e.g. `"lines-mcp"`).
    pub client: String,
}

/// Internal IPC handshake response from the running `lines` process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Incoming JSON-RPC 2.0 request or notification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    /// Absent on notifications (which must not receive a response).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Outgoing JSON-RPC 2.0 response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl Response {
    pub fn ok(id: Value, result: Value) -> Self {
        Response {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Response {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Read one newline-delimited UTF-8 frame up to `max_bytes`. Returns `Ok(None)` on clean EOF.
///
/// Reads byte-by-byte in chunks via `fill_buf` so an adversarial peer sending gigabytes without
/// a newline cannot allocate past `max_bytes`.
pub async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await.context("read frame")?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > max_bytes {
                bail!("frame exceeds {max_bytes} bytes");
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        if buf.len() + available.len() > max_bytes {
            bail!("frame exceeds {max_bytes} bytes");
        }
        buf.extend_from_slice(available);
        let n = available.len();
        reader.consume(n);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let line = String::from_utf8(buf).context("frame is not valid UTF-8")?;
    Ok(Some(line))
}

/// Write one JSON value as a single newline-delimited frame and flush.
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).context("encode frame")?;
    if bytes.len() > MAX_FRAME_BYTES {
        bail!("outgoing frame exceeds {MAX_FRAME_BYTES} bytes");
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await.context("write frame")?;
    writer.flush().await.context("flush frame")?;
    Ok(())
}

/// Constant-time byte slice equality (used for session token verification).
pub fn eq_const_time(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn read_frame_reads_lines_and_rejects_oversized() {
        let data = b"{\"a\":1}\r\n{\"b\":2}\n";
        let mut r = BufReader::new(&data[..]);
        assert_eq!(
            read_frame(&mut r, 64).await.unwrap().as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(
            read_frame(&mut r, 64).await.unwrap().as_deref(),
            Some("{\"b\":2}")
        );
        assert_eq!(read_frame(&mut r, 64).await.unwrap(), None);

        let big = [b'x'; 128];
        let mut r = BufReader::new(&big[..]);
        assert!(read_frame(&mut r, 64).await.is_err());
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(eq_const_time(b"abcdef", b"abcdef"));
        assert!(!eq_const_time(b"abcdef", b"abcdeg"));
        assert!(!eq_const_time(b"abcdef", b"abcde"));
    }
}
