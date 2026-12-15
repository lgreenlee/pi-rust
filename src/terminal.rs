//! A terminal editor with a single stdin owner across prompts and streaming turns.
mod keys;
mod mouse;
mod view;
use pi_rust::{
    agent::{Agent, Control},
    Result,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};
use termion::raw::{IntoRawMode, RawTerminal};
pub use view::discover_themes;
use view::{clip, safe, View};

const BUILTINS: &[(&str, &str)] = &[
    ("settings", "Open settings menu"),
    (
        "model",
        "<provider/model> — Select model (opens selector UI)",
    ),
    ("tree", "Navigate session tree (switch branches)"),
    ("thinking", "<level> — Set thinking level"),
    ("scoped-models", "Enable/disable models for Ctrl+P cycling"),
    ("export", "Export session to HTML or JSONL"),
    ("import", "Import a JSONL session"),
    ("copy", "Copy last agent message to clipboard"),
    ("name", "Set session display name"),
    ("session", "Show session info and stats"),
    ("changelog", "Show changelog entries"),
    ("hotkeys", "Show all keyboard shortcuts"),
    ("fork", "Create a new fork from a previous user message"),
    ("clone", "Duplicate the current session"),
    ("trust", "Save project trust decision"),
    ("login", "Configure local provider authentication"),
    ("logout", "Remove provider authentication"),
    ("new", "Start a new session"),
    (
        "carry",
        "Carry the last turn and relevant earlier context into a new session",
    ),
    ("clear", "Clear context and start an empty session"),
    ("compact", "Compact the session context"),
    ("resume", "Resume another session"),
    ("reload", "Reload project resources"),
    ("quit", "Quit pi-rust"),
    ("mcp", "Manage MCP servers"),
    ("llama", "Manage a local llama.cpp server"),
    ("extensions", "Manage local extension execution"),
    ("help", "List available commands"),
];
enum Input {
    Submit(String, bool),
    Abort,
    Exit,
    Shortcut(&'static str),
    None,
}
pub struct Editor {
    terminal: RawTerminal<io::Stdout>,
    keys: keys::Bindings,
    clipboard: String,
    undo: VecDeque<(Vec<char>, usize)>,
    pub view: View,
    pub themes: view::Themes,
    fullscreen: bool,
    cwd: std::path::PathBuf,
    last_rows: Vec<String>,
    size: (usize, usize),
    drawn: bool,
    custom_rows: Option<Vec<String>>,
    overlay: Option<(usize, usize, usize, usize)>,
    save_default: Option<&'static str>,
    saved_default: bool,
    dialog: Option<(String, Vec<String>, usize, String)>,
    suggestions: Vec<(String, String)>,
    selected: usize,
    suppress_menu: bool,
    secret_label: Option<String>,
    ui_tx: mpsc::Sender<pi_rust::extensions::UiRequest>,
    ui_rx: mpsc::Receiver<pi_rust::extensions::UiRequest>,
    statuses: std::collections::BTreeMap<String, String>,
    widgets: std::collections::BTreeMap<String, (bool, Vec<String>)>,
    dialog_deadline: Option<Instant>,
    last_clear: Option<Instant>,
    exit_transcript: bool,
    max_visible: usize,
    bytes: Receiver<u8>,
    request: mpsc::Sender<()>,
    mouse_capture: bool,
    mouse: mouse::Mouse,
    reading: bool,
    pushed_byte: Option<u8>,
    line: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_pos: usize,
    utf8: Vec<u8>,
    pending: VecDeque<String>,
    closed: bool,
}
fn dimensions() -> (usize, usize) {
    let (w, h) = termion::terminal_size_fd(&io::stdout()).unwrap_or((80, 24));
    (
        (if w == 0 { 80 } else { w as usize }).clamp(1, 2048),
        (if h == 0 { 24 } else { h as usize }).clamp(1, 1024),
    )
}
impl Drop for Editor {
    fn drop(&mut self) {
        let _ = write!(
            self.terminal,
            "\x1b[0m\x1b[?7h\x1b[?25h\x1b[?2004l\x1b[?1002l\x1b[?1006l"
        );
        if self.fullscreen {
            let _ = write!(self.terminal, "\x1b[?1049l");
            if self.exit_transcript {
                for line in self.view.exit_text(self.size.0) {
                    let _ = write!(self.terminal, "{line}\r\n");
                }
            }
        } else {
            let _ = write!(self.terminal, "\r\n");
        }
        let _ = self.terminal.flush();
    }
}
impl Editor {
    pub fn open(
        agent: &Agent,
        settings: &Value,
        themes: view::Themes,
        fullscreen: bool,
        providers: bool,
    ) -> Result<Self> {
        let keys = keys::Bindings::load()?;
        let mut view = View::new(agent, settings, &themes, providers);
        view.set_bindings(&keys);
        let mut terminal = io::stdout().into_raw_mode()?;
        if fullscreen {
            write!(terminal, "\x1b[?1049h\x1b[H\x1b[2J\x1b[?1002h\x1b[?1006h")?;
        }
        write!(terminal, "\x1b[?2004h\x1b[?25l\x1b[?7l")?;
        terminal.flush()?;
        let (tx, bytes) = mpsc::sync_channel(1);
        let (request, requests) = mpsc::channel();
        std::thread::spawn(move || {
            let mut input = io::stdin().lock();
            while requests.recv().is_ok() {
                let mut byte = [0u8; 1];
                if input.read_exact(&mut byte).is_err() || tx.send(byte[0]).is_err() {
                    break;
                }
            }
        });
        let (ui_tx, ui_rx) = mpsc::channel();
        Ok(Self {
            terminal,
            keys,
            clipboard: String::new(),
            undo: VecDeque::new(),
            view,
            themes,
            fullscreen,
            cwd: agent.cwd.clone(),
            last_rows: vec![],
            size: dimensions(),
            drawn: false,
            custom_rows: None,
            overlay: None,
            save_default: None,
            saved_default: false,
            dialog: None,
            selected: 0,
            suppress_menu: false,
            suggestions: Self::commands(agent),
            secret_label: None,
            ui_tx,
            ui_rx,
            statuses: Default::default(),
            widgets: Default::default(),
            dialog_deadline: None,
            last_clear: None,
            exit_transcript: settings["fullscreenExitOutput"].as_str() != Some("none"),
            max_visible: settings["autocompleteMaxVisible"]
                .as_u64()
                .unwrap_or(5)
                .clamp(1, 20) as usize,
            bytes,
            request,
            mouse_capture: fullscreen,
            mouse: mouse::Mouse::default(),
            reading: false,
            pushed_byte: None,
            line: vec![],
            cursor: 0,
            history: vec![],
            history_pos: 0,
            utf8: vec![],
            pending: VecDeque::new(),
            closed: false,
        })
    }
    fn read_byte(
        &mut self,
        timeout: Option<Duration>,
    ) -> std::result::Result<u8, RecvTimeoutError> {
        if let Some(c) = self.pushed_byte.take() {
            return Ok(c);
        }
        if !self.reading {
            self.request
                .send(())
                .map_err(|_| RecvTimeoutError::Disconnected)?;
            self.reading = true;
        }
        let result = match timeout {
            None => self
                .bytes
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
            Some(t) => self.bytes.recv_timeout(t),
        };
        if result.is_ok() {
            self.reading = false
        }
        result
    }
    fn external_editor(&mut self) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("pi-prompt-{}.md", pi_rust::session::uid()?));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let result = (|| -> Result<()> {
            file.write_all(self.line.iter().collect::<String>().as_bytes())?;
            drop(file);
            self.terminal.suspend_raw_mode()?;
            if self.fullscreen {
                print!("\x1b[?1049l");
            }
            print!("\x1b[?25h\x1b[?7h\x1b[?1002l\x1b[?1006l");
            print!("\x1b[?2004l");
            io::stdout().flush()?;
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".into());
            let mut args = editor.split_whitespace();
            let status = Command::new(args.next().unwrap_or("vi"))
                .args(args)
                .arg(&path)
                .status();
            self.terminal.activate_raw_mode()?;
            if self.fullscreen {
                print!("\x1b[?1049h\x1b[H\x1b[2J");
            }
            print!("\x1b[?25l\x1b[?7l");
            if self.mouse_capture {
                print!("\x1b[?1002h\x1b[?1006h");
            }
            self.last_rows.clear();
            self.drawn = false;
            print!("\x1b[?2004h");
            if !status?.success() {
                return Err("editor exited unsuccessfully".into());
            }
            self.line = std::fs::read_to_string(&path)?
                .trim_end_matches('\n')
                .chars()
                .collect();
            self.cursor = self.line.len();
            Ok(())
        })();
        let _ = std::fs::remove_file(path);
        result
    }
    pub fn secret(&mut self, label: &str) -> Result<String> {
        self.secret_label = Some(safe(label));
        self.redraw();
        let mut data = vec![];
        loop {
            match self.read_byte(None).map_err(|_| "end of input")? {
                10 | 13 => break,
                27 if self.mouse_capture && self.chord(27).starts_with('<') => continue,
                3 | 4 | 27 => {
                    self.secret_label = None;
                    return Err("cancelled".into());
                }
                8 | 127 => {
                    data.pop();
                }
                c if c >= 32 => data.push(c),
                _ => {}
            }
        }
        self.secret_label = None;
        Ok(String::from_utf8(data)?)
    }
    pub fn commands(agent: &Agent) -> Vec<(String, String)> {
        let mut out = BUILTINS
            .iter()
            .map(|(n, d)| (n.to_string(), d.to_string()))
            .collect::<Vec<_>>();
        for c in agent
            .extensions
            .commands
            .iter()
            .chain(&agent.context.template_info)
        {
            if let Some(n) = c["name"].as_str() {
                out.push((safe(n), safe(c["description"].as_str().unwrap_or(""))));
            }
        }
        out.extend(
            agent
                .context
                .skills
                .iter()
                .map(|(n, _, d)| (format!("skill:{}", safe(n)), safe(d))),
        );
        out
    }
    pub fn apply_theme(&mut self, settings: &Value) {
        self.view.palette = view::Palette::load(settings, &self.themes);
        self.view.invalidate();
        self.redraw();
    }
    pub fn suggestions_from(&mut self, agent: &Agent) {
        self.suggestions = Self::commands(agent);
        self.cwd = agent.cwd.clone();
    }
    pub fn names(&self) -> String {
        self.suggestions
            .iter()
            .map(|(n, _)| format!("/{n}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
    pub fn set_text(&mut self, text: &str) {
        self.line = safe(text).chars().collect();
        self.cursor = self.line.len();
        self.undo.clear();
        self.suppress_menu = false;
    }
    pub fn notice(&mut self, s: String) {
        self.view.notice(s);
        self.redraw();
    }
    fn matches(&self) -> Vec<usize> {
        if self.suppress_menu
            || self.line.first() != Some(&'/')
            || self.line.iter().any(|c| c.is_whitespace())
        {
            return vec![];
        }
        let prefix = self.line.iter().skip(1).collect::<String>().to_lowercase();
        self.suggestions
            .iter()
            .enumerate()
            .filter_map(|(i, (n, _))| n.to_lowercase().starts_with(&prefix).then_some(i))
            .collect()
    }
    fn complete(&mut self) -> bool {
        let matches = self.matches();
        let Some(i) = matches.get(self.selected.min(matches.len().saturating_sub(1))) else {
            return false;
        };
        let s = format!("/{} ", self.suggestions[*i].0);
        self.line = s.chars().collect();
        self.cursor = self.line.len();
        self.selected = 0;
        true
    }
    fn editor_rows(&self, w: usize, h: usize) -> Vec<String> {
        let pad = self.view.pad.min(w.saturating_sub(1) / 2);
        let limit = w.saturating_sub(2 * pad).saturating_sub(1).max(1);
        let rows = view::visual_rows(&self.line, limit);
        let cursor_row = rows.partition_point(|range| range.start <= self.cursor) - 1;
        let max = (h / 3).max(1);
        let start = cursor_row.saturating_sub(max - 1);
        let mut out = vec![self.view.border(w, self.line.first() == Some(&'!'), true)];
        for (index, range) in rows.into_iter().enumerate().skip(start).take(max) {
            let mut row = " ".repeat(pad);
            if index == cursor_row {
                row.extend(&self.line[range.start..self.cursor]);
                row += "\x1b[7m";
                row.push(
                    self.line
                        .get(self.cursor)
                        .copied()
                        .filter(|_| self.cursor < range.end)
                        .unwrap_or(' '),
                );
                row += "\x1b[27m";
                if self.cursor < range.end {
                    row.extend(&self.line[self.cursor + 1..range.end]);
                }
            } else {
                row.extend(&self.line[range]);
            }
            out.push(row);
        }
        out.push(self.view.border(w, self.line.first() == Some(&'!'), false));
        let matches = self.matches();
        let selected = self.selected.min(matches.len().saturating_sub(1));
        let start = selected.saturating_sub(self.max_visible - 1);
        let visible = matches
            .iter()
            .skip(start)
            .take(self.max_visible)
            .collect::<Vec<_>>();
        let name_width = visible
            .iter()
            .map(|i| self.suggestions[**i].0.len())
            .max()
            .unwrap_or(0);
        for (offset, i) in visible.into_iter().enumerate() {
            let (n, d) = &self.suggestions[*i];
            let active = start + offset == selected;
            let text = clip(
                &format!("{} {n:name_width$}  {d}", if active { "→" } else { " " }),
                w,
            );
            out.push(
                self.view
                    .palette
                    .paint(if active { "accent" } else { "muted" }, &text),
            );
        }
        if matches.len() > self.max_visible {
            out.push(
                self.view
                    .palette
                    .paint("dim", &format!("  ({}/{})", selected + 1, matches.len())),
            );
        }
        out
    }
    fn redraw(&mut self) {
        let (w, h) = self.size;
        let controls =
            if let Some(rows) = self.custom_rows.as_ref().filter(|_| self.overlay.is_none()) {
                rows.iter()
                    .take(h.saturating_sub(2))
                    .map(|r| view::component_line(r, w))
                    .collect()
            } else if let Some((title, items, sel, query)) = &self.dialog {
                let mut out = vec![
                    self.view.palette.paint("border", &"─".repeat(w)),
                    self.view
                        .palette
                        .paint("accent", &clip(&format!(" {title}"), w)),
                    format!(
                        " {}",
                        clip(&format!("Search: {query}"), w.saturating_sub(1))
                    ),
                ];
                let max = (h / 2).clamp(1, 12);
                let start = sel.saturating_sub(max - 1);
                for (i, item) in items.iter().enumerate().skip(start).take(max) {
                    out.push(self.view.palette.paint(
                        if i == *sel { "accent" } else { "text" },
                        &clip(&format!(" {} {item}", if i == *sel { "→" } else { " " }), w),
                    ));
                }
                if items.is_empty() {
                    out.push(self.view.palette.paint("dim", " No matches"));
                }
                out.push(self.view.palette.paint(
                    "dim",
                    &clip(" ↑↓ to navigate · enter to select · escape to cancel", w),
                ));
                out.push(self.view.palette.paint("border", &"─".repeat(w)));
                out
            } else if let Some(s) = &self.secret_label {
                vec![
                    self.view.border(w, false, true),
                    clip(s, w),
                    self.view.border(w, false, false),
                ]
            } else {
                self.editor_rows(w, h)
            };
        let mut above = Vec::new();
        let mut below = Vec::new();
        for (after, lines) in self.widgets.values() {
            let dest = if *after { &mut below } else { &mut above };
            for s in lines {
                dest.push(clip(s, w));
            }
        }
        above.extend(controls);
        above.extend(below);
        let show_status = !self.statuses.is_empty() && h > 3;
        let mut rows = self
            .view
            .frame(w, h - usize::from(show_status), above, self.fullscreen);
        if show_status {
            let s = self
                .statuses
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            rows.push(self.view.palette.paint("dim", &clip(&s, w)));
        }
        if let (Some((row, col, width, height)), Some(lines)) =
            (self.overlay, self.custom_rows.as_ref())
        {
            let left = col.min(w);
            let width = width.min(w - left);
            for (line, under) in lines.iter().zip(rows.iter_mut().skip(row)).take(height) {
                let (prefix, p) = view::component_cells(under, 0, left);
                let (body, n) = view::component_cells(line, 0, width);
                let (suffix, _) = view::component_cells(under, left + width, w - left - width);
                *under = format!(
                    "{prefix}{}{body}{}{suffix}",
                    " ".repeat(left - p),
                    " ".repeat(width - n)
                );
            }
        }
        self.highlight(&mut rows);
        if self.drawn && rows == self.last_rows {
            return;
        }
        let mut out = String::from("\x1b[?2026h");
        if self.fullscreen {
            for (i, line) in rows.iter().enumerate() {
                if self.last_rows.get(i) != Some(line) {
                    out += &format!("\x1b[{};1H\x1b[2K{line}", i + 1);
                }
            }
        } else {
            if self.drawn && self.last_rows.len() > 1 {
                out += &format!("\x1b[{}A", self.last_rows.len() - 1);
            }
            out.push('\r');
            for (i, line) in rows.iter().enumerate() {
                if i > 0 {
                    out += "\r\n";
                }
                out += "\x1b[2K";
                out += line;
            }
            if self.last_rows.len() > rows.len() {
                out += "\x1b[J";
            }
        }
        out += "\x1b[0m\x1b[?2026l";
        let _ = self.terminal.write_all(out.as_bytes());
        let _ = self.terminal.flush();
        self.last_rows = rows;
        self.drawn = true;
    }
    fn resize(&mut self) {
        let size = dimensions();
        if size != self.size {
            self.mouse = mouse::Mouse::default();
            self.size = size;
            self.last_rows.clear();
            self.drawn = false;
            if self.fullscreen {
                let _ = write!(self.terminal, "\x1b[2J");
            }
            self.redraw();
        }
    }
    pub fn choose_default(
        &mut self,
        title: &str,
        items: &[(String, String)],
        initial: usize,
        action: &'static str,
    ) -> (Option<String>, bool) {
        self.save_default = Some(action);
        self.saved_default = false;
        let selected = self.choose(title, items, initial);
        self.save_default = None;
        (selected, self.saved_default)
    }
    pub fn choose(
        &mut self,
        title: &str,
        items: &[(String, String)],
        initial: usize,
    ) -> Option<String> {
        let mut query = String::new();
        let mut selected = initial;
        let mut utf8 = Vec::new();
        let result = loop {
            if self.dialog_deadline.is_some_and(|t| Instant::now() >= t) {
                break None;
            }
            let words = query.to_lowercase();
            let filtered = items
                .iter()
                .filter(|(id, s)| {
                    s.to_lowercase().contains(&words) || id.to_lowercase().contains(&words)
                })
                .collect::<Vec<_>>();
            selected = selected.min(filtered.len().saturating_sub(1));
            self.dialog = Some((
                title.into(),
                filtered.iter().map(|(_, s)| safe(s)).collect(),
                selected,
                query.clone(),
            ));
            self.resize();
            self.redraw();
            let c = match self.read_byte(Some(Duration::from_millis(150))) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    self.drag_tick();
                    continue;
                }
                Err(_) => break None,
            };
            if c >= 128 {
                utf8.push(c);
                match std::str::from_utf8(&utf8) {
                    Ok(s) => {
                        query += s;
                        utf8.clear();
                        selected = 0;
                    }
                    Err(e) if e.error_len().is_some() => utf8.clear(),
                    _ => {}
                }
                continue;
            }
            let key = self.chord(c);
            if self.mouse_key(&key) {
                continue;
            }
            if self
                .save_default
                .is_some_and(|id| self.keys.matches(id, &key))
            {
                self.saved_default = true;
                break filtered.get(selected).map(|(id, _)| id.clone());
            }
            match self.keys.action(&key, true, query.is_empty()) {
                Some("tui.select.confirm") => {
                    break filtered.get(selected).map(|(id, _)| id.clone())
                }
                Some("tui.select.cancel") => break None,
                Some("tui.select.up") => selected = selected.saturating_sub(1),
                Some("tui.select.down") => selected += 1,
                Some("tui.select.pageUp") => selected = selected.saturating_sub(8),
                Some("tui.select.pageDown") => selected += 8,
                _ if c == 4 => break None,
                _ if c == 8 || c == 127 => {
                    query.pop();
                    selected = 0;
                }
                _ if (32..=126).contains(&c) && key.len() == 1 => {
                    query += &key;
                    selected = 0;
                }
                _ if c == 10 => break filtered.get(selected).map(|(id, _)| id.clone()),
                _ => {}
            }
        };
        self.dialog = None;
        self.redraw();
        result
    }
    fn insert(&mut self, s: &str) {
        let count = s.chars().count();
        self.suppress_menu = false;
        self.selected = 0;
        self.line.splice(self.cursor..self.cursor, s.chars());
        self.cursor += count;
    }
    fn history(&mut self, up: bool) {
        self.history_pos = if up {
            self.history_pos.saturating_sub(1)
        } else {
            (self.history_pos + 1).min(self.history.len())
        };
        self.line = self
            .history
            .get(self.history_pos)
            .into_iter()
            .flat_map(|s| s.chars())
            .collect();
        self.cursor = self.line.len();
    }
    fn submit(&mut self, follow: bool) -> Input {
        let s = self.line.drain(..).collect::<String>();
        self.cursor = 0;
        self.suppress_menu = false;
        self.selected = 0;
        self.view.scroll = 0;
        if !s.is_empty() && self.history.last() != Some(&s) {
            self.history.push(s.clone());
        }
        self.history_pos = self.history.len();
        Input::Submit(s, follow)
    }
    fn chord(&mut self, c: u8) -> String {
        if c != 27 {
            return keys::ascii(c);
        }
        let next = self.read_byte(Some(Duration::from_millis(35)));
        match next {
            Ok(b'[' | b'O') => {
                let mut seq = Vec::new();
                while seq.len() < 40 {
                    let Ok(b) = self.read_byte(Some(Duration::from_millis(35))) else {
                        break;
                    };
                    seq.push(b);
                    if (0x40..=0x7e).contains(&b) {
                        break;
                    }
                }
                keys::csi(std::str::from_utf8(&seq).unwrap_or(""))
            }
            Ok(c) => {
                let alt = format!(
                    "alt+{}",
                    if c == 10 {
                        "enter".into()
                    } else {
                        keys::ascii(c)
                    }
                );
                if self.keys.recognizes(&alt) {
                    alt
                } else {
                    self.pushed_byte = Some(c);
                    "escape".into()
                }
            }
            Err(_) => "escape".into(),
        }
    }
    fn remember(&mut self) {
        if self.line.len() > 32768 {
            self.undo.clear();
            return;
        }
        if self.undo.len() >= 32 {
            self.undo.pop_front();
        }
        self.undo.push_back((self.line.clone(), self.cursor));
    }
    fn kill_range(&mut self, start: usize, end: usize) {
        self.remember();
        self.clipboard = self.line.drain(start..end).collect();
        self.cursor = start;
    }
    fn word(&self, left: bool) -> usize {
        let mut pos = self.cursor;
        if left {
            while pos > 0 && self.line[pos - 1].is_whitespace() {
                pos -= 1;
            }
            while pos > 0 && !self.line[pos - 1].is_whitespace() {
                pos -= 1;
            }
        } else {
            while pos < self.line.len() && self.line[pos].is_whitespace() {
                pos += 1;
            }
            while pos < self.line.len() && !self.line[pos].is_whitespace() {
                pos += 1;
            }
        }
        pos
    }
    fn key(&mut self, c: u8) -> Input {
        if c >= 128 {
            self.mouse = mouse::Mouse::default();
            self.utf8.push(c);
            match std::str::from_utf8(&self.utf8) {
                Ok(s) => {
                    let s = s.to_owned();
                    self.utf8.clear();
                    self.remember();
                    self.insert(&safe(&s));
                }
                Err(e) if e.error_len().is_some() => self.utf8.clear(),
                _ => {}
            }
            self.redraw();
            return Input::None;
        }
        let key = self.chord(c);
        if self.mouse_key(&key) {
            return Input::None;
        }
        let start = self.line[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1);
        let end = self.line[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.line.len(), |i| self.cursor + i);
        match self.keys.action(&key, false, self.line.is_empty()) {
            Some("app.interrupt") if !self.matches().is_empty() => self.suppress_menu = true,
            Some("app.interrupt") => return Input::Abort,
            Some("app.clear") => {
                let now = Instant::now();
                if self.line.is_empty()
                    && self.view.status.is_empty()
                    && self
                        .last_clear
                        .is_some_and(|t| now - t < Duration::from_millis(650))
                {
                    return Input::Exit;
                }
                self.last_clear = Some(now);
                self.line.clear();
                self.cursor = 0;
                return Input::Abort;
            }
            Some("app.exit") => return Input::Exit,
            Some("app.tools.expand") => self.view.toggle_details(),
            Some("app.thinking.toggle") => self.view.toggle_thinking(),
            Some("app.thinking.cycle") => return Input::Shortcut("/thinking-cycle"),
            Some("app.model.select") => return Input::Shortcut("/model"),
            Some("app.model.cycleForward") => return Input::Shortcut("/model-cycle"),
            Some("app.model.cycleBackward") => return Input::Shortcut("/model-previous"),
            Some("app.mouse.toggle") if self.fullscreen => {
                self.mouse_capture = !self.mouse_capture;
                let mode = if self.mouse_capture { 'h' } else { 'l' };
                let _ = write!(self.terminal, "\x1b[?1002{mode}\x1b[?1006{mode}");
                let _ = self.terminal.flush();
            }
            Some("app.message.copy") => return Input::Shortcut("/copy"),
            Some("app.session.new") => return Input::Shortcut("/new"),
            Some("app.session.tree") => return Input::Shortcut("/tree"),
            Some("app.session.fork") => return Input::Shortcut("/fork"),
            Some("app.session.resume") => return Input::Shortcut("/resume"),
            Some("app.message.followUp") => return self.submit(true),
            Some("app.editor.external") => {
                if let Err(e) = self.external_editor() {
                    self.notice(e.to_string());
                }
            }
            Some("tui.editor.cursorUp") if !self.matches().is_empty() => {
                self.selected = self.selected.saturating_sub(1)
            }
            Some("tui.editor.cursorDown") if !self.matches().is_empty() => {
                self.selected = (self.selected + 1).min(self.matches().len() - 1)
            }
            Some("tui.editor.cursorUp") => self.vertical(true),
            Some("tui.editor.cursorDown") => self.vertical(false),
            Some("tui.editor.historyPrevious") => self.history(true),
            Some("tui.editor.historyNext") => self.history(false),
            Some("tui.editor.cursorLeft") => self.cursor = self.cursor.saturating_sub(1),
            Some("tui.editor.cursorRight") => self.cursor = (self.cursor + 1).min(self.line.len()),
            Some("tui.editor.cursorWordLeft") => self.cursor = self.word(true),
            Some("tui.editor.cursorWordRight") => self.cursor = self.word(false),
            Some("tui.editor.cursorLineStart") => self.cursor = start,
            Some("tui.editor.cursorLineEnd") => self.cursor = end,
            Some("tui.editor.deleteCharBackward") if self.cursor > 0 => {
                self.remember();
                self.cursor -= 1;
                self.line.remove(self.cursor);
                self.selected = 0;
            }
            Some("tui.editor.deleteCharForward") if self.cursor < self.line.len() => {
                self.remember();
                self.line.remove(self.cursor);
            }
            Some("tui.editor.deleteToLineStart") => self.kill_range(start, self.cursor),
            Some("tui.editor.deleteToLineEnd") => self.kill_range(self.cursor, end),
            Some("tui.editor.deleteWordBackward") => self.kill_range(self.word(true), self.cursor),
            Some("tui.editor.deleteWordForward") => self.kill_range(self.cursor, self.word(false)),
            Some("tui.editor.yank") => {
                self.remember();
                self.insert(&self.clipboard.clone());
            }
            Some("tui.editor.undo") => {
                if let Some((buf, cursor)) = self.undo.pop_back() {
                    self.line = buf;
                    self.cursor = cursor;
                }
            }
            Some("tui.editor.pageUp") => {
                self.view.scroll = self
                    .view
                    .scroll
                    .saturating_add(self.size.1.saturating_sub(5))
            }
            Some("tui.editor.pageDown") => {
                self.view.scroll = self
                    .view
                    .scroll
                    .saturating_sub(self.size.1.saturating_sub(5))
            }
            Some("tui.input.newLine") => {
                self.remember();
                self.insert("\n");
            }
            Some("tui.input.submit") => {
                let matches = self.matches();
                if let Some(i) = matches.get(self.selected.min(matches.len().saturating_sub(1))) {
                    if self.line.iter().skip(1).collect::<String>() != self.suggestions[*i].0 {
                        self.complete();
                        self.redraw();
                        return Input::None;
                    }
                }
                return self.submit(false);
            }
            Some("tui.input.tab") => {
                if !self.complete() {
                    self.path_completion();
                }
            }
            _ if key == "paste" => {
                let mut bytes = Vec::new();
                while let Ok(b) = self.read_byte(None) {
                    bytes.push(b);
                    if bytes.ends_with(b"\x1b[201~") {
                        bytes.truncate(bytes.len() - 6);
                        break;
                    }
                }
                let pasted = String::from_utf8_lossy(&bytes)
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                self.remember();
                self.insert(&safe(&pasted));
            }
            _ if (32..=126).contains(&c) && key.len() == 1 => {
                self.remember();
                self.insert(&key);
            }
            _ => {}
        }
        self.redraw();
        Input::None
    }
    fn path_completion(&mut self) {
        let start = self.line[..self.cursor]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        let input = self.line[start..self.cursor].iter().collect::<String>();
        let (sigil, token) = input
            .strip_prefix('@')
            .map_or(("", input.as_str()), |s| ("@", s));
        let (parent, prefix) = token.rsplit_once('/').map_or(("", token), |(p, _)| {
            (&token[..p.len() + 1], &token[p.len() + 1..])
        });
        let base = if let Some(rest) = parent.strip_prefix("~/") {
            pi_rust::catalog::home().unwrap_or_default().join(rest)
        } else {
            self.cwd.join(parent)
        };
        let Ok(dir) = std::fs::read_dir(&base) else {
            return;
        };
        let mut choices = dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                if name.starts_with('.') && !prefix.starts_with('.')
                    || !name.to_lowercase().starts_with(&prefix.to_lowercase())
                    || name.chars().any(char::is_control)
                {
                    return None;
                }
                let value = format!(
                    "{sigil}{parent}{name}{}",
                    if e.path().is_dir() { "/" } else { "" }
                );
                Some((value.clone(), value))
            })
            .collect::<Vec<_>>();
        choices.sort();
        let selected = match choices.as_slice() {
            [] => None,
            [(s, _)] => Some(s.clone()),
            _ => self.choose("Complete path", &choices, 0),
        };
        if let Some(s) = selected {
            self.remember();
            self.line.drain(start..self.cursor);
            self.cursor = start;
            self.insert(&s);
        }
    }
    pub fn hotkeys(&self) -> String {
        self.keys.help()
    }
    pub fn reload_keys(&mut self) -> Result<()> {
        self.keys = keys::Bindings::load()?;
        self.view.set_bindings(&self.keys);
        Ok(())
    }
    fn vertical(&mut self, up: bool) {
        let start = self.line[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1);
        let col = self.cursor - start;
        if up && start > 0 {
            let end = start - 1;
            let prev = self.line[..end]
                .iter()
                .rposition(|c| *c == '\n')
                .map_or(0, |i| i + 1);
            self.cursor = (prev + col).min(end);
        } else if !up {
            if let Some(i) = self.line[self.cursor..].iter().position(|c| *c == '\n') {
                let next = self.cursor + i + 1;
                let len = self.line[next..]
                    .iter()
                    .position(|c| *c == '\n')
                    .unwrap_or(self.line.len() - next);
                self.cursor = next + col.min(len);
            } else {
                self.history(false);
            }
        } else {
            self.history(true);
        }
    }
    pub fn line(&mut self) -> Option<String> {
        if let Some(line) = self.pending.pop_front() {
            return Some(line);
        }
        if self.closed {
            return None;
        }
        self.redraw();
        loop {
            let c = match self.read_byte(Some(Duration::from_millis(150))) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    self.resize();
                    self.drag_tick();
                    continue;
                }
                Err(_) => return None,
            };
            match self.key(c) {
                Input::Submit(s, _) => return Some(s),
                Input::Shortcut(s) => return Some(s.into()),
                Input::Exit => return None,
                Input::Abort => {
                    self.redraw();
                }
                Input::None => {}
            }
        }
    }
    fn edit_dialog(&mut self, title: &str, prefill: &str) -> Option<String> {
        let old = std::mem::take(&mut self.line);
        let cursor = self.cursor;
        let suppressed = self.suppress_menu;
        self.suppress_menu = true;
        self.line = safe(prefill).chars().collect();
        self.cursor = self.line.len();
        let prior_status = std::mem::replace(&mut self.view.status, safe(title));
        let value = loop {
            if self.dialog_deadline.is_some_and(|t| Instant::now() >= t) {
                break None;
            }
            self.resize();
            self.redraw();
            let c = match self.read_byte(Some(Duration::from_millis(100))) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    self.drag_tick();
                    continue;
                }
                Err(_) => break None,
            };
            if c == 3 && self.mouse_key("ctrl+c") {
                continue;
            }
            if c == 3 || c == 4 && self.line.is_empty() {
                break None;
            }
            if c == 10 || c == 13 {
                break Some(self.line.iter().collect());
            }
            if matches!(self.key(c), Input::Abort | Input::Exit) {
                break None;
            }
        };
        self.line = old;
        self.cursor = cursor;
        self.suppress_menu = suppressed;
        self.view.status = prior_status;
        self.redraw();
        value
    }
    fn handle_ui(&mut self, request: pi_rust::extensions::UiRequest) {
        let a = &request.args;
        let string = |key: &str| a[key].as_str().unwrap_or("");
        let title = safe(string("title"));
        let key = string("key").to_owned();
        self.dialog_deadline = a["timeout"]
            .as_u64()
            .and_then(|n| Instant::now().checked_add(Duration::from_millis(n)));
        let result = match request.method.as_str() {
            "dimensions" => serde_json::json!({
                "columns":self.size.0,"rows":self.size.1, "colors": self.view.palette.colors(),
                "bindings":self.keys.all(),
            }),
            "custom_end" => {
                self.custom_rows = None;
                self.overlay = None;
                Value::Null
            }
            "custom_frame" => {
                if let Some(lines) = a["lines"].as_array() {
                    self.custom_rows = Some(
                        lines
                            .iter()
                            .take(1024)
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect(),
                    );
                }
                self.overlay = a.get("overlay").and_then(|rect| {
                    let field = |k: &str| usize::try_from(rect.get(k)?.as_u64()?).ok();
                    Some((
                        field("row")?,
                        field("col")?,
                        field("width")?,
                        field("height")?,
                    ))
                });
                self.resize();
                self.redraw();
                let mut data = Vec::new();
                let mut chord = String::new();
                let mut closed = false;
                match self.read_byte(Some(Duration::from_millis(60))) {
                    Ok(c) => {
                        data.push(c);
                        if c == 27 {
                            if let Ok(n) = self.read_byte(Some(Duration::from_millis(30))) {
                                data.push(n);
                                if n == b'[' || n == b'O' {
                                    while data.len() < 80 {
                                        let Ok(n) = self.read_byte(Some(Duration::from_millis(30)))
                                        else {
                                            break;
                                        };
                                        data.push(n);
                                        if (0x40..=0x7e).contains(&n) {
                                            break;
                                        }
                                    }
                                    chord =
                                        keys::csi(std::str::from_utf8(&data[2..]).unwrap_or(""));
                                } else {
                                    chord = format!("alt+{}", keys::ascii(n));
                                }
                            } else {
                                chord = "escape".into();
                            }
                        } else if c >= 128 {
                            while std::str::from_utf8(&data).is_err() && data.len() < 4 {
                                let Ok(n) = self.read_byte(Some(Duration::from_millis(30))) else {
                                    break;
                                };
                                data.push(n);
                            }
                        } else {
                            chord = keys::ascii(c);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        self.closed = true;
                        closed = true;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
                serde_json::json!({"input":String::from_utf8_lossy(&data),"key":chord,
                    "columns":self.size.0, "rows":self.size.1, "closed":closed})
            }
            "notify" => {
                self.notice(safe(string("message")));
                Value::Null
            }
            "select" => {
                let choices = a["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|s| (s.into(), safe(s)))
                    .collect::<Vec<_>>();
                serde_json::json!(self.choose(&title, &choices, 0))
            }
            "confirm" => {
                let choices = vec![("yes".into(), "Yes".into()), ("no".into(), "No".into())];
                serde_json::json!(
                    self.choose(
                        &format!("{title}  {}", safe(string("message"))),
                        &choices,
                        1
                    )
                    .as_deref()
                        == Some("yes")
                )
            }
            "input" | "editor" => serde_json::json!(self.edit_dialog(&title, string("prefill"))),
            "status" => {
                if let Some(s) = a["text"].as_str() {
                    self.statuses.insert(key, safe(s));
                } else {
                    self.statuses.remove(&key);
                }
                Value::Null
            }
            "widget" => {
                if let Some(lines) = a["lines"].as_array() {
                    self.widgets.insert(
                        key,
                        (
                            a["placement"] == "belowEditor",
                            lines.iter().filter_map(Value::as_str).map(safe).collect(),
                        ),
                    );
                } else {
                    self.widgets.remove(&key);
                }
                Value::Null
            }
            "setEditorText" => {
                self.set_text(string("text"));
                Value::Null
            }
            "title" => {
                let title = title.replace('\n', " ");
                let _ = write!(self.terminal, "\x1b]0;{title}\x07");
                let _ = self.terminal.flush();
                Value::Null
            }
            _ => Value::Null,
        };
        self.dialog_deadline = None;
        self.redraw();
        let _ = request.answer.send(result);
    }
    pub fn bind(&mut self, agent: &mut Agent, reason: &str) -> Result<()> {
        self.reload_keys()?;
        self.clear_extension_ui();
        self.cwd = agent.cwd.clone();
        agent.extensions.attach_ui(self.ui_tx.clone(), "tui");
        self.extension_task(|| {
            agent
                .hook("session_start", serde_json::json!({"reason":reason}), false)
                .map(|_| ())
        })
    }
    pub fn clear_extension_ui(&mut self) {
        self.widgets.clear();
        self.statuses.clear();
    }
    pub fn shell(&mut self, agent: &mut Agent, line: &str) -> Result<()> {
        let (command, exclude) = line
            .strip_prefix("!!")
            .map_or((&line[1..], false), |s| (s, true));
        let cancel = pi_rust::agent::Cancel::default();
        self.view.shell_start(command);
        self.view.status = "Running shell…".into();
        let result = std::thread::scope(|scope| -> Result<Value> {
            let cancel_ref = &cancel;
            let (tx, rx) = mpsc::sync_channel(16);
            let worker = scope.spawn(move || {
                agent.user_shell(command, exclude, cancel_ref, &mut |delta| {
                    let _ = tx.send(delta.to_owned());
                })
            });
            loop {
                for chunk in rx.try_iter().take(64) {
                    self.view.shell_delta(&chunk);
                }
                self.resize();
                self.redraw();
                if worker.is_finished() {
                    break;
                }
                match self.read_byte(Some(Duration::from_millis(25))) {
                    Ok(c) => match self.key(c) {
                        Input::Abort => cancel.abort(),
                        Input::Exit => {
                            self.closed = true;
                            cancel.abort();
                        }
                        Input::Submit(s, _) if !s.is_empty() => self.pending.push_back(s),
                        _ => {}
                    },
                    Err(RecvTimeoutError::Disconnected) => {
                        self.closed = true;
                        cancel.abort();
                    }
                    Err(RecvTimeoutError::Timeout) => self.drag_tick(),
                }
            }
            worker.join().map_err(|_| "shell worker failed")?
        });
        self.view.status.clear();
        match &result {
            Ok(r) => self.view.shell_end(r),
            Err(e) => self
                .view
                .shell_end(&serde_json::json!({"exitCode":1,"output":e.to_string()})),
        }
        self.redraw();
        result.map(|_| ())
    }
    pub fn extension_task<T: Send>(
        &mut self,
        work: impl FnOnce() -> Result<T> + Send,
    ) -> Result<T> {
        std::thread::scope(|scope| {
            let thread = scope.spawn(work);
            while !thread.is_finished() {
                if let Ok(request) = self.ui_rx.recv_timeout(Duration::from_millis(15)) {
                    self.handle_ui(request);
                }
            }
            thread.join().map_err(|_| "extension worker failed")?
        })
    }
    pub fn turn(&mut self, agent: &mut Agent, body: Vec<serde_json::Value>) -> Result<()> {
        self.stream_task(|ctl, notify| agent.prompt(body, ctl, notify).map(|_| ()))
    }

    pub fn compact(&mut self, agent: &mut Agent, focus: &str) -> Result<()> {
        self.stream_task(|ctl, notify| agent.compact(true, focus, ctl, notify).map(|_| ()))
    }

    pub fn carry(&mut self, agent: &mut Agent, focus: &str) -> Result<Vec<Value>> {
        self.stream_task(|ctl, notify| agent.carry_entries(focus, ctl, notify))
    }

    fn stream_task<T: Send>(
        &mut self,
        run: impl FnOnce(&Control, &mut dyn FnMut(Value)) -> Result<T> + Send,
    ) -> Result<T> {
        let ctl = Control::default();
        std::thread::scope(|scope| -> Result<T> {
            let ctl_ref = &ctl;
            let (tx, rx) = mpsc::sync_channel(128);
            let worker = scope.spawn(move || {
                run(ctl_ref, &mut |e| {
                    let _ = tx.send(e);
                })
            });
            loop {
                while let Ok(request) = self.ui_rx.try_recv() {
                    self.handle_ui(request);
                }
                for _ in 0..256 {
                    match rx.try_recv() {
                        Ok(e) => self.view.event(e),
                        Err(_) => break,
                    }
                }
                self.resize();
                self.redraw();
                if worker.is_finished() {
                    break;
                }

                match self.read_byte(Some(Duration::from_millis(25))) {
                    Ok(c) => match self.key(c) {
                        Input::Abort => {
                            ctl.clear();
                            ctl.cancel.abort();
                        }
                        Input::Exit => {
                            self.closed = true;
                            ctl.cancel.abort();
                        }
                        Input::Submit(s, follow) if !s.is_empty() => {
                            if s.starts_with('/') || worker.is_finished() {
                                self.pending.push_back(s)
                            } else {
                                ctl.queue(s, follow);
                            }
                        }
                        _ => {}
                    },
                    Err(RecvTimeoutError::Timeout) => {
                        self.drag_tick();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        self.closed = true;
                        ctl.cancel.abort();
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            for e in rx.try_iter() {
                self.view.event(e);
            }
            self.view.status.clear();
            self.redraw();
            let result = worker.join().map_err(|_| "terminal worker failed")?;
            let leftover = ctl.clear();
            for key in ["steering", "followUp"] {
                self.pending.extend(
                    leftover[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_owned)),
                );
            }
            result
        })
    }
}
