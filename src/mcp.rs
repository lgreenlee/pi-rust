//! MCP support for servers explicitly configured by the owner or a trusted project.
use crate::{catalog, context::text, http::Cancel, tool::ToolResult, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct StdioClient {
    child: Child,
    input: ChildStdin,
    replies: mpsc::Receiver<String>,
    id: u64,
    timeout: Duration,
}
impl Drop for StdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl StdioClient {
    fn send(&mut self, msg: &Value) -> Result<()> {
        writeln!(self.input, "{msg}")?;
        self.input.flush()?;
        Ok(())
    }
    fn request(&mut self, method: &str, params: Value, cancel: &Cancel) -> Result<Value> {
        self.id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            if cancel.aborted() {
                self.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":self.id}}))?;
                return Err("aborted".into());
            }
            if Instant::now() >= deadline {
                return Err(format!("MCP timeout in {method}").into());
            }
            let line = match self.replies.recv_timeout(Duration::from_millis(100)) {
                Ok(l) => l,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err("MCP server disconnected".into()),
            };
            let msg: Value = serde_json::from_str(&line)?;
            if msg["method"] == "ping" {
                self.send(&json!({"jsonrpc":"2.0","id":msg["id"],"result":{}}))?;
                continue;
            }
            if msg["id"] != self.id {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(format!("MCP {method}: {err}").into());
            }
            return Ok(msg["result"].clone());
        }
    }
}
enum Server {
    Stdio(StdioClient),
    Http(crate::mcp_http::Client),
}
impl Server {
    fn request(&mut self, method: &str, params: Value, cancel: &Cancel) -> Result<Value> {
        match self {
            Self::Stdio(c) => c.request(method, params, cancel),
            Self::Http(c) => c.request(method, params, cancel),
        }
    }
    fn send(&mut self, msg: &Value) -> Result<()> {
        match self {
            Self::Stdio(c) => c.send(msg),
            Self::Http(c) => c.exchange(msg, &Cancel::default()).map(|_| ()),
        }
    }
}
#[derive(Default)]
pub struct Servers {
    codemode: bool,
    outputs: BTreeMap<String, Value>,
    servers: BTreeMap<String, Server>,
    direct: BTreeMap<String, (String, String, Value)>,
    deferred: BTreeMap<String, (String, String, Value)>,
    loaded: BTreeSet<String>,
}
pub fn matches(pattern: &str, name: &str) -> bool {
    let mut segments = pattern.split('*');
    let first = segments.next().unwrap();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut pieces = segments.peekable();
    if pieces.peek().is_none() {
        return rest.is_empty();
    }
    while let Some(piece) = pieces.next() {
        if pieces.peek().is_none() {
            return rest.ends_with(piece);
        }
        let Some((_, tail)) = rest.split_once(piece) else {
            return false;
        };
        rest = tail;
    }
    true
}
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Exposure {
    Hidden,
    Deferred,
    Direct,
}
fn exposure(value: &Value) -> Exposure {
    match value {
        Value::Null => Exposure::Deferred,
        Value::String(s) => match s.as_str() {
            "direct" => Exposure::Direct,
            "deferred" | "codemode" | "codemode-deferred" => Exposure::Deferred,
            _ => Exposure::Hidden,
        },
        _ => Exposure::Hidden,
    }
}
fn policy(cfg: &Value, name: &str) -> Exposure {
    let policies = &cfg["toolExposure"];
    if let Some(exact) = policies.get(name) {
        return exposure(exact);
    }
    policies
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(pattern, _)| matches(pattern, name))
        .map(|(_, v)| exposure(v))
        .min()
        .unwrap_or_else(|| exposure(&cfg["exposure"]))
}
impl Servers {
    pub fn open(cwd: &Path, project: bool) -> Result<Self> {
        let mut all = catalog::read_json(&catalog::agent_dir()?.join("mcp.json"))?["mcpServers"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        if project {
            for (n, v) in catalog::read_json(&cwd.join(".pi/mcp.json"))?["mcpServers"]
                .as_object()
                .into_iter()
                .flatten()
            {
                if !v.is_object() {
                    return Err(format!("invalid project MCP configuration for {n}").into());
                }
                if ["command", "url", "type"]
                    .iter()
                    .all(|k| v.get(k).is_none())
                {
                    if let Some(base) = all.get_mut(n) {
                        for field in ["enabled", "exposure", "toolExposure"] {
                            if let Some(value) = v.get(field) {
                                base[field] = value.clone();
                            }
                        }
                    }
                } else {
                    all.insert(n.clone(), v.clone());
                }
            }
        }
        let mut out = Self::default();
        for (name, cfg) in all {
            if cfg["enabled"] == false {
                continue;
            }
            if exposure(&cfg["exposure"]) == Exposure::Hidden
                && !cfg["toolExposure"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .any(|(_, v)| exposure(v) != Exposure::Hidden)
            {
                continue;
            }
            let mut s = if cfg["url"].is_string() {
                Server::Http(crate::mcp_http::Client::open(&cfg)?)
            } else {
                let cmd = cfg["command"]
                    .as_str()
                    .ok_or_else(|| format!("MCP server {name} needs a command or URL"))?;
                let mut c = Command::new(cmd);
                c.args(
                    cfg["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                )
                .current_dir(cwd.join(cfg["cwd"].as_str().unwrap_or(".")))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
                for (k, v) in cfg["env"].as_object().into_iter().flatten() {
                    if let Some(s) = v.as_str() {
                        c.env(k, s);
                    }
                }
                let mut child = c.spawn()?;
                let stdin = child.stdin.take().unwrap();
                let stdout = child.stdout.take().unwrap();
                let (tx, rx) = mpsc::sync_channel(16);
                std::thread::spawn(move || {
                    for l in BufReader::new(stdout)
                        .lines()
                        .map_while(std::result::Result::ok)
                    {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                });
                Server::Stdio(StdioClient {
                    child,
                    input: stdin,
                    replies: rx,
                    id: 0,
                    timeout: Duration::from_secs(
                        cfg["timeout"].as_u64().unwrap_or(60).clamp(1, 86400),
                    ),
                })
            };
            let ctl = Cancel::default();
            let info=s.request("initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"pi-rust","version":env!("CARGO_PKG_VERSION")}}),&ctl)?;
            s.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
            if !info["capabilities"]["tools"].is_null() {
                let mut next = Value::Null;
                loop {
                    let params = if next.is_null() {
                        json!({})
                    } else {
                        json!({"cursor":next})
                    };
                    let tools = s.request("tools/list", params, &ctl)?;
                    for t in tools["tools"].as_array().into_iter().flatten() {
                        let n = t["name"].as_str().ok_or("MCP tool has no name")?;
                        let entries = match policy(&cfg, n) {
                            Exposure::Direct => &mut out.direct,
                            Exposure::Deferred => &mut out.deferred,
                            Exposure::Hidden => continue,
                        };
                        let key = format!("mcp__{name}__{n}");
                        let def = json!({"type":"function","function":{"name":key,"description":t["description"].as_str().unwrap_or(""),"parameters":t["inputSchema"]}});
                        if let Some(schema) = t.get("outputSchema") {
                            out.outputs.insert(key.clone(), schema.clone());
                        }
                        entries.insert(key, (name.clone(), n.into(), def));
                    }
                    let new = tools["nextCursor"].clone();
                    if new.is_null() {
                        break;
                    }
                    if new == next {
                        return Err("repeated MCP tools cursor".into());
                    }
                    next = new;
                }
            }
            out.servers.insert(name, s);
        }
        Ok(out)
    }
    pub fn select(&mut self, allow: impl FnMut(&str) -> bool) {
        self.configure(false, allow);
    }
    pub fn configure(&mut self, codemode: bool, mut allow: impl FnMut(&str) -> bool) {
        self.codemode = codemode && allow("codemode");
        self.direct.retain(|n, _| allow(n));
        if self.codemode || allow("tool_search") {
            self.deferred.retain(|n, _| allow(n));
        } else {
            self.deferred.clear();
        }
        self.loaded.retain(|n| self.deferred.contains_key(n));
    }
    pub fn restore(&mut self, declarations: &Value) {
        self.loaded = declarations
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str())
            .filter(|n| self.deferred.contains_key(*n))
            .map(str::to_string)
            .collect();
    }
    pub fn definitions(&self) -> Vec<Value> {
        let mut defs = self
            .direct
            .values()
            .map(|(_, _, v)| v.clone())
            .collect::<Vec<_>>();
        if self.codemode {
            defs.push(
                serde_json::from_str(include_str!("../data/codemode.json"))
                    .expect("bundled tool schema"),
            );
        } else if !self.deferred.is_empty() {
            defs.push(
                serde_json::from_str(include_str!("../data/tool-search.json"))
                    .expect("bundled tool schema"),
            );
            defs.extend(self.loaded.iter().map(|n| self.deferred[n].2.clone()));
        }
        defs
    }
    pub fn contains(&self, name: &str) -> bool {
        self.direct.contains_key(name)
            || (self.codemode && name == "codemode")
            || (!self.codemode
                && (self.loaded.contains(name)
                    || (name == "tool_search" && !self.deferred.is_empty())))
    }
    pub(crate) fn catalog(&self) -> Vec<Value> {
        self.direct
            .iter()
            .chain(&self.deferred)
            .map(|(name, (_, _, v))| {
                let f = &v["function"];
                let mut info = json!({"name":name,"description":f["description"],"inputSchema":f["parameters"]});
                if let Some(schema) = self.outputs.get(name) {
                    info["outputSchema"] = schema.clone();
                }
                info
            })
            .collect()
    }
    pub(crate) fn discover(&self, query: &str) -> Value {
        let names = crate::tool_search::rank(
            query,
            self.direct
                .iter()
                .chain(&self.deferred)
                .map(|(n, (_, _, v))| (n.as_str(), v)),
            usize::MAX,
        );
        let mut catalog: BTreeMap<_, _> = self
            .catalog()
            .into_iter()
            .map(|v| (v["name"].as_str().unwrap().to_owned(), v))
            .collect();
        Value::Array(
            names
                .into_iter()
                .filter_map(|n| catalog.remove(&n))
                .collect(),
        )
    }
    pub(crate) fn nested(&mut self, name: &str, args: &Value, ctl: &Cancel) -> Result<Value> {
        if !self.codemode || !args.is_object() || ctl.aborted() {
            return Err("Invalid or cancelled codemode request".into());
        }
        let (server, tool, _) = self
            .direct
            .get(name)
            .or_else(|| self.deferred.get(name))
            .ok_or("Unavailable MCP tool")?;
        self.servers
            .get_mut(server)
            .ok_or("MCP server disconnected")?
            .request("tools/call", json!({"name":tool,"arguments":args}), ctl)
    }
    fn search(&mut self, args: &Value) -> Result<String> {
        let query = args["query"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("query must not be empty")?;
        let limit = match args.get("limit") {
            Some(v) => v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("limit must be a positive integer")?,
            None => 8,
        };
        let names = crate::tool_search::rank(
            query,
            self.deferred
                .iter()
                .filter(|(n, _)| !self.loaded.contains(*n))
                .map(|(n, (_, _, v))| (n.as_str(), v)),
            limit as usize,
        );
        if names.is_empty() {
            return Ok("No matching tools found.".into());
        }
        let mut lines = vec![format!(
            "Loaded {} tool{}. They are available from your next call:",
            names.len(),
            if names.len() == 1 { "" } else { "s" }
        )];
        for n in names {
            let description = self.deferred[&n].2["function"]["description"]
                .as_str()
                .unwrap_or_default();
            lines.push(format!(
                "- {n}: {}",
                description.trim().lines().next().unwrap_or_default()
            ));
            self.loaded.insert(n);
        }
        Ok(lines.join("\n"))
    }
    pub fn call(&mut self, n: &str, args: &Value, ctl: &Cancel) -> ToolResult {
        if n == "tool_search" && !self.deferred.is_empty() {
            let result = self.search(args);
            return ToolResult {
                error: result.is_err(),
                blocks: vec![text(result.unwrap_or_else(|e| e.to_string()))],
            };
        }
        let Some((server, name, _)) = self
            .direct
            .get(n)
            .or_else(|| self.deferred.get(n).filter(|_| self.loaded.contains(n)))
        else {
            return ToolResult {
                error: true,
                blocks: vec![text(format!("Unknown tool: {n}"))],
            };
        };
        match self.servers.get_mut(server).unwrap().request(
            "tools/call",
            json!({"name":name,"arguments":args}),
            ctl,
        ) {
            Ok(v) => ToolResult {
                blocks: v["content"].as_array().cloned().unwrap_or_default(),
                error: v["isError"] == true,
            },
            Err(e) => ToolResult {
                blocks: vec![text(e.to_string())],
                error: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_tools_remain_private_in_direct_mode() {
        let cfg = json!({"exposure":"direct","toolExposure":{"admin_*":"hidden","admin_read":"direct","*_erase":"hidden"}});
        assert!(policy(&cfg, "read") == Exposure::Direct);
        assert!(policy(&cfg, "admin_read") == Exposure::Direct);
        assert!(policy(&cfg, "admin_erase") == Exposure::Hidden);
        assert!(policy(&json!({}), "fallback") == Exposure::Deferred);
    }
}
