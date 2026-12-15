//! User-enabled extension host. Project settings can select resources only after owner opt-in.
use crate::{catalog, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

pub fn settings() -> Result<Value> {
    catalog::read_json(&catalog::agent_dir()?.join("pi-rust.json"))
}
pub fn configure(engine: Option<&Path>) -> Result<()> {
    let value = match engine {
        Some(p) => {
            if !p.is_absolute() {
                return Err("supply an absolute path to the JavaScript engine".into());
            }
            let p = p.canonicalize()?;
            let result=command(&p).args(["--input-type=module","--eval","import {registerHooks,stripTypeScriptTypes} from 'node:module'; if (!registerHooks || !stripTypeScriptTypes) process.exit(1)"]).output()?;
            if !result.status.success() {
                return Err(
                    "choose Node.js 22.15+ with module hooks and TypeScript support".into(),
                );
            }
            json!({"enabled":true,"engine":p})
        }
        None => json!({"enabled":false}),
    };
    let file = catalog::agent_dir()?.join("pi-rust.json");
    catalog::update_file(&file, |config| {
        config["extensions"] = value;
        Ok(())
    })
}
fn command(path: &Path) -> Command {
    let mut command = Command::new(path);
    for name in [
        "NODE_OPTIONS",
        "NODE_PATH",
        "NODE_COMPILE_CACHE",
        "NODE_V8_COVERAGE",
        "NODE_REPL_EXTERNAL_MODULE",
    ] {
        command.env_remove(name);
    }
    command
}
fn module_path(p: &Path) -> Result<PathBuf> {
    if p.is_dir() {
        let entry = ["index.ts", "index.mts", "index.js", "index.mjs"]
            .into_iter()
            .map(|name| p.join(name))
            .find(|q| q.is_file())
            .ok_or_else(|| format!("no extension entry point in {}", p.display()))?;
        return Ok(entry.canonicalize()?);
    }
    if !p.is_file() {
        return Err(format!("extension file unavailable: {}", p.display()).into());
    }
    Ok(p.canonicalize()?)
}
fn discover(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut paths = vec![];
    for file in fs::read_dir(dir)? {
        let p = file?.path();
        if p.is_dir() {
            if let Ok(entry) = module_path(&p) {
                paths.push(entry)
            }
        } else if matches!(
            p.extension().and_then(|s| s.to_str()),
            Some("ts" | "mts" | "js" | "mjs")
        ) {
            paths.push(module_path(&p)?);
        }
    }
    paths.sort();
    Ok(paths)
}
pub struct UiRequest {
    pub method: String,
    pub args: Value,
    pub answer: mpsc::SyncSender<Value>,
}
struct Host {
    ui: Option<mpsc::Sender<UiRequest>>,
    mode: &'static str,
    process: Child,
    input: ChildStdin,
    output: mpsc::Receiver<String>,
    sequence: u64,
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
impl Host {
    fn open(engine: &Path, cwd: &Path) -> Result<Self> {
        if !engine.is_absolute() {
            return Err("configure an absolute extension engine path".into());
        }
        // Share the pinned terminal width table with opt-in extensions.
        let mut widths = Vec::new();
        for n in 0..=char::MAX as u32 {
            let width = char::from_u32(n)
                .and_then(unicode_width::UnicodeWidthChar::width)
                .unwrap_or(0);
            if widths.last().is_none_or(|&(_, w)| w != width) {
                widths.push((n, width));
            }
        }
        let tui = include_str!("../data/extension-tui.mjs")
            .replace("/* SCALAR_WIDTHS */", &serde_json::to_string(&widths)?);
        let script = include_str!("../data/extension-host.mjs")
            .replace(
                "/* NATIVE_EXTENSION_API */",
                &serde_json::to_string(include_str!("../data/extension-api.mjs"))?,
            )
            .replace("/* NATIVE_EXTENSION_TUI */", &serde_json::to_string(&tui)?);
        let mut process = command(engine)
            .args([
                "--no-global-search-paths",
                "--input-type=module",
                "--eval",
                &script,
            ])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = process.stdin.take().unwrap();
        let output = process.stdout.take().unwrap();
        let (tx, rx) = mpsc::sync_channel(8);
        std::thread::spawn(move || {
            for line in BufReader::new(output)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            process,
            input,
            output: rx,
            sequence: 0,
            ui: None,
            mode: "print",
        })
    }
    fn call(&mut self, mut request: Value) -> Result<Value> {
        self.sequence += 1;
        request["id"] = json!(self.sequence);
        if let Some(ctx) = request.get_mut("context") {
            ctx["hasUI"] = json!(self.ui.is_some());
            ctx["mode"] = json!(self.mode);
        }
        writeln!(self.input, "{request}")?;
        self.input.flush()?;
        let reply = loop {
            let line = match self.output.recv_timeout(Duration::from_secs(120)) {
                Ok(line) => line,
                Err(e) => {
                    let _ = self.process.kill();
                    let _ = self.process.wait();
                    return Err(format!("extension engine stopped responding: {e}").into());
                }
            };
            let reply: Value = serde_json::from_str(&line)?;
            if reply["id"] != self.sequence {
                return Err("invalid extension host response".into());
            }
            let Some(method) = reply["ui"].as_str() else {
                break reply;
            };
            let ui = self
                .ui
                .as_ref()
                .ok_or("no interactive terminal for extension UI request")?;
            let (answer, rx) = mpsc::sync_channel(1);
            ui.send(UiRequest {
                method: method.into(),
                args: reply["args"].clone(),
                answer,
            })
            .map_err(|_| "terminal closed")?;
            let value = rx.recv().map_err(|_| "terminal closed")?;
            writeln!(
                self.input,
                "{}",
                json!({"uiReply":reply["ticket"],"result":value})
            )?;
            self.input.flush()?;
        };
        if let Some(error) = reply["error"].as_str() {
            return Err(format!("extension: {error}").into());
        }
        Ok(reply["result"].clone())
    }
}
#[derive(Default)]
pub struct Extensions {
    host: Option<Host>,
    pub definitions: Vec<Value>,
    pub commands: Vec<Value>,
    events: BTreeSet<String>,
}
impl Extensions {
    pub fn attach_ui(&mut self, sender: mpsc::Sender<UiRequest>, mode: &'static str) {
        if let Some(host) = &mut self.host {
            host.ui = Some(sender);
            host.mode = mode;
        }
    }

    pub fn load(cwd: &Path, trusted: bool, disabled: bool, explicit: &[PathBuf]) -> Result<Self> {
        if disabled {
            return Ok(Self::default());
        }
        let config = settings()?;
        if config["extensions"]["enabled"] != true {
            if !explicit.is_empty() && !disabled {
                return Err("enable extensions inside pi-rust with /extensions enable /absolute/path/to/node before using -e".into());
            }
            return Ok(Self::default());
        }
        let mut files = discover(&catalog::agent_dir()?.join("extensions"))?;
        if trusted {
            files.extend(discover(&cwd.join(".pi/extensions"))?)
        }
        for file in explicit {
            files.push(module_path(&cwd.join(file))?);
        }
        let mut seen = BTreeSet::new();
        files.retain(|p| seen.insert(p.clone()));
        if files.is_empty() {
            return Ok(Self::default());
        }
        let path = config["extensions"]["engine"]
            .as_str()
            .ok_or("set an extension engine with /extensions enable /absolute/path/to/node")?;
        let mut host = Host::open(Path::new(path), cwd)?;
        let meta = host.call(json!({"op":"load","paths":files}))?;
        Ok(Self {
            host: Some(host),
            definitions: serde_json::from_value(meta["tools"].clone())?,
            commands: serde_json::from_value(meta["commands"].clone())?,
            events: serde_json::from_value(meta["events"].clone())?,
        })
    }
    pub fn interested(&self, name: &str) -> bool {
        self.events.contains(name)
    }
    pub fn event(&mut self, name: &str, mut event: Value, ctx: &Value) -> Result<Value> {
        if !self.interested(name) {
            return Ok(Value::Null);
        }
        event["type"] = json!(name);
        self.host
            .as_mut()
            .ok_or("extension host unavailable")?
            .call(json!({"op":"event","event":event,"context":ctx}))
    }
    pub fn tool(&mut self, name: &str, id: &Value, args: &Value, ctx: &Value) -> Result<Value> {
        self.host
            .as_mut()
            .ok_or("extension host unavailable")?
            .call(json!({"op":"tool","name":name,"callId":id,"args":args,"context":ctx}))
    }
    pub fn command(&mut self, name: &str, args: &str, ctx: &Value) -> Result<Value> {
        self.host
            .as_mut()
            .ok_or("extension host unavailable")?
            .call(json!({"op":"command","name":name,"args":args,"context":ctx}))
    }
    pub fn merged(&self, base: Vec<Value>) -> Vec<Value> {
        let mut tools = base;
        let mut indexes = BTreeMap::new();
        for (i, t) in tools.iter().enumerate() {
            if let Some(n) = t["function"]["name"].as_str() {
                indexes.insert(n.to_owned(), i);
            }
        }
        for t in &self.definitions {
            let name = t["function"]["name"].as_str().unwrap_or("");
            if let Some(&i) = indexes.get(name) {
                tools[i] = t.clone()
            } else {
                tools.push(t.clone())
            }
        }
        tools
    }
}
