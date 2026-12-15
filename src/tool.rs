//! The coding tools execute with the user's ordinary filesystem and shell permissions.
use crate::{context::text, http::Cancel, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
pub const DEFAULT: &[&str] = &["read", "bash", "edit", "write"];
pub const BUILTINS: &[&str] = &[
    "read",
    "bash",
    "edit",
    "write",
    "grep",
    "find",
    "ls",
    "powershell",
];
const MAX: usize = 50 * 1024;
pub fn definitions(names: &[String]) -> Result<Vec<Value>> {
    let defs: Vec<Value> = serde_json::from_str(include_str!("../data/tools.json"))?;
    names
        .iter()
        .map(|n| {
            defs.iter()
                .find(|v| v["function"]["name"] == n.as_str())
                .cloned()
                .ok_or_else(|| format!("unknown tool: {n}").into())
        })
        .collect()
}
fn arg<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .ok_or_else(|| format!("expected string argument {k}").into())
}
fn location(cwd: &Path, p: &str) -> PathBuf {
    if p == "~" || p.starts_with("~/") {
        if let Ok(home) = crate::catalog::home() {
            return home.join(p.trim_start_matches('~').trim_start_matches('/'));
        }
    }
    cwd.join(p.strip_prefix('@').unwrap_or(p))
}
pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = *chunk.get(1).unwrap_or(&0) as u32;
        let c = *chunk.get(2).unwrap_or(&0) as u32;
        let x = a << 16 | b << 8 | c;
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i > chunk.len() {
                '='
            } else {
                T[((x >> shift) & 63) as usize] as char
            });
        }
    }
    out
}
pub fn image(path: &Path) -> Result<Option<Value>> {
    let mut f = File::open(path)?;
    let mut head = [0; 16];
    let n = f.read(&mut head)?;
    let h = &head[..n];
    let mime = if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if h.starts_with(&[255, 216, 255]) {
        "image/jpeg"
    } else if h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a") {
        "image/gif"
    } else if h.starts_with(b"RIFF") && h.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else if h.starts_with(b"BM") {
        "image/bmp"
    } else {
        return Ok(None);
    };
    Ok(Some(
        json!({"type":"image","mimeType":mime,"data":base64(&fs::read(path)?)}),
    ))
}
fn read(path: &Path, v: &Value) -> Result<Vec<Value>> {
    if let Some(img) = image(path)? {
        return Ok(vec![img]);
    }
    let offset = v["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = v["limit"].as_u64().unwrap_or(2000).min(2000) as usize;
    let mut input = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut n = 0;
    let mut truncated = false;
    loop {
        line.clear();
        let size = input
            .by_ref()
            .take((MAX + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        // A logical line can exceed the output bound, even before the requested offset.
        if n + 1 < offset {
            while line.last() != Some(&b'\n') && line.len() == MAX + 1 {
                line.clear();
                input
                    .by_ref()
                    .take((MAX + 1) as u64)
                    .read_until(b'\n', &mut line)?;
            }
            n += 1;
            continue;
        }
        if data.is_empty() && size > MAX {
            return Ok(vec![text(format!(
                "Line {} exceeds 50 KiB. Use bash to read a byte range.",
                n + 1
            ))]);
        }
        if n + 1 - offset >= limit || data.len() + size > MAX {
            truncated = true;
            break;
        }
        data.extend_from_slice(&line);
        n += 1;
    }
    let mut s = String::from_utf8_lossy(&data).into_owned();
    if truncated {
        s.push_str(&format!(
            "\n[Output truncated. Use offset={} to continue.]",
            n + 1
        ));
    }
    Ok(vec![text(s)])
}
// Keep the original offsets so a fuzzy match changes only the requested span.
fn fuzzy(text: &str) -> (String, Vec<usize>) {
    let mut out = String::new();
    let mut offsets = Vec::new();
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        for (at, c) in body.trim_end().char_indices() {
            let mapped = match c {
                '\u{2018}'..='\u{201b}' => '\'',
                '\u{201c}'..='\u{201f}' => '"',
                '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
                '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
                _ => c,
            };
            offsets.extend(std::iter::repeat_n(line_start + at, mapped.len_utf8()));
            out.push(mapped);
        }
        if line.ends_with('\n') {
            offsets.push(line_start + body.len());
            out.push('\n');
        }
        line_start += line.len();
    }
    offsets.push(text.len());
    (out, offsets)
}
fn span(content: &str, old: &str) -> Option<(usize, usize, bool)> {
    fn locate(s: &str, old: &str) -> Option<(usize, usize, bool)> {
        let first = old.chars().next()?;
        let start = s.find(old)?;
        Some((
            start,
            start + old.len(),
            s[start + first.len_utf8()..].contains(old),
        ))
    }
    if let Some(found) = locate(content, old) {
        return Some(found);
    }
    let (haystack, offsets) = fuzzy(content);
    let (needle, _) = fuzzy(old);
    let (start, end, duplicate) = locate(&haystack, &needle)?;
    Some((offsets[start], offsets[end], duplicate))
}
fn edit(path: &Path, v: &Value) -> Result<Vec<Value>> {
    let original = fs::read_to_string(path)?;
    let bom = original.starts_with('\u{feff}');
    let raw = original.strip_prefix('\u{feff}').unwrap_or(&original);
    let normalized = raw.replace("\r\n", "\n");
    let mut boundary = Vec::with_capacity(normalized.len() + 1);
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        boundary.push(i);
        i += if bytes[i..].starts_with(b"\r\n") {
            2
        } else {
            1
        };
    }
    boundary.push(raw.len());
    let items = if let Some(a) = v["edits"].as_array() {
        a.clone()
    } else {
        vec![v.clone()]
    };
    if items.is_empty() {
        return Err("edits must contain at least one replacement".into());
    }
    let mut replacements = vec![];
    for (index, e) in items.iter().enumerate() {
        let old = arg(e, "oldText")?.replace("\r\n", "\n");
        if old.is_empty() {
            return Err("oldText must be nonempty".into());
        }
        let (start, end, duplicate) = span(&normalized, &old)
            .ok_or_else(|| format!("Could not find edits[{index}] in {}.", path.display()))?;
        if duplicate {
            return Err(format!("Text for edits[{index}] must be unique.").into());
        }
        let new = arg(e, "newText")?.replace("\r\n", "\n");
        let new = if raw.contains("\r\n") {
            new.replace('\n', "\r\n")
        } else {
            new
        };
        replacements.push((boundary[start], boundary[end], new));
    }
    replacements.sort_by_key(|r| r.0);
    if replacements.windows(2).any(|r| r[0].1 > r[1].0) {
        return Err("edits overlap".into());
    }
    let mut output = raw.to_owned();
    for (from, to, new) in replacements.into_iter().rev() {
        output.replace_range(from..to, &new);
    }
    if bom {
        output.insert(0, '\u{feff}');
    }
    save(path, output.as_bytes())?;
    Ok(vec![text(format!(
        "Successfully replaced {} block(s) in {}.",
        items.len(),
        arg(v, "path")?
    ))])
}
pub(crate) fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let dest = if path.is_symlink() {
        fs::canonicalize(path)?
    } else {
        path.to_path_buf()
    };
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".pi-rust-{}", crate::session::uid()?));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(bytes)?;
        if let Ok(m) = dest.metadata() {
            f.set_permissions(m.permissions())?;
        }
        f.sync_all()?;
        fs::rename(&tmp, &dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
pub struct ToolResult {
    pub blocks: Vec<Value>,
    pub error: bool,
}
pub(crate) fn model_shell(
    name: &str,
    cwd: &Path,
    v: &Value,
    cancel: &Cancel,
    env: &[(&str, &str)],
    progress: &mut dyn FnMut(&[Value]),
) -> Result<ToolResult> {
    let raw = execute_program(name, cwd, v, cancel, env, &mut |tail, _| {
        if tail.is_empty() {
            progress(&[])
        } else {
            progress(&[text(tail)])
        }
    })?;
    let mut s = raw["output"].as_str().unwrap_or("").to_string();
    if let Some(path) = raw["fullOutputPath"].as_str() {
        s.push_str(&format!("\n[Full output: {path}]"));
    }
    if raw["cancelled"] == true {
        s.push_str(if cancel.aborted() {
            "\nCommand aborted"
        } else {
            "\nCommand timed out"
        });
    } else if raw["exitCode"] != 0 {
        s.push_str(&format!(
            "\nCommand exited with code {}",
            raw["exitCode"].as_i64().unwrap_or(1)
        ));
    }
    if s.is_empty() {
        s.push_str("(no output)");
    }
    Ok(ToolResult {
        error: raw["cancelled"] == true || raw["exitCode"] != 0,
        blocks: vec![text(s)],
    })
}
pub fn execute_shell(
    cwd: &Path,
    v: &Value,
    cancel: &Cancel,
    env: &[(&str, &str)],
    progress: &mut dyn FnMut(&str, &str),
) -> Result<Value> {
    execute_program("bash", cwd, v, cancel, env, progress)
}
fn execute_program(
    name: &str,
    cwd: &Path,
    v: &Value,
    cancel: &Cancel,
    env: &[(&str, &str)],
    progress: &mut dyn FnMut(&str, &str),
) -> Result<Value> {
    let cmd = arg(v, "command")?;
    let timeout = match v.get("timeout") {
        None => None,
        Some(t) => Some(Duration::try_from_secs_f64(
            t.as_f64().filter(|x| *x > 0.).ok_or("invalid timeout")?,
        )?),
    };
    let (mut input, output) = UnixStream::pair()?;
    input.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut process = if name == "powershell" {
        let supplied = std::env::var_os("PI_RUST_PWSH").map(PathBuf::from);
        let path=supplied.as_deref().filter(|p|p.is_absolute()).or_else(||[Path::new("/usr/bin/pwsh"),Path::new("/opt/microsoft/powershell/7/pwsh")].into_iter().find(|p|p.is_file())).ok_or("PowerShell is unavailable; configure the absolute pwsh executable with PI_RUST_PWSH")?;
        let mut c = Command::new(path);
        c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
        c
    } else {
        let mut c = Command::new("/bin/bash");
        c.arg("-c");
        c
    };
    for key in [
        "PI_SESSION_ID",
        "PI_SESSION_FILE",
        "PI_MODEL",
        "PI_PROVIDER",
        "PI_REASONING_LEVEL",
    ] {
        process.env_remove(key);
    }
    process.envs(env.iter().copied());
    process
        .arg(cmd)
        .current_dir(cwd)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(output.try_clone()?)))
        .stderr(Stdio::from(OwnedFd::from(output)));
    let mut child = process.spawn()?;
    drop(process);
    let start = Instant::now();
    let mut tail = Vec::new();
    let mut buf = [0u8; 8192];
    let mut spool = None;
    progress("", "");
    let stopped = loop {
        if cancel.aborted() || timeout.is_some_and(|t| start.elapsed() >= t) {
            break true;
        }
        match input.read(&mut buf) {
            Ok(0) => {
                if child.try_wait()?.is_some() {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(n) => {
                if spool.is_none() && tail.len() + n > MAX {
                    let p = std::env::temp_dir()
                        .join(format!("pi-rust-{}.log", crate::session::uid()?));
                    let mut f = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&p)?;
                    f.write_all(&tail)?;
                    spool = Some((p, f));
                }
                if let Some((_, f)) = &mut spool {
                    f.write_all(&buf[..n])?
                };
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > MAX {
                    tail.drain(..tail.len() - MAX);
                }
                progress(
                    &String::from_utf8_lossy(&tail),
                    &String::from_utf8_lossy(&buf[..n]),
                );
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(e) => return Err(e.into()),
        }
    };
    if stopped {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .status();
        let _ = child.kill();
    }
    let code = child.wait()?;
    let mut s = String::from_utf8_lossy(&tail).into_owned();
    let lines = s.lines().count();
    if lines > 2000 {
        if spool.is_none() {
            let path = std::env::temp_dir().join(format!("pi-rust-{}.log", crate::session::uid()?));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(&tail)?;
            spool = Some((path, file));
        }
        let start = s
            .match_indices('\n')
            .nth(lines - 2001)
            .map(|(i, _)| i + 1)
            .unwrap_or(0);
        s.drain(..start);
    }
    let mut result = json!({"output":s,"exitCode":code.code(),"cancelled":stopped,"truncated":spool.is_some()||lines>2000});
    if let Some((p, _)) = spool {
        result["fullOutputPath"] = json!(p);
    }
    Ok(result)
}
pub fn run(cwd: &Path, name: &str, args: &Value, cancel: &Cancel) -> ToolResult {
    let result = (|| -> Result<ToolResult> {
        if matches!(name, "bash" | "powershell") {
            return model_shell(name, cwd, args, cancel, &[], &mut |_| {});
        }
        let blocks = match name {
            "read" => read(&location(cwd, arg(args, "path")?), args)?,
            "write" => {
                save(
                    &location(cwd, arg(args, "path")?),
                    arg(args, "content")?.as_bytes(),
                )?;
                vec![text(format!(
                    "Successfully wrote to {}",
                    arg(args, "path")?
                ))]
            }
            "edit" => edit(&location(cwd, arg(args, "path")?), args)?,
            "ls" => {
                let p = location(cwd, args["path"].as_str().unwrap_or("."));
                let mut names = fs::read_dir(p)?
                    .map(|r| {
                        let f = r?;
                        let mut n = f.file_name().to_string_lossy().into_owned();
                        if f.file_type()?.is_dir() {
                            n.push('/');
                        }
                        Ok(n)
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                names.sort_by_key(|s| s.to_lowercase());
                names.truncate(args["limit"].as_u64().unwrap_or(500) as usize);
                vec![text(names.join("\n"))]
            }
            "find" | "grep" => search(cwd, name, args)?,
            _ => return Err(format!("unknown tool: {name}").into()),
        };
        Ok(ToolResult {
            blocks,
            error: false,
        })
    })();
    result.unwrap_or_else(|e| ToolResult {
        blocks: vec![text(e.to_string())],
        error: true,
    })
}
fn file_match(pattern: &str, file: &str) -> bool {
    fn component(p: &str, s: &str) -> bool {
        let chars = s.chars().collect::<Vec<_>>();
        let mut states = vec![false; chars.len() + 1];
        states[0] = true;
        for c in p.chars() {
            if c == '*' {
                for i in 1..states.len() {
                    states[i] |= states[i - 1]
                }
            } else {
                for i in (1..states.len()).rev() {
                    states[i] = states[i - 1] && (c == '?' || c == chars[i - 1]);
                }
                states[0] = false;
            }
        }
        states[chars.len()]
    }
    let pattern = pattern.trim_start_matches("./");
    if !pattern.contains('/') {
        return component(pattern, file.rsplit('/').next().unwrap_or(file));
    }
    let parts = file.split('/').collect::<Vec<_>>();
    let mut states = vec![false; parts.len() + 1];
    states[0] = true;
    for p in pattern.split('/') {
        if p == "**" {
            for i in 1..states.len() {
                states[i] |= states[i - 1]
            }
        } else {
            for i in (1..states.len()).rev() {
                states[i] = states[i - 1] && component(p, parts[i - 1]);
            }
            states[0] = false;
        }
    }
    states[parts.len()]
}
fn search(cwd: &Path, name: &str, v: &Value) -> Result<Vec<Value>> {
    let pattern = arg(v, "pattern")?;
    let path = location(cwd, v["path"].as_str().unwrap_or("."));
    let limit = v["limit"]
        .as_u64()
        .unwrap_or(if name == "grep" { 100 } else { 1000 }) as usize;
    // POSIX utilities live at fixed system paths. User-supplied patterns are passed as arguments.
    let mut cmd = if name == "grep" && Path::new("/usr/bin/rg").is_file() {
        let mut c = Command::new("/usr/bin/rg");
        c.args([
            "--no-config",
            "--hidden",
            "--no-heading",
            "--with-filename",
            "--line-number",
            "--color",
            "never",
            "--glob",
            "!.git",
        ]);
        if v["ignoreCase"] == true {
            c.arg("-i");
        }
        if v["literal"] == true {
            c.arg("-F");
        }
        if let Some(g) = v["glob"].as_str() {
            c.arg("--glob").arg(g);
        }
        if let Some(n) = v["context"].as_u64() {
            c.arg("--context").arg(n.to_string());
        }
        c.arg("-e")
            .arg(pattern)
            .arg("--")
            .arg(if path.is_dir() { Path::new(".") } else { &path });
        c
    } else if name == "find" && Path::new("/usr/bin/rg").is_file() {
        let mut c = Command::new("/usr/bin/rg");
        c.args(["--files", "--no-config", "--hidden", "--glob", "!.git"]);
        if !path.ancestors().any(|p| p.join(".git").exists()) {
            c.arg("--no-require-git");
        }
        c
    } else if name == "find" {
        let mut c = Command::new("/usr/bin/find");
        c.arg(&path).args(["-name", pattern]);
        c
    } else {
        let mut c = Command::new("/usr/bin/grep");
        c.args(["-rIn", "--exclude-dir=.git"]);
        if v["ignoreCase"] == true {
            c.arg("-i");
        }
        if v["literal"] == true {
            c.arg("-F");
        } else {
            c.arg("-E");
        }
        if let Some(g) = v["glob"].as_str() {
            c.arg(format!("--include={g}"));
        }
        if let Some(n) = v["context"].as_u64() {
            c.arg(format!("-C{n}"));
        }
        c.args(["-e", pattern, "--"]).arg(&path);
        c
    };
    let mut child = cmd
        .current_dir(if path.is_dir() { &path } else { cwd })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut out = String::new();
    let mut early = false;
    let mut matched = 0;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line?;
        if name == "find"
            && Path::new("/usr/bin/rg").is_file()
            && !file_match(pattern, line.trim_start_matches("./"))
        {
            continue;
        }
        if matched >= limit || out.len() + line.len() > MAX {
            early = true;
            break;
        }
        matched += 1;
        let prefix = format!("{}/", path.display());
        out.push_str(line.strip_prefix(&prefix).unwrap_or(&line));
        out.push('\n');
    }
    if early {
        let _ = child.kill();
    }
    let status = child.wait()?;
    if !(early || status.success() || status.code() == Some(1) && matches!(name, "grep" | "find")) {
        return Err(format!("{name} failed: {status}").into());
    }
    Ok(vec![text(out.trim_end_matches('\n'))])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recursive_file_patterns_match_root_and_nested_files() {
        assert!(file_match("src/**/*.rs", "src/lib.rs"));
        assert!(file_match("src/**/*.rs", "src/sub/main.rs"));
        assert!(!file_match("src/*.rs", "src/sub/main.rs"));
        assert!(file_match("?.rs", "src/a.rs"));
    }
    #[test]
    fn fuzzy_edit_keeps_adjacent_bytes() {
        let path = std::env::temp_dir().join(crate::session::uid().unwrap());
        fs::write(&path, "outside  \n“local”—value  \nother  \n").unwrap();
        edit(
            &path,
            &json!({"path":path,"edits":[{"oldText":"\"local\"-value","newText":"updated"}]}),
        )
        .unwrap();
        let output = fs::read_to_string(&path).unwrap();
        assert!(output.starts_with("outside  \nupdated"));
        assert!(output.ends_with("\nother  \n"));
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn edits_validate_every_match_before_writing_and_preserve_crlf() {
        let path = std::env::temp_dir().join(crate::session::uid().unwrap());
        let original = "\u{feff}one\r\ndos\r\nthree\r\n";
        fs::write(&path, original).unwrap();
        let overlap = json!({"path":path,"edits":[{"oldText":"dos","newText":"two"},{"oldText":"os","newText":"q"}]});
        assert!(edit(&path, &overlap).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let valid = json!({"path":path,"edits":[{"oldText":"one\ndos","newText":"uno\nzwei"}]});
        edit(&path, &valid).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}uno\r\nzwei\r\nthree\r\n"
        );
        fs::remove_file(path).unwrap();
    }
}
