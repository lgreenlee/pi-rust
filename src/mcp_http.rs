//! Streamable HTTP MCP. TLS uses the host's curl and trust store.
use crate::{agent::Cancel, Result};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
pub(crate) struct Client {
    url: String,
    headers: Vec<String>,
    session: Option<String>,
    protocol: String,
    timeout: u64,
    id: u64,
}
fn quoted(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t")
    )
}
const MAX_BODY: usize = 32 * 1024 * 1024;
fn line(input: &mut impl BufRead, limit: usize) -> Result<String> {
    let mut buf = String::new();
    input.take(limit as u64 + 1).read_line(&mut buf)?;
    if buf.len() > limit {
        return Err("MCP response line too large".into());
    }
    Ok(buf)
}
fn response(reader: impl Read, id: Option<&Value>) -> Result<(Option<String>, Value)> {
    let mut input = BufReader::new(reader);
    let mut session = None;
    let mut sse = false;
    loop {
        let status = line(&mut input, 8192)?;
        let code = status
            .split_ascii_whitespace()
            .nth(1)
            .ok_or("MCP HTTP response has no status")?
            .parse::<u16>()?;
        let mut size = 0;
        loop {
            let line = line(&mut input, 65536 - size)?;
            let n = line.len();
            size += n;
            if size > 65536 || n == 0 {
                return Err("invalid MCP HTTP headers".into());
            }
            if line.trim_end().is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("mcp-session-id") {
                    session = Some(v.trim().into());
                }
                if k.eq_ignore_ascii_case("content-type") {
                    sse = v
                        .trim()
                        .split(';')
                        .next()
                        .is_some_and(|s| s.eq_ignore_ascii_case("text/event-stream"));
                }
            }
        }
        if (100..200).contains(&code) {
            continue;
        }
        if !(200..300).contains(&code) {
            return Err(format!("MCP HTTP status {code}").into());
        }
        break;
    }
    let Some(id) = id else {
        return Ok((session, Value::Null));
    };
    if sse {
        let mut data = String::new();
        loop {
            let raw = line(&mut input, MAX_BODY - data.len())?;
            if raw.is_empty() {
                break;
            }
            let line = raw.trim_end_matches(['\n', '\r']);
            if line.is_empty() && !data.is_empty() {
                let v: Value = serde_json::from_str(data.trim_end())?;
                if v["id"] == *id {
                    return Ok((session, v));
                }
                data.clear();
            } else if let Some(s) = line.strip_prefix("data:") {
                data.push_str(s.trim_start());
                data.push('\n');
                if data.len() > 32 * 1024 * 1024 {
                    return Err("MCP response too large".into());
                }
            }
        }
        return Err("MCP stream ended without a result".into());
    }
    let mut body = vec![];
    input.take(32 * 1024 * 1024 + 1).read_to_end(&mut body)?;
    if body.len() > 32 * 1024 * 1024 {
        return Err("MCP response too large".into());
    }
    let v: Value = serde_json::from_slice(&body)?;
    if v["id"] != *id {
        return Err("MCP response id mismatch".into());
    }
    Ok((session, v))
}
impl Client {
    pub(crate) fn open(cfg: &Value) -> Result<Self> {
        let url = cfg["url"].as_str().ok_or("MCP url required")?;
        if url.chars().any(char::is_control)
            || !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err("MCP requires an HTTP or HTTPS URL".into());
        }
        let mut headers = vec![];
        for (k, v) in cfg["headers"].as_object().into_iter().flatten() {
            if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err("invalid MCP header name".into());
            }
            let s = v.as_str().ok_or("invalid MCP header value")?;
            let mut expanded = String::new();
            let mut rest = s;
            while let Some((head, after)) = rest.split_once("${") {
                expanded.push_str(head);
                let (envkey, tail) = after
                    .split_once('}')
                    .ok_or("unterminated environment variable")?;
                expanded.push_str(&std::env::var(envkey)?);
                rest = tail
            }
            expanded.push_str(rest);
            if expanded.chars().any(char::is_control) {
                return Err("invalid MCP header value".into());
            }
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "host" | "transfer-encoding" | "content-length" | "mcp-session-id"
            ) {
                return Err("reserved MCP HTTP header".into());
            }
            headers.push(format!("{k}: {expanded}"));
        }
        Ok(Self {
            url: url.into(),
            headers,
            session: None,
            protocol: "2025-06-18".into(),
            timeout: cfg["timeout"].as_u64().unwrap_or(60).clamp(1, 86400),
            id: 0,
        })
    }
    pub(crate) fn exchange(&mut self, msg: &Value, cancel: &Cancel) -> Result<Value> {
        let mut config = format!(
            "url = {}\ndata-binary = {}\n",
            quoted(&self.url),
            quoted(&msg.to_string())
        );
        for h in self.headers.iter().chain([
            &"Content-Type: application/json".to_string(),
            &"Accept: application/json, text/event-stream".to_string(),
            &format!("MCP-Protocol-Version: {}", self.protocol),
        ]) {
            config += &format!("header = {}\n", quoted(h));
        }
        if let Some(session) = &self.session {
            config += &format!(
                "header = {}\n",
                quoted(&format!("Mcp-Session-Id: {session}"))
            );
        }
        let mut proc = Command::new("/usr/bin/curl")
            .args([
                "--disable",
                "--globoff",
                "--no-buffer",
                "--silent",
                "--show-error",
                "--suppress-connect-headers",
                "--include",
                "--proto",
                "=http,https",
                "--noproxy",
                "*",
                "--max-time",
                &self.timeout.to_string(),
                "--config",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let outcome = (|| -> Result<_> {
            proc.stdin.take().unwrap().write_all(config.as_bytes())?;
            let stdout = proc.stdout.take().unwrap();
            let id = msg.get("id").cloned();
            let (tx, rx) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = tx.send(response(stdout, id.as_ref()));
            });
            loop {
                if cancel.aborted() {
                    return Err("aborted".into());
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(r) => return r,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return Err("HTTP MCP reader stopped".into()),
                }
            }
        })();
        let _ = proc.kill();
        let _ = proc.wait();
        let (session, reply) = outcome?;
        if let Some(s) = session {
            if s.chars().any(char::is_control) {
                return Err("invalid MCP session id".into());
            }
            self.session = Some(s);
        }
        if let Some(err) = reply.get("error") {
            return Err(format!("MCP: {err}").into());
        }
        let result = reply["result"].clone();
        if msg["method"] == "initialize" {
            if let Some(proto) = result["protocolVersion"].as_str() {
                if !proto.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                    return Err("invalid MCP protocol version".into());
                }
                self.protocol = proto.into();
            }
        }
        Ok(result)
    }
    pub(crate) fn request(
        &mut self,
        method: &str,
        params: Value,
        cancel: &Cancel,
    ) -> Result<Value> {
        self.id += 1;
        self.exchange(
            &json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}),
            cancel,
        )
    }
}
