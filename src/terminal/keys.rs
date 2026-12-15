use pi_rust::{catalog, Result};
use serde_json::Value;
use std::collections::BTreeMap;

// Keep the same action IDs as Pi's user keybindings.json.
const ACTIONS: &[(&str, &str, &str)] = &[
    ("app.interrupt", "escape", "Interrupt"),
    ("app.clear", "ctrl+c", "Clear editor"),
    ("app.exit", "ctrl+d", "Exit empty editor"),
    (
        "app.tools.expand",
        "ctrl+o",
        "Expand tools and startup help",
    ),
    ("app.thinking.toggle", "ctrl+t", "Show or hide thinking"),
    ("app.thinking.cycle", "shift+tab", "Cycle thinking level"),
    ("app.model.select", "ctrl+l", "Select model"),
    ("app.model.cycleForward", "ctrl+p", "Next model"),
    ("app.model.cycleBackward", "ctrl+shift+p", "Previous model"),
    (
        "app.mouse.toggle",
        "alt+m",
        "Toggle Pi mouse handling / native terminal selection",
    ),
    (
        "app.selection.copy",
        "ctrl+shift+c ctrl+c",
        "Copy highlighted text",
    ),
    ("app.message.copy", "ctrl+x", "Copy last assistant reply"),
    ("app.message.followUp", "alt+enter", "Queue follow-up"),
    ("app.editor.external", "ctrl+g", "External editor"),
    ("app.models.save", "ctrl+s", "Save default model"),
    ("app.thinking.save", "ctrl+s", "Save default thinking level"),
    ("app.session.new", "", "New session"),
    ("app.session.tree", "", "Session tree"),
    ("app.session.fork", "", "Fork session"),
    ("app.session.resume", "", "Resume session"),
    ("tui.editor.cursorUp", "up", "Move up or previous history"),
    ("tui.editor.cursorDown", "down", "Move down or next history"),
    ("tui.editor.historyPrevious", "", "Previous prompt"),
    ("tui.editor.historyNext", "", "Next prompt"),
    ("tui.editor.cursorLeft", "left ctrl+b", "Move left"),
    ("tui.editor.cursorRight", "right ctrl+f", "Move right"),
    (
        "tui.editor.cursorWordLeft",
        "alt+left ctrl+left alt+b",
        "Previous word",
    ),
    (
        "tui.editor.cursorWordRight",
        "alt+right ctrl+right alt+f",
        "Next word",
    ),
    ("tui.editor.cursorLineStart", "home ctrl+a", "Start of line"),
    ("tui.editor.cursorLineEnd", "end ctrl+e", "End of line"),
    ("tui.editor.deleteCharBackward", "backspace", "Backspace"),
    (
        "tui.editor.deleteCharForward",
        "delete ctrl+d",
        "Delete character",
    ),
    (
        "tui.editor.deleteToLineStart",
        "ctrl+u",
        "Delete to start of line",
    ),
    (
        "tui.editor.deleteToLineEnd",
        "ctrl+k",
        "Delete to end of line",
    ),
    (
        "tui.editor.deleteWordBackward",
        "ctrl+w alt+backspace",
        "Delete previous word",
    ),
    (
        "tui.editor.deleteWordForward",
        "alt+d alt+delete",
        "Delete next word",
    ),
    ("tui.editor.yank", "ctrl+y", "Yank"),
    ("tui.editor.undo", "ctrl+-", "Undo editor change"),
    ("tui.editor.pageUp", "pageup ctrl+pageup", "Scroll up"),
    (
        "tui.editor.pageDown",
        "pagedown ctrl+pagedown",
        "Scroll down",
    ),
    ("tui.input.newLine", "shift+enter ctrl+j", "New line"),
    ("tui.input.submit", "enter", "Submit"),
    ("tui.input.tab", "tab", "Complete"),
    ("tui.select.up", "up", "Previous option"),
    ("tui.select.down", "down", "Next option"),
    ("tui.select.pageUp", "pageup", "Previous page"),
    ("tui.select.pageDown", "pagedown", "Next page"),
    ("tui.select.confirm", "enter", "Select option"),
    ("tui.select.cancel", "escape ctrl+c", "Cancel selection"),
];
pub struct Bindings {
    keys: BTreeMap<&'static str, Vec<String>>,
}
fn normal(s: &str) -> String {
    let lower = s.to_lowercase();
    let bits = lower.split('+').collect::<Vec<_>>();
    let mut keys = Vec::new();
    for modifier in ["ctrl", "alt", "shift", "super"] {
        if bits.contains(&modifier) {
            keys.push(modifier);
        }
    }
    if let Some(base) = bits
        .iter()
        .find(|x| !["ctrl", "alt", "shift", "super"].contains(x))
    {
        keys.push(base);
    }
    keys.join("+")
}
impl Bindings {
    pub fn load() -> Result<Self> {
        let file = catalog::read_json(&catalog::agent_dir()?.join("keybindings.json"))?;
        let keys = ACTIONS
            .iter()
            .map(|&(id, default, _)| {
                let keys = match file.get(id) {
                    Some(Value::String(s)) => vec![normal(s)],
                    Some(Value::Array(a)) => {
                        a.iter().filter_map(Value::as_str).map(normal).collect()
                    }
                    _ => default.split_whitespace().map(normal).collect(),
                };
                (id, keys)
            })
            .collect();
        Ok(Self { keys })
    }
    pub fn action(&self, key: &str, dialog: bool, empty: bool) -> Option<&'static str> {
        ACTIONS.iter().map(|r| r.0).find(|id| {
            !matches!(*id, "app.models.save" | "app.thinking.save")
                && id.starts_with("tui.select.") == dialog
                && (*id != "app.exit" || empty)
                && self.keys[id].iter().any(|k| k == key)
        })
    }
    pub fn matches(&self, id: &str, key: &str) -> bool {
        self.keys
            .get(id)
            .is_some_and(|keys| keys.iter().any(|k| k == key))
    }
    pub fn all(&self) -> &BTreeMap<&'static str, Vec<String>> {
        &self.keys
    }
    pub fn key(&self, id: &str) -> String {
        self.keys
            .get(id)
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or_else(|| "unbound".into())
    }
    pub fn help(&self) -> String {
        ACTIONS
            .iter()
            .filter_map(|&(id, _, d)| {
                let keys = &self.keys[id];
                (!keys.is_empty()).then(|| format!("{}  {d}", keys.join(" / ")))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    pub fn recognizes(&self, s: &str) -> bool {
        self.keys.values().any(|v| v.iter().any(|k| k == s))
    }
}

pub fn ascii(c: u8) -> String {
    match c {
        8 | 127 => "backspace".into(),
        9 => "tab".into(),
        13 => "enter".into(),
        10 => "ctrl+j".into(),
        27 => "escape".into(),
        31 => "ctrl+-".into(),
        1..=26 => format!("ctrl+{}", (b'a' + c - 1) as char),
        _ => (c as char).to_string(),
    }
}
pub fn csi(s: &str) -> String {
    if s.starts_with('<') {
        return s.into();
    }
    let Some(last) = s.chars().last() else {
        return String::new();
    };
    let args = s[..s.len() - 1].split(';').collect::<Vec<_>>();
    let first = args[0];
    let mods = args
        .get(1)
        .and_then(|x| x.split(':').next()?.parse::<u32>().ok())
        .unwrap_or(1)
        .saturating_sub(1);
    let base = match last {
        'A' => "up",
        'B' => "down",
        'C' => "right",
        'D' => "left",
        'H' => "home",
        'F' => "end",
        'Z' => return "shift+tab".into(),
        '~' => match first {
            "1" | "7" => "home",
            "3" => "delete",
            "4" | "8" => "end",
            "5" => "pageup",
            "6" => "pagedown",
            "200" => "paste",
            _ => "",
        },
        'u' => {
            let Some(c) = first
                .split(':')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .and_then(char::from_u32)
            else {
                return String::new();
            };
            return chord(
                &match c {
                    '\r' => "enter".into(),
                    '\t' => "tab".into(),
                    '\u{1b}' => "escape".into(),
                    c => c.to_lowercase().collect::<String>(),
                },
                mods,
            );
        }
        _ => "",
    };
    chord(base, mods)
}
fn chord(s: &str, m: u32) -> String {
    if s.is_empty() {
        return String::new();
    }
    format!(
        "{}{}{}{s}",
        if m & 4 != 0 { "ctrl+" } else { "" },
        if m & 2 != 0 { "alt+" } else { "" },
        if m & 1 != 0 { "shift+" } else { "" }
    )
}
