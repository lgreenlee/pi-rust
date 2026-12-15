//! Pi v3 JSONL storage. Branch ancestry determines the active model transcript.
use crate::{catalog, now_ms, Result};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    env,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
pub fn uid() -> Result<String> {
    let mut b = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = b[6] & 15 | 64;
    b[8] = b[8] & 63 | 128;
    let h = b.iter().map(|b| format!("{b:02x}")).collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}
pub fn stamp(ms: u64) -> String {
    // Gregorian calendar decomposition from the civil-from-days algorithm.
    let sec = ms / 1000;
    let z = (sec / 86400) as i64 + 719468;
    let era = z / 146097;
    let d = z - era * 146097;
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let dy = d - (365 * y + y / 4 - y / 100);
    let m = (5 * dy + 2) / 153;
    let day = dy - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = y + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        sec / 3600 % 24,
        sec / 60 % 60,
        sec % 60,
        ms % 1000
    )
}
pub fn dir(cwd: &Path, over: Option<&Path>) -> Result<PathBuf> {
    Ok(if let Some(path) = over {
        path.into()
    } else if let Some(path) = env::var_os("PI_CODING_AGENT_SESSION_DIR") {
        path.into()
    } else {
        let slug = cwd
            .to_string_lossy()
            .trim_matches('/')
            .replace(['/', '\\', ':'], "-");
        catalog::agent_dir()?
            .join("sessions")
            .join(format!("--{slug}--"))
    })
}
pub fn list(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut paths = fs::read_dir(dir)?
        .filter_map(|p| p.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect::<Vec<_>>();
    paths.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
    Ok(paths)
}
pub fn resolve(dir: &Path, query: &str) -> Result<PathBuf> {
    let path = Path::new(query);
    if path.is_file() || query.contains('/') || query.ends_with(".jsonl") {
        return Ok(path.into());
    }
    let matches = list(dir)?
        .into_iter()
        .filter(|p| {
            p.file_stem()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(query))
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [p] => Ok(p.clone()),
        [] => Err("session not found".into()),
        _ => Err("ambiguous session id".into()),
    }
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 180
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}
pub(crate) type ContextEntry<'a> = (&'a Value, Cow<'a, Value>);

pub struct Session {
    pub header: Value,
    pub entries: Vec<Value>,
    pub leaf: Option<String>,
    pub path: Option<PathBuf>,
    file: Option<File>,
}
fn read_transcript(file: &File) -> Result<(Value, Vec<Value>)> {
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let header: Value = serde_json::from_str(&first)?;
    if header["type"] != "session" || header["version"].as_u64() != Some(3) {
        return Err("unsupported Pi session header; expected v3".into());
    }
    let mut entries = vec![];
    for line in reader.lines() {
        let line = line?;
        if !line.trim().is_empty() {
            entries.push(serde_json::from_str(&line)?);
        }
    }
    Ok((header, entries))
}
impl Session {
    pub fn open(cwd: &Path, path: Option<PathBuf>) -> Result<Self> {
        let mut entries = vec![];
        let mut header =
            json!({"type":"session","version":3,"id":uid()?,"timestamp":stamp(now_ms()),"cwd":cwd});
        let file = if let Some(p) = &path {
            if let Some(parent) = p.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .mode(0o600)
                .open(p)?;
            f.try_lock().map_err(|e| format!("session is busy: {e}"))?;
            if f.metadata()?.len() > 0 {
                (header, entries) = read_transcript(&f)?;
            } else {
                writeln!(f, "{header}")?;
            }
            Some(f)
        } else {
            None
        };
        let leaf = entries
            .last()
            .and_then(|v| v["id"].as_str())
            .map(String::from);
        Ok(Self {
            header,
            entries,
            leaf,
            path,
            file,
        })
    }
    pub fn record(&mut self, mut entry: Value) -> Result<()> {
        let id = uid()?;
        entry["id"] = json!(id);
        entry["parentId"] = json!(self.leaf);
        entry["timestamp"] = json!(stamp(now_ms()));
        if let Some(f) = &mut self.file {
            let mut data = serde_json::to_vec(&entry)?;
            data.push(b'\n');
            f.write_all(&data)?;
        }
        self.leaf = Some(id);
        self.entries.push(entry);
        Ok(())
    }
    pub fn message(&mut self, m: &Value) -> Result<()> {
        self.record(json!({"type":"message","message":m}))
    }
    pub fn branch(&mut self, id: &str) -> Result<()> {
        if !self.entries.iter().any(|e| e["id"] == id) {
            return Err("session entry not found".into());
        }
        self.leaf = Some(id.to_string());
        Ok(())
    }
    pub fn active(&self) -> Vec<&Value> {
        self.ancestry(self.leaf.as_deref())
    }
    fn ancestry(&self, leaf: Option<&str>) -> Vec<&Value> {
        let by_id: HashMap<_, _> = self
            .entries
            .iter()
            .filter_map(|e| Some((e["id"].as_str()?, e)))
            .collect();
        let mut seen = HashSet::new();
        let mut current = leaf;
        let mut out = vec![];
        while let Some(id) = current {
            if !seen.insert(id) {
                break;
            }
            let Some(e) = by_id.get(id) else { break };
            out.push(*e);
            current = e["parentId"].as_str();
        }
        out.reverse();
        out
    }
    pub fn fork(&self, dir: &Path, cwd: &Path, leaf: Option<&str>) -> Result<Self> {
        if leaf.is_some_and(|id| !self.entries.iter().any(|e| e["id"] == id)) {
            return Err("session entry not found".into());
        }
        let mut next = Self::open(cwd, None)?;
        if let Some(path) = &self.path {
            next.header["parentSession"] = json!(path);
        }
        next.entries = self.ancestry(leaf).into_iter().cloned().collect();
        next.leaf = leaf.map(str::to_owned);
        if self.path.is_some() {
            next.persist(dir)?;
        }
        Ok(next)
    }
    pub fn create(cwd: &Path, dir: &Path, persistent: bool) -> Result<Self> {
        Self::create_with_entries(cwd, dir, persistent, vec![])
    }

    pub fn create_with_entries(
        cwd: &Path,
        dir: &Path,
        persistent: bool,
        entries: Vec<Value>,
    ) -> Result<Self> {
        let mut session = Self::open(cwd, None)?;
        for entry in entries {
            session.record(entry)?;
        }
        if persistent {
            session.persist(dir)?;
        }
        Ok(session)
    }
    pub fn import(dir: &Path, source: &Path) -> Result<Self> {
        if !source.is_file() {
            return Err("choose an existing JSONL session".into());
        }
        let (header, entries) = read_transcript(&File::open(source)?)?;
        if header["cwd"]
            .as_str()
            .map(Path::new)
            .is_none_or(|p| !p.is_absolute() || !p.is_dir())
        {
            return Err("imported session working directory is unavailable".into());
        }
        if header["id"].as_str().is_none_or(|id| !valid_id(id)) {
            return Err("invalid session id".into());
        }
        let canonical = source.canonicalize()?;
        if canonical.parent()
            == Some(
                fs::canonicalize(dir)
                    .unwrap_or_else(|_| dir.into())
                    .as_path(),
            )
        {
            return Self::open(Path::new("."), Some(canonical));
        }
        let leaf = entries
            .last()
            .and_then(|e| e["id"].as_str())
            .map(str::to_owned);
        let mut session = Self {
            header,
            entries,
            leaf,
            path: None,
            file: None,
        };
        session.persist(dir)?;
        Ok(session)
    }
    pub fn open_id(cwd: &Path, dir: &Path, id: &str) -> Result<Self> {
        if !valid_id(id) {
            return Err("invalid session id".into());
        }
        for p in list(dir)? {
            let mut line = String::new();
            if BufReader::new(File::open(&p)?).read_line(&mut line)? > 0
                && serde_json::from_str::<Value>(&line).is_ok_and(|header| header["id"] == id)
            {
                return Self::open(cwd, Some(p));
            }
        }
        let mut session = Self::open(cwd, None)?;
        session.header["id"] = json!(id);
        session.persist(dir)?;
        Ok(session)
    }
    fn persist(&mut self, dir: &Path) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let id = self.header["id"].as_str().unwrap();
        let dest = dir.join(format!(
            "{}_{}.jsonl",
            stamp(now_ms()).replace(':', "-"),
            id
        ));
        let tmp = dir.join(format!(".{id}.tmp"));
        let mut f = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = (|| -> Result<()> {
            f.try_lock()?;
            writeln!(f, "{}", self.header)?;
            for entry in &self.entries {
                writeln!(f, "{entry}")?;
            }
            f.sync_all()?;
            fs::hard_link(&tmp, &dest)?;
            Ok(())
        })();
        fs::remove_file(&tmp)?;
        result?;
        self.file = Some(f);
        self.path = Some(dest);
        Ok(())
    }
    pub fn fork_before(&self, dir: &Path, cwd: &Path, entry_id: &str) -> Result<(Self, String)> {
        let entry = self
            .entries
            .iter()
            .find(|e| e["id"] == entry_id && e["message"]["role"] == "user")
            .ok_or("select a user message to fork")?;
        Ok((
            self.fork(dir, cwd, entry["parentId"].as_str())?,
            crate::wire::content(&entry["message"]),
        ))
    }
    /// The same edited, branch-local messages used for both inference and summarization.
    pub(crate) fn context_entries(&self) -> (Option<&Value>, Vec<ContextEntry<'_>>) {
        self.edited_entries(true)
    }

    pub(crate) fn full_history(&self) -> Vec<ContextEntry<'_>> {
        self.edited_entries(false).1
    }

    fn edited_entries(&self, use_checkpoint: bool) -> (Option<&Value>, Vec<ContextEntry<'_>>) {
        let entries = self.active();
        let checkpoint = entries
            .iter()
            .rposition(|e| use_checkpoint && e["type"] == "compaction");
        let mut begin = 0;
        let mut pinned = None;
        if let Some(i) = checkpoint {
            let record = entries[i];
            begin = record["firstKeptEntryId"]
                .as_str()
                .and_then(|id| entries.iter().position(|e| e["id"] == id))
                .unwrap_or(i + 1);
            if let Some(id) = record["preservedUserEntryId"].as_str() {
                pinned = entries[..begin]
                    .iter()
                    .copied()
                    .find(|e| e["id"] == id && e["message"]["role"] == "user");
            }
        }
        let edits: HashMap<_, _> = entries
            .iter()
            .filter(|e| e["type"] == "context_edit")
            .filter_map(|e| Some((e["targetId"].as_str()?, &e["replacement"])))
            .collect();
        let mut messages = Vec::new();
        for entry in pinned.into_iter().chain(entries[begin..].iter().copied()) {
            if entry["type"] == "message" {
                let message = edits
                    .get(entry["id"].as_str().unwrap_or(""))
                    .copied()
                    .unwrap_or(&entry["message"]);
                if !message.is_null() {
                    messages.push((entry, Cow::Borrowed(message)));
                }
            } else if entry["type"] == "branch_summary" {
                messages.push((
                    entry,
                    Cow::Owned(
                        json!({"role":"user","content":[{"type":"text","text":entry["summary"]}]}),
                    ),
                ));
            }
        }
        (checkpoint.map(|i| entries[i]), messages)
    }
    pub fn messages(&self) -> Vec<Value> {
        let (checkpoint, history) = self.context_entries();
        let mut messages = Vec::with_capacity(history.len() + usize::from(checkpoint.is_some()));
        if let Some(record) = checkpoint {
            messages.push(json!({"role":"user","content":[{"type":"text","text":record["summary"]}],"timestamp":0}));
        }
        messages.extend(history.into_iter().map(|(_, m)| m.into_owned()));
        messages
    }
    pub fn export(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        if let (Some(input), Ok(output)) = (&self.file, path.metadata()) {
            let source = input.metadata()?;
            if (source.dev(), source.ino()) == (output.dev(), output.ino()) {
                return Err("choose an output distinct from the session file".into());
            }
        }
        if path.extension().is_some_and(|e| e == "jsonl") {
            let mut bytes = Vec::new();
            for entry in std::iter::once(&self.header).chain(&self.entries) {
                serde_json::to_writer(&mut bytes, entry)?;
                bytes.push(b'\n');
            }
            return crate::tool::save(path, &bytes);
        }
        let mut transcript = String::new();
        for msg in self.messages() {
            let role = msg["role"].as_str().unwrap_or("");
            let content = msg["content"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|b| {
                            b["text"]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| b.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_else(|| msg["content"].as_str().unwrap_or("").into());
            transcript.push_str(&format!(
                "<h2>{}</h2><pre>{}</pre>\n",
                escape(role),
                escape(&content)
            ));
        }
        let serialized = serde_json::to_vec(
            &json!({"header":self.header,"entries":self.entries,"leafId":self.leaf}),
        )?;
        let data = crate::tool::base64(&serialized);
        crate::tool::save(path,format!("<!doctype html><meta charset=utf-8><title>Pi session</title><style>body{{max-width:80ch;margin:auto;font:16px system-ui}}pre{{white-space:pre-wrap}}</style>{transcript}<script id=\"session-data\" type=\"application/json\">{data}</script>").as_bytes())?;
        Ok(())
    }
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl Session {
    pub fn name(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| e["type"] == "session_info")
            .and_then(|e| e["name"].as_str())
    }
    /// A saved count describes exactly the request that produced it. An edit,
    /// checkpoint or subsequent model-visible message invalidates that reading.
    pub fn last_context_assistant(&self) -> Option<&Value> {
        for entry in self.active().into_iter().rev() {
            match entry["type"].as_str() {
                Some("compaction" | "context_edit" | "branch_summary" | "model_change") => break,
                Some("message") => {
                    let message = &entry["message"];
                    if message["role"] == "bashExecution" && message["excludeFromContext"] == true {
                        continue;
                    }
                    return (entry["carried"] != true && message["role"] == "assistant")
                        .then_some(message);
                }
                _ => {}
            }
        }
        None
    }
    pub fn stats(&self, window: u64) -> Value {
        let (mut user, mut assistant, mut calls, mut results, mut messages) = (0, 0, 0, 0, 0);
        let keys = ["input", "output", "cacheRead", "cacheWrite"];
        let mut tokens = [0u64; 4];
        let mut cost = 0.;
        for e in &self.entries {
            let m = &e["message"];
            let usage = if e["type"] == "message" {
                messages += 1;
                match m["role"].as_str() {
                    Some("user") => user += 1,
                    Some("assistant") => {
                        assistant += 1;
                        calls += m["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|b| b["type"] == "toolCall")
                            .count();
                    }
                    Some("toolResult") => results += 1,
                    _ => {}
                }
                &m["usage"]
            } else {
                &e["usage"]
            };
            if e["carried"] == true {
                continue;
            }
            for (i, k) in keys.iter().enumerate() {
                tokens[i] = tokens[i].saturating_add(usage[k].as_u64().unwrap_or(0));
            }
            cost += usage["cost"]["total"].as_f64().unwrap_or(0.);
        }
        let last = self
            .last_context_assistant()
            .and_then(|message| message["usage"]["totalTokens"].as_u64())
            .filter(|count| *count > 0);
        let mut value = json!({"sessionId":self.header["id"],"userMessages":user,"assistantMessages":assistant,"toolCalls":calls,"toolResults":results,"totalMessages":messages,
        "tokens":{"input":tokens[0],"output":tokens[1],"cacheRead":tokens[2],"cacheWrite":tokens[3],"total":tokens.iter().sum::<u64>()},"cost":cost,
        "contextUsage":{"tokens":last,"contextWindow":window,"percent":last.map(|n|n as f64*100./window.max(1) as f64)}});
        if let Some(path) = &self.path {
            value["sessionFile"] = json!(path)
        }
        value
    }
    pub fn tree(&self) -> Vec<Value> {
        let mut nodes: std::collections::HashMap<&str, Value> = std::collections::HashMap::new();
        let mut children: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for e in &self.entries {
            if let Some(id) = e["id"].as_str() {
                nodes.insert(id, json!({"entry":e,"children":[]}));
            }
        }
        for e in &self.entries {
            if e["type"] == "label" {
                if let Some(node) = e["targetId"].as_str().and_then(|id| nodes.get_mut(id)) {
                    node["label"] = e["label"].clone();
                    node["labelTimestamp"] = e["timestamp"].clone();
                }
            }
        }
        let mut roots = vec![];
        for e in &self.entries {
            if let Some(id) = e["id"].as_str() {
                if let Some(parent) = e["parentId"]
                    .as_str()
                    .filter(|p| *p != id && nodes.contains_key(p))
                {
                    children.entry(parent).or_default().push(id);
                } else {
                    roots.push(id);
                }
            }
        }
        let mut stack = roots
            .iter()
            .rev()
            .map(|&id| (id, false))
            .collect::<Vec<_>>();
        while let Some((id, done)) = stack.pop() {
            if let Some(kids) = children.get_mut(id) {
                if done {
                    let complete = kids
                        .iter()
                        .filter_map(|k| nodes.remove(k))
                        .collect::<Vec<_>>();
                    if let Some(n) = nodes.get_mut(id) {
                        n["children"] = complete.into();
                    }
                } else {
                    kids.sort_by(|a, b| {
                        nodes[a]["entry"]["timestamp"]
                            .as_str()
                            .cmp(&nodes[b]["entry"]["timestamp"].as_str())
                    });
                    stack.push((id, true));
                    stack.extend(kids.iter().rev().map(|&k| (k, false)));
                }
            }
        }
        roots.into_iter().filter_map(|k| nodes.remove(k)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned_request_survives_a_checkpoint_and_honors_branch_edits() {
        let mut session = Session::open(Path::new("."), None).unwrap();
        session
            .message(&json!({"role":"user","content":"original"}))
            .unwrap();
        let request = session.leaf.clone().unwrap();
        session
            .message(&json!({"role":"assistant","content":"old"}))
            .unwrap();
        let branch = session.leaf.clone().unwrap();
        session.record(json!({"type":"context_edit","targetId":request,"replacement":{"role":"user","content":"edited"}})).unwrap();
        session.record(json!({"type":"compaction","firstKeptEntryId":null,"preservedUserEntryId":request,"summary":"summary"})).unwrap();
        session
            .record(json!({"type":"branch_summary","summary":"later"}))
            .unwrap();
        let messages = session.messages();
        assert_eq!(
            messages
                .iter()
                .map(crate::wire::content)
                .collect::<Vec<_>>(),
            ["summary", "edited", "later"]
        );
        session
            .record(json!({"type":"context_edit","targetId":request,"replacement":null}))
            .unwrap();
        assert_eq!(session.messages().len(), 2);
        // Carry can read pre-checkpoint messages but must respect deletion.
        let full = session.full_history();
        assert_eq!(
            full.iter()
                .map(|(_, m)| crate::wire::content(m))
                .collect::<Vec<_>>(),
            ["old", "later"]
        );
        session.branch(&branch).unwrap();
        assert_eq!(session.messages()[0]["content"], "original");
    }

    #[test]
    fn fork_persists_original_ancestry_and_leaves_source_untouched() {
        let dir = std::env::temp_dir().join(uid().unwrap());
        let path = dir.join("original.jsonl");
        let mut source = Session::open(&dir, Some(path.clone())).unwrap();
        source
            .message(&json!({"role":"user","content":"first"}))
            .unwrap();
        let first = source.leaf.clone();
        source
            .message(&json!({"role":"assistant","content":"answer"}))
            .unwrap();
        source
            .message(&json!({"role":"user","content":"second"}))
            .unwrap();
        let (fork, text) = source
            .fork_before(&dir, &dir, source.leaf.as_deref().unwrap())
            .unwrap();
        assert_eq!(text, "second");
        assert_eq!(fork.header["parentSession"], json!(path));
        assert_eq!(fork.entries[0]["id"], json!(first));
        assert_eq!(fork.messages().len(), 2);
        let p = fork.path.clone();
        drop(fork);
        assert_eq!(Session::open(&dir, p).unwrap().messages().len(), 2);
        assert_eq!(source.messages().len(), 3);
        drop(source);
        fs::remove_dir_all(dir).unwrap();
    }
}
