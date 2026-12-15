//! A disposable Linux worker. Only Rust can resolve a tool name to an MCP server.
use crate::{
    agent::{Agent, Cancel},
    context::text,
    tool::ToolResult,
    Result,
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

const FRAME: usize = 1024 * 1024;
const TIME: Duration = Duration::from_secs(60);

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn spawn() -> Result<Worker> {
    let node = PathBuf::from(std::env::var_os("HOME").ok_or("Missing HOME")?)
        .join(".local/share/pi-node/current/bin/node");
    if !node.is_file() {
        return Err("Codemode needs Pi's managed Node runtime".into());
    }
    let mut cmd = Command::new("/usr/bin/prlimit");
    cmd.env_clear()
        .current_dir("/")
        .args([
            "--as=2147483648",
            "--",
            "/usr/bin/bwrap",
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--new-session",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--ro-bind",
        ])
        .arg(node)
        .arg("/node");
    for path in [
        "/lib/x86_64-linux-gnu/libdl.so.2",
        "/lib/x86_64-linux-gnu/libstdc++.so.6",
        "/lib/x86_64-linux-gnu/libm.so.6",
        "/lib/x86_64-linux-gnu/libgcc_s.so.1",
        "/lib/x86_64-linux-gnu/libpthread.so.0",
        "/lib/x86_64-linux-gnu/libc.so.6",
        "/lib64/ld-linux-x86-64.so.2",
    ] {
        cmd.args(["--ro-bind", path, path]);
    }
    Ok(Worker(
        cmd.args([
            "--remount-ro",
            "/",
            "/node",
            "--jitless",
            "--max-old-space-size=256",
            "-e",
            include_str!("codemode.js"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?,
    ))
}

fn execute(
    code: &str,
    catalog: Value,
    ctl: &Cancel,
    mut dispatch: impl FnMut(Value) -> Result<Value>,
) -> Result<String> {
    let mut worker = spawn()?;
    let mut input = worker.0.stdin.take().unwrap();
    let mut reader = BufReader::new(worker.0.stdout.take().unwrap());
    let (tx, rx) = mpsc::sync_channel::<Value>(1);
    let (frames, events) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        for reply in rx {
            if writeln!(input, "{reply}").is_err() {
                break;
            }
            let mut line = Vec::new();
            if reader
                .by_ref()
                .take((FRAME + 1) as u64)
                .read_until(b'\n', &mut line)
                .is_err()
                || line.is_empty()
                || frames.send(line).is_err()
            {
                break;
            }
        }
    });
    let mut reply = json!({"code":code,"catalog":catalog});
    loop {
        tx.send(reply)?;
        let line = loop {
            if ctl.aborted() {
                return Err("Codemode cancelled or timed out".into());
            }
            match events.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => break line,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => {
                    return Err(
                        "Codemode worker stopped. Check Bubblewrap, Node and memory limits.".into(),
                    )
                }
            }
        };
        if line.len() > FRAME {
            return Err("Codemode frame exceeds 1 MiB. Reduce the result.".into());
        }
        let frame: Value = serde_json::from_slice(&line)?;
        if frame["done"] == true {
            let output = frame["output"].as_str().unwrap_or_default();
            if let Some(error) = frame["error"].as_str() {
                return Err(format!("{output}\nScript error: {error}").into());
            }
            return Ok(output.to_owned());
        }
        reply = match dispatch(frame) {
            Ok(value) => json!({"value":value}),
            Err(error) => json!({"error":error.to_string()}),
        };
    }
}

impl Agent {
    pub(crate) fn codemode(
        &mut self,
        parent: &Value,
        args: &Value,
        cancel: &Cancel,
        notify: &mut dyn FnMut(Value),
    ) -> ToolResult {
        let ctl = cancel.with_deadline(Instant::now() + TIME);
        let catalog = self.mcp.catalog();
        let result = match args["code"].as_str() {
            Some(code) => execute(code, json!(catalog), &ctl, |request| {
                self.script_request(parent, &catalog, request, &ctl, notify)
            }),
            None => Err("Expected JavaScript code".into()),
        };
        ToolResult {
            error: result.is_err(),
            blocks: vec![text(result.unwrap_or_else(|e| e.to_string()))],
        }
    }

    fn script_request(
        &mut self,
        parent: &Value,
        catalog: &[Value],
        request: Value,
        ctl: &Cancel,
        notify: &mut dyn FnMut(Value),
    ) -> Result<Value> {
        if let Some(query) = request["search"].as_str() {
            return Ok(self.mcp.discover(query));
        }
        let name = request["name"].as_str().ok_or("Missing tool name")?;
        if !catalog.iter().any(|v| v["name"] == name) || !request["args"].is_object() {
            return Err("Unavailable MCP tool or invalid arguments".into());
        }
        let id = crate::session::uid()?;
        let decision = self.hook("tool_call",json!({"parentToolCallId":parent,"toolCallId":id,"toolName":name,"input":request["args"]}),true)?;
        if decision["block"] == true {
            return Err(decision["reason"]
                .as_str()
                .unwrap_or("MCP call blocked")
                .to_owned()
                .into());
        }
        let input = decision.get("input").unwrap_or(&request["args"]);
        let start = json!({"type":"tool_execution_start","parentToolCallId":parent,"toolCallId":id,"toolName":name,"args":input});
        self.hook("tool_execution_start", start.clone(), true)?;
        notify(start);
        let response = self.mcp.nested(name, input, ctl);
        let mut value = match &response {
            Ok(v) => v.clone(),
            Err(e) => json!({"isError":true,"content":[text(e.to_string())]}),
        };
        let update = self.hook("tool_result", json!({"parentToolCallId":parent,"toolCallId":id,"toolName":name,"input":input,"content":value["content"],"isError":value["isError"]==true,"details":value["structuredContent"]}),true)?;
        if let Some(content) = update.get("content") {
            // Do not leak the original structured data after a hook rewrites content.
            value = json!({"content":content, "isError":value["isError"]==true});
        }
        if let Some(data) = update.get("details") {
            value["structuredContent"] = data.clone();
        }
        if let Some(err) = update.get("isError") {
            value["isError"] = err.clone();
        }
        let end = json!({"type":"tool_execution_end","parentToolCallId":parent,"toolCallId":id,"toolName":name,"result":value,"isError":value["isError"]==true});
        self.hook("tool_execution_end", end.clone(), true)?;
        notify(end);
        response?;
        Ok(value)
    }
}
