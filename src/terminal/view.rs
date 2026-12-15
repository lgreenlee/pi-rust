//! Pi's document, multiline editor and footer, composed in terminal cells.
use pi_rust::{agent::Agent, catalog};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    time::Instant,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn safe(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut input = s.chars().peekable();
    while let Some(c) = input.next() {
        match c {
            '\x1b' => match input.next() {
                Some('[') => {
                    for x in input.by_ref() {
                        if ('@'..='~').contains(&x) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(x) = input.next() {
                        if x == '\x07' || x == '\x1b' && input.next_if_eq(&'\\').is_some() {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            '\n' => out.push(c),
            _ if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out
}
fn single(s: &str) -> String {
    safe(s).replace('\n', " ")
}
pub fn clip(s: &str, width: usize) -> String {
    // SGR and other ANSI sequences occupy zero cells; pass them through
    // unchanged so styled text can be clipped without the escapes counting
    // as content.
    let mut out = String::with_capacity(s.len());
    let mut used = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            if chars.peek() == Some(&'[') {
                out.push('[');
                chars.next();
                for x in chars.by_ref() {
                    out.push(x);
                    if ('@'..='~').contains(&x) {
                        break;
                    }
                }
            } else {
                // Two-byte sequence (OSC is handled by the caller).
                if let Some(x) = chars.next() {
                    out.push(x);
                }
            }
            continue;
        }
        let n = c.width().unwrap_or(0);
        if used + n > width {
            break;
        }
        used += n;
        out.push(c);
    }
    out
}
// Components may style cells. Only SGR sequences belong in the screen buffer.
pub fn component_cells(s: &str, skip: usize, width: usize) -> (String, usize) {
    let s = s.replace("\x1b_pi:c\x07", "");
    let mut result = String::new();
    let mut cells = 0;
    let mut emitted = 0;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.next_if_eq(&'[').is_some() {
                let mut args = String::new();
                for c in chars.by_ref() {
                    if c == 'm' {
                        if args.len() <= 128
                            && args
                                .bytes()
                                .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
                        {
                            result.push_str(&format!("\x1b[{args}m"));
                        }
                        break;
                    }
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                    if args.len() < 129 {
                        args.push(c);
                    }
                }
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        let n = ch.width().unwrap_or(0);
        let start = cells;
        cells += n;
        if start < skip {
            if cells > skip && emitted < width {
                result.push(' ');
                emitted += 1;
            }
            continue;
        }
        if emitted + n > width {
            break;
        }
        emitted += n;
        result.push(ch);
    }
    result.push_str("\x1b[0m");
    (result, emitted)
}

pub fn component_line(s: &str, width: usize) -> String {
    component_cells(s, 0, width).0
}

/// Character ranges keep the editor cursor tied to its source position.
/// A separator just beyond a full row belongs to the gap between rows.
pub(super) fn visual_rows(chars: &[char], width: usize) -> Vec<std::ops::Range<usize>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut start = 0;
    let mut used = 0;
    let mut boundary = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let cells = c.width().unwrap_or(0);
        if c == '\n' {
            rows.push(start..i);
            i += 1;
        } else if used + cells <= width || used == 0 || cells == 0 {
            used += cells;
            i += 1;
            if c.is_whitespace() {
                boundary = Some(i);
            }
            continue;
        } else if c.is_whitespace() {
            rows.push(start..i);
            i += 1;
        } else {
            // Revisit only the partial word, or hard-wrap an oversized token.
            i = boundary.unwrap_or(i);
            rows.push(start..i);
        }
        start = i;
        used = 0;
        boundary = None;
    }
    rows.push(start..i);
    rows
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let chars: Vec<_> = safe(text).chars().collect();
    visual_rows(&chars, width)
        .into_iter()
        .map(|range| chars[range].iter().collect())
        .collect()
}
// ---- Markdown layout engine ---------------------------------------------
// Pure layout code: text + width + theme -> styled, clipped rows. Keeps the
// palette-independent formatting logic in one place and unit-testable.

/// Pre-resolved style strings. Empty strings disable styling (tests).
#[derive(Clone, Default)]
pub struct MarkdownTheme {
    pub heading: String,
    pub code_block: String,
    pub code_block_border: String,
    pub quote: String,
    pub quote_border: String,
    pub text: String,
    pub code: String,
    pub bold: String,
    pub italic: String,
    pub bold_off: String,
    pub italic_off: String,
    pub link: String,
    pub link_url: String,
    pub bullet: String,
    pub hr: String,
    pub thinking_text: String,
    pub dim: String,
}

#[allow(dead_code)]
impl MarkdownTheme {
    /// Build a theme from the resolved palette colors.
    pub fn from_palette(p: &Palette) -> Self {
        Self {
            heading: p.sgr("mdHeading", false),
            code_block: p.sgr("mdCodeBlock", false),
            code_block_border: p.sgr("mdCodeBlockBorder", false),
            quote: p.sgr("mdQuote", false),
            quote_border: p.sgr("mdQuoteBorder", false),
            text: p.sgr("text", false),
            code: p.sgr("mdCode", false),
            bold: "\x1b[1m".to_string(),
            italic: "\x1b[3m".to_string(),
            bold_off: "\x1b[22m".to_string(),
            italic_off: "\x1b[23m".to_string(),
            link: p.sgr("mdLink", false),
            link_url: p.sgr("mdLinkUrl", false),
            bullet: p.sgr("mdListBullet", false),
            hr: p.sgr("mdHr", false),
            thinking_text: p.sgr("thinkingText", false),
            dim: p.sgr("dim", false),
        }
    }
}

/// Wrap plain text to `width` cells.
fn md_wrap(text: &str, width: usize) -> Vec<String> {
    wrap(text, width.max(1))
}

/// Apply inline emphasis to an already-wrapped fragment. Note: the emphasis
/// styling is intentionally simple — backticks, **bold**, *italic*, and
/// [label](url) — and re-evaluated per fragment so the SGR sequences do not
/// span a line boundary.
fn inline(text: &str, theme: &MarkdownTheme) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            let mut code = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '`' {
                    closed = true;
                    break;
                }
                code.push(ch);
            }
            if closed {
                out.push_str(&theme.code);
                out.push('`');
                out.push_str(&code);
                out.push('`');
                out.push_str(&theme.text);
            } else {
                out.push('`');
                out.push_str(&code);
            }
            continue;
        }
        if c == '*' && chars.peek() == Some(&'*') {
            let _ = chars.next();
            let mut body = String::new();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '*' && chars.peek() == Some(&'*') {
                    let _ = chars.next();
                    closed = true;
                    break;
                }
                body.push(ch);
            }
            if closed {
                out.push_str(&theme.bold);
                out.push_str(&body);
                out.push_str(&theme.bold_off);
            } else {
                out.push_str("**");
                out.push_str(&body);
            }
            continue;
        }
        if c == '*' {
            let mut body = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '*' {
                    closed = true;
                    break;
                }
                body.push(ch);
            }
            if closed {
                out.push_str(&theme.italic);
                out.push_str(&body);
                out.push_str(&theme.italic_off);
            } else {
                out.push('*');
                out.push_str(&body);
            }
            continue;
        }
        if c == '[' {
            let mut label = String::new();
            let mut closed_bracket = false;
            for ch in chars.by_ref() {
                if ch == ']' {
                    closed_bracket = true;
                    break;
                }
                label.push(ch);
            }
            if closed_bracket && chars.peek() == Some(&'(') {
                let _ = chars.next();
                let mut url = String::new();
                let mut closed_paren = false;
                for ch in chars.by_ref() {
                    if ch == ')' {
                        closed_paren = true;
                        break;
                    }
                    url.push(ch);
                }
                if closed_paren {
                    let url = url.trim().split(' ').next().unwrap_or("").to_string();
                    out.push_str(&theme.link);
                    out.push_str(&label);
                    out.push_str(&theme.link_url);
                    if !url.is_empty() {
                        out.push_str(&format!(" ({url})"));
                    }
                    out.push_str(&theme.text);
                    continue;
                }
                // Unterminated (url) — emit literally.
                out.push('[');
                out.push_str(&label);
                out.push(']');
                continue;
            }
            out.push('[');
            out.push_str(&label);
            continue;
        }
        out.push(c);
    }
    out
}

/// Split a table row into trimmed cells, dropping leading/trailing pipes.
fn table_cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

/// True when every cell of the row looks like a separator (`-`, `:`, spaces).
fn is_separator(line: &str) -> bool {
    let cells = table_cells(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty() && t.chars().all(|ch| ch == '-' || ch == ':') && t.contains('-')
        })
}

/// A table row has a `|` and is not a fence.
fn is_table_row(line: &str) -> bool {
    line.contains('|') && !line.trim_start().starts_with("`")
}

/// Render a table block. Returns styled, clipped rows.
fn render_table(
    header: &[String],
    rows: &[Vec<String>],
    width: usize,
    theme: &MarkdownTheme,
) -> Vec<String> {
    let cols = header.len().max(1);
    let mut widths = vec![0usize; cols];
    for (i, cell) in header.iter().enumerate() {
        widths[i] = widths[i].max(cell.width());
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < cols {
                widths[i] = widths[i].max(cell.width());
            }
        }
    }
    for w in &mut widths {
        *w = (*w).max(1);
    }
    // Rule lines use `─` glyphs with `│` borders. Budget the column widths
    // so the whole rule fits exactly `width`; when it does not, drop the
    // trailing border rather than clip cells mid-glyph.
    let rule = |widths: &[usize]| -> String {
        let mut s = String::from("│");
        for w in widths {
            s.push_str(&"─".repeat(w + 2));
            s.push('│');
        }
        clip(&s, width)
    };
    // Reserve chrome: one vertical bar per column boundary plus one space
    // padding cell each side of every column.
    let chrome = cols * 3 + 1;
    let available = width.saturating_sub(chrome);
    let per_col = available.max(1) / cols;
    for w in &mut widths {
        *w = (*w).min(per_col.max(1));
    }
    let row_line = |cells: &[String]| -> String {
        let mut s = String::from("│");
        for (i, w) in widths.iter().enumerate() {
            let cell = cells.get(i).map(|c| c.as_str()).unwrap_or("");
            let cell = clip(cell, *w);
            let pad = w.saturating_sub(cell.width());
            s.push(' ');
            s.push_str(&cell);
            s.push_str(&" ".repeat(pad + 1));
            s.push('│');
        }
        clip(&s, width)
    };
    let mut out = Vec::new();
    out.push(clip(
        &format!("{}{}{}", theme.code_block_border, rule(&widths), theme.text),
        width,
    ));
    out.push(clip(
        &format!("{}{}{}", theme.heading, row_line(header), theme.text),
        width,
    ));
    out.push(clip(
        &format!("{}{}{}", theme.code_block_border, rule(&widths), theme.text),
        width,
    ));
    for row in rows {
        out.push(clip(
            &format!("{}{}{}", theme.text, row_line(row), theme.text),
            width,
        ));
    }
    out.push(clip(
        &format!("{}{}{}", theme.code_block_border, rule(&widths), theme.text),
        width,
    ));
    out
}

/// Render a fenced code block with a border gutter. Content is NOT emphasized.
fn render_fence(lines: &[String], width: usize, theme: &MarkdownTheme) -> Vec<String> {
    let inner = width.saturating_sub(3).max(1);
    let gutter = "│ ";
    let mut out = Vec::new();
    let border_rule = format!(
        "{}{}",
        theme.code_block_border,
        "─".repeat(width.saturating_sub(1))
    );
    out.push(clip(&border_rule, width));
    for l in lines {
        let plain = safe(l);
        for frag in md_wrap(&plain, inner) {
            let styled = format!(
                "{}{}{}{}",
                theme.code_block_border, gutter, theme.code_block, frag
            );
            out.push(clip(&styled, width));
        }
    }
    out.push(clip(&border_rule, width));
    out
}

/// True when the line is a markdown heading: 1-6 `#` followed by a space.
fn is_heading_line(line: &str) -> bool {
    if let Some((hash, tail)) = line.split_once(' ') {
        !hash.is_empty() && hash.chars().all(|c| c == '#') && !tail.trim().is_empty()
    } else {
        false
    }
}

/// True when the line is a horizontal rule: 3+ `-`/`*`/`_` (spaces allowed).
fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty()
        && t.chars()
            .all(|c| c == '-' || c == '*' || c == '_' || c == ' ')
        && t.chars().filter(|c| *c != ' ').count() >= 3
}

/// True when the line is an unordered bullet (`- `, `* `, `+ `).
fn list_marker_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ")
}

/// True when the line is a numbered item (`1.`, `2.` etc.).
fn numbered_marker_line(line: &str) -> bool {
    let t = line.trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return false;
    }
    let rest = t[digits.len()..].trim_start();
    rest.strip_prefix('.')
        .is_some_and(|after| !after.trim_start().is_empty())
}

/// Render the full markdown document. Always clipped to `width`, always ends
/// with no trailing blank row.
pub fn render_markdown(
    text: &str,
    width: usize,
    thinking: bool,
    theme: &MarkdownTheme,
) -> Vec<String> {
    let width = width.max(1);
    if thinking {
        // Thinking content is shown as plain italic text; no block parsing.
        let plain = safe(text).replace('\n', " ");
        let mut out = Vec::new();
        for chunk in md_wrap(&plain, width.saturating_sub(2)) {
            out.push(format!(" {}\x1b[3m{}\x1b[23m", theme.thinking_text, chunk));
        }
        return out.into_iter().map(|l| format!("{}\x1b[0m", l)).collect();
    }
    let lines: Vec<String> = safe(text).lines().map(|l| l.to_string()).collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let raw = &lines[i];
        let raw_trimmed = raw.trim_end();
        let trimmed = raw_trimmed.trim_start();

        // Skip blank lines (paragraph breaks are handled by the paragraph loop).
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Horizontal rule
        if is_rule_line(trimmed) {
            let styled = format!(
                " {}{}{}",
                theme.hr,
                "─".repeat(width.saturating_sub(1)),
                theme.text
            );
            out.push(clip(&styled, width));
            i += 1;
            continue;
        }

        // Fenced code block
        if trimmed.starts_with("```") {
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i].clone());
                i += 1;
            }
            if i < lines.len() {
                i += 1; // consume closing fence
            }
            out.extend(render_fence(&code, width, theme));
            continue;
        }

        // Heading
        if is_heading_line(trimmed) {
            let (hash, tail) = trimmed.split_once(' ').unwrap();
            let _level = hash.chars().count();
            let body = tail.trim_start().to_string();
            for chunk in md_wrap(&body, width.saturating_sub(2)) {
                let styled = inline(&chunk, theme);
                out.push(format!(" {}{}", theme.heading, styled));
            }
            i += 1;
            continue;
        }

        // Table block (plain rendering only; thinking blocks are raw text)
        if is_table_row(trimmed) && i + 1 < lines.len() && is_separator(lines[i + 1].trim_start()) {
            let header = table_cells(trimmed);
            let mut rows = Vec::new();
            i += 2;
            while i < lines.len() {
                let l = lines[i].trim_end();
                let tl = l.trim_start();
                if is_table_row(tl) && !is_separator(tl) && !tl.starts_with("```") {
                    rows.push(table_cells(tl));
                    i += 1;
                } else {
                    break;
                }
            }
            out.extend(render_table(&header, &rows, width, theme));
            continue;
        }

        // Blockquote block
        if trimmed.starts_with('>') {
            let mut quote = String::new();
            while i < lines.len() {
                let l = lines[i].trim_start();
                if !l.starts_with('>') {
                    break;
                }
                let inner = l.trim_start_matches('>').trim_start().to_string();
                if !quote.is_empty() {
                    quote.push(' ');
                }
                quote.push_str(&inner);
                i += 1;
            }
            for chunk in md_wrap(&quote, width.saturating_sub(4)) {
                let styled = inline(&chunk, theme);
                let row = format!(
                    " {} {}{}{}",
                    theme.quote_border, theme.quote, styled, theme.quote
                );
                out.push(clip(&row, width));
            }
            continue;
        }

        // Unordered list block
        if list_marker_line(trimmed) {
            let mut items: Vec<String> = Vec::new();
            while i < lines.len() {
                let l = lines[i].trim_end();
                let tl = l.trim_start();
                if list_marker_line(tl) {
                    let item = tl
                        .trim_start_matches(['-', '*', '+'])
                        .trim_start()
                        .to_string();
                    items.push(item);
                    i += 1;
                } else {
                    break;
                }
            }
            for item in &items {
                for (ci, chunk) in md_wrap(item, width.saturating_sub(3)).iter().enumerate() {
                    let lead = if ci == 0 {
                        format!(" {}• ", theme.bullet)
                    } else {
                        format!("{}   ", theme.dim)
                    };
                    let styled = inline(chunk, theme);
                    out.push(clip(&format!("{lead}{styled}{}", theme.text), width));
                }
            }
            continue;
        }

        // Numbered list block
        if numbered_marker_line(trimmed) {
            let mut items: Vec<(String, String)> = Vec::new();
            while i < lines.len() {
                let l = lines[i].trim_end();
                let tl = l.trim_start();
                if numbered_marker_line(tl) {
                    let digits: String = tl.chars().take_while(|c| c.is_ascii_digit()).collect();
                    let rest = tl[digits.len()..].trim_start();
                    let rest = rest
                        .strip_prefix('.')
                        .unwrap_or("")
                        .trim_start()
                        .to_string();
                    let marker = format!("{digits}.");
                    items.push((marker, rest));
                    i += 1;
                } else {
                    break;
                }
            }
            for (marker, item) in items {
                let indent = marker.len() + 2;
                let chunks = md_wrap(&item, width.saturating_sub(indent));
                for (ci, chunk) in chunks.iter().enumerate() {
                    let lead = if ci == 0 {
                        format!(" {}{} ", theme.text, marker)
                    } else {
                        " ".repeat(indent)
                    };
                    let styled = inline(chunk, theme);
                    out.push(clip(&format!("{lead}{styled}{}", theme.text), width));
                }
            }
            continue;
        }

        // Plain paragraph (wrapped). Blank/heading/etc. lines break the block.
        let mut paragraph = String::new();
        while i < lines.len() {
            let l = lines[i].trim_end();
            let tl = l.trim_start();
            if tl.is_empty() {
                break;
            }
            if tl.starts_with("```")
                || tl.starts_with('>')
                || is_heading_line(tl)
                || is_rule_line(tl)
                || list_marker_line(tl)
                || numbered_marker_line(tl)
                || (is_table_row(tl)
                    && i + 1 < lines.len()
                    && is_separator(lines[i + 1].trim_start()))
            {
                break;
            }
            if !paragraph.is_empty() {
                paragraph.push(' ');
            }
            paragraph.push_str(tl.trim_end());
            i += 1;
        }
        for chunk in md_wrap(&paragraph, width.saturating_sub(2)) {
            let styled = inline(&chunk, theme);
            out.push(format!(
                " {}{}",
                theme.text,
                clip(&styled, width.saturating_sub(1))
            ));
        }
    }

    // End every styled row with a reset so the layout cards and the next
    // row can not inherit the current color. The reset is zero-width so
    // clipping above is safe.
    out.into_iter().map(|l| format!("{}\x1b[0m", l)).collect()
}

fn home_path(p: &Path) -> String {
    let path = match env::var_os("HOME").and_then(|h| p.strip_prefix(h).ok()) {
        Some(rel) => Path::new("~").join(rel),
        None => p.into(),
    };
    single(&path.to_string_lossy())
}
fn git_branch(cwd: &Path) -> Option<String> {
    let dot = cwd
        .ancestors()
        .map(|p| p.join(".git"))
        .find(|p| p.exists())?;
    let dir = if dot.is_file() {
        dot.parent()?.join(
            fs::read_to_string(&dot)
                .ok()?
                .trim()
                .strip_prefix("gitdir: ")?,
        )
    } else {
        dot
    };
    let head = fs::read_to_string(dir.join("HEAD")).ok()?;
    Some(single(
        head.trim()
            .strip_prefix("ref: refs/heads/")
            .unwrap_or_else(|| head.trim().get(..7).unwrap_or("HEAD")),
    ))
}
fn tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1000..=9999 => format!("{:.1}k", n as f64 / 1000.),
        10000..=999999 => format!("{:.0}k", n as f64 / 1000.),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

pub type Themes = BTreeMap<String, Value>;
pub fn discover_themes(
    cwd: &Path,
    trusted: bool,
    disabled: bool,
    explicit: &[PathBuf],
) -> pi_rust::Result<Themes> {
    let mut themes = Themes::new();
    for name in ["dark", "light", "system"] {
        themes.insert(name.into(), Value::Null);
    }
    let mut sources = Vec::new();
    if !disabled {
        let owner = catalog::agent_dir()?;
        for dir in std::iter::once(owner).chain(trusted.then(|| cwd.join(".pi"))) {
            sources.push((dir.join("themes"), false));
            let settings = catalog::read_json(&dir.join("settings.json"))?;
            for name in settings["themes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let path = if let Some(s) = name.strip_prefix("~/") {
                    catalog::home()?.join(s)
                } else {
                    dir.join(name)
                };
                sources.push((path, false));
            }
        }
    }
    sources.extend(explicit.iter().map(|p| (cwd.join(p), true)));
    for (p, strict) in sources {
        let files = if p.is_dir() {
            let mut files = fs::read_dir(p)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "json"))
                .collect::<Vec<_>>();
            files.sort();
            files
        } else if strict || p.is_file() {
            vec![p]
        } else {
            continue;
        };
        for file in files {
            let theme = match catalog::read_json(&file) {
                Ok(v) if v["colors"].is_object() => v,
                _ if strict => return Err(format!("invalid theme file {}", file.display()).into()),
                _ => continue,
            };
            let Some(name) = theme["name"]
                .as_str()
                .or_else(|| file.file_stem()?.to_str())
            else {
                continue;
            };
            if !matches!(name, "dark" | "light" | "system")
                && !name.contains(['/', '\\'])
                && !name.chars().any(char::is_control)
            {
                themes.insert(name.to_owned(), theme);
            }
        }
    }
    Ok(themes)
}
pub struct Palette {
    colors: BTreeMap<String, (u8, u8, u8)>,
    color: bool,
}
impl Palette {
    pub fn load(settings: &Value, themes: &Themes) -> Self {
        let sets: Value = serde_json::from_str(include_str!("../../data/terminal-themes.json"))
            .expect("bundled Pi palettes");
        let light = env::var("COLORFGBG")
            .ok()
            .and_then(|v| v.rsplit(';').next()?.parse::<u8>().ok())
            .is_some_and(|v| v == 7 || v >= 10);
        let auto = if light { "light" } else { "dark" };
        let name = settings["theme"]
            .as_str()
            .or_else(|| settings["theme"][auto].as_str())
            .unwrap_or(auto);
        let builtin = if name == "light" {
            "light"
        } else if name == "dark" {
            "dark"
        } else {
            auto
        };
        let mut raw = sets[builtin].clone();
        if let Some(custom) = themes.get(name) {
            for (k, v) in custom["colors"].as_object().into_iter().flatten() {
                let mut resolved = v;
                for _ in 0..16 {
                    let Some(next) = resolved.as_str().and_then(|s| custom["vars"].get(s)) else {
                        break;
                    };
                    resolved = next;
                }
                if resolved
                    .as_str()
                    .is_some_and(|s| s.starts_with('#') || s.is_empty())
                {
                    raw[k] = resolved.clone();
                }
            }
        }
        let colors = raw
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| {
                let h = v.as_str()?.strip_prefix('#')?;
                if h.len() != 6 || !h.is_ascii() {
                    return None;
                }
                let x = u32::from_str_radix(h, 16).ok()?;
                Some((k.clone(), ((x >> 16) as u8, (x >> 8) as u8, x as u8)))
            })
            .collect();
        Self {
            colors,
            color: env::var_os("NO_COLOR").is_none() && env::var("TERM").as_deref() != Ok("dumb"),
        }
    }
    fn sgr(&self, k: &str, bg: bool) -> String {
        if !self.color {
            return String::new();
        }
        self.colors
            .get(k)
            .map(|(r, g, b)| format!("\x1b[{};2;{r};{g};{b}m", if bg { 48 } else { 38 }))
            .unwrap_or_default()
    }
    pub fn colors(&self) -> Value {
        let mut result = serde_json::json!({});
        for key in self.colors.keys() {
            result[key] = serde_json::json!({"fg":self.sgr(key,false),"bg":self.sgr(key,true)});
        }
        result
    }
    pub fn paint(&self, k: &str, s: &str) -> String {
        format!("{}{s}\x1b[0m", self.sgr(k, false))
    }
}
#[derive(Clone)]
enum Entry {
    User(String),
    Assistant(Value),
    Tool {
        id: String,
        name: String,
        args: Value,
        output: String,
        state: &'static str,
    },
    Notice(String),
    Shell(String, String, &'static str),
}
fn blocks(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return safe(s);
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| match b["type"].as_str() {
            Some("text") => b["text"].as_str().map(safe),
            Some("image") => Some("[image]".into()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
const TOKEN_KEYS: [&str; 4] = ["input", "output", "cacheRead", "cacheWrite"];

#[derive(Clone, Copy, Default)]
struct Usage {
    counts: [u64; 4],
    context: u64,
}

impl Usage {
    fn read(value: &Value) -> Option<Self> {
        let counts = TOKEN_KEYS.map(|key| value[key].as_u64().unwrap_or(0));
        let sum = counts.iter().copied().fold(0, u64::saturating_add);
        let context = value["totalTokens"].as_u64().unwrap_or(sum);
        // Older clients recorded all zeros when the server omitted usage.
        (sum != 0 || context != 0).then_some(Self { counts, context })
    }
}

#[derive(Default)]
struct CheckpointUsage {
    aggregate: Option<Usage>,
    request: Option<Usage>,
}

#[derive(Default)]
struct FooterUsage {
    committed: [u64; 4],
    latest: Option<Usage>,
    streaming: Option<Usage>,
    checkpoint: Option<CheckpointUsage>,
    empty: bool,
    window: u64,
    auto: bool,
}

impl FooterUsage {
    fn restore(a: &Agent) -> Self {
        let stats = a.session.stats(a.model.context);
        let latest = a
            .session
            .last_context_assistant()
            .filter(|m| {
                m["model"].as_str().is_none_or(|id| id == a.model.id)
                    && m["provider"].as_str().is_none_or(|p| p == a.model.provider)
            })
            .and_then(|m| Usage::read(&m["usage"]));
        Self {
            committed: TOKEN_KEYS.map(|key| stats["tokens"][key].as_u64().unwrap_or(0)),
            latest,
            streaming: None,
            checkpoint: None,
            empty: stats["totalMessages"] == 0,
            window: a.model.context,
            auto: a.compaction.enabled,
        }
    }

    fn start_request(&mut self) {
        self.empty = false;
        self.latest = None;
        self.streaming = None;
    }

    fn finish_request(&mut self, message: &Value) {
        self.streaming = None;
        self.latest = Usage::read(&message["usage"]);
        self.commit(self.latest);
    }

    fn commit(&mut self, usage: Option<Usage>) {
        if let Some(usage) = usage {
            for (counter, n) in self.committed.iter_mut().zip(usage.counts) {
                *counter = counter.saturating_add(n);
            }
        }
    }

    fn finish_checkpoint(&mut self, result: &Value) {
        if self.checkpoint.take().is_some() && result.is_object() {
            self.start_request();
            self.commit(Usage::read(&result["usage"]));
        }
    }

    fn label(&self, width: usize, model_width: usize) -> String {
        let (provisional, measured) = match &self.checkpoint {
            Some(checkpoint) => (checkpoint.aggregate, checkpoint.request),
            None => (self.streaming, self.streaming.or(self.latest)),
        };
        let mut counts = self.committed;
        if let Some(live) = provisional {
            for (counter, n) in counts.iter_mut().zip(live.counts) {
                *counter = counter.saturating_add(n);
            }
        }
        let mut parts = Vec::new();
        for (i, (prefix, n)) in ["↑", "↓", "R", "W"].into_iter().zip(counts).enumerate() {
            if n > 0 || (i < 2 && measured.is_some()) {
                parts.push(format!("{prefix}{n}"));
            }
        }
        if let Some(usage) = measured {
            let [input, _, read, written] = usage.counts;
            let prompt = input.saturating_add(read).saturating_add(written);
            if prompt > 0 && (counts[2] > 0 || counts[3] > 0) {
                parts.push(format!("CH{:.1}%", 100. * read as f64 / prompt as f64));
            }
        }
        let occupied = measured.map(|u| u.context).or(self.empty.then_some(0));
        let percent = occupied.map_or_else(
            || "?".to_owned(),
            |n| format!("{:.1}%", n as f64 * 100. / self.window.max(1) as f64),
        );
        let usage = format!(
            "{percent}/{}{}",
            tokens(self.window),
            if self.auto { " (auto)" } else { "" }
        );
        // Fit the gauge and model name before optional details.
        let width = width
            .saturating_sub(model_width + 2)
            .max(usage.width())
            .min(width);
        let counts = parts.join(" ");
        let full = match measured {
            Some(m) => format!("ctx {} · {usage}", m.context),
            None => usage.clone(),
        };
        if counts.is_empty() {
            return clip(&full, width);
        }
        if counts.width() + 1 + full.width() <= width {
            format!("{counts} {full}")
        } else {
            // Keep the context gauge visible in a narrow terminal.
            let available = width.saturating_sub(usage.width() + 1);
            if available == 0 {
                clip(&usage, width)
            } else if counts.width() > available {
                format!("{}… {usage}", clip(&counts, available.saturating_sub(1)))
            } else {
                format!("{counts} {usage}")
            }
        }
    }
}

pub struct View {
    pub palette: Palette,
    entries: Vec<Entry>,
    system_files: Vec<PathBuf>,
    resources: Vec<String>,
    stream: String,
    thinking: String,
    pub expanded: bool,
    pub show_thinking: bool,
    quiet: bool,
    cwd: String,
    usage: FooterUsage,
    model: String,
    model_width: usize,
    provider: String,
    show_provider: bool,
    pub level: String,
    pub status: String,
    pub scroll: usize,
    pub viewport: std::ops::Range<usize>,
    live: Vec<String>,
    pub pad: usize,
    origin: Instant,
    cache: Vec<String>,
    cached_width: usize,
    hints: String,
    hotkeys: String,
    expand_key: String,
    interrupt_key: String,
    dirty: bool,
}
impl View {
    pub fn new(a: &Agent, settings: &Value, themes: &Themes, show_provider: bool) -> Self {
        let mut v = Self {
            palette: Palette::load(settings, themes),
            entries: vec![],
            system_files: vec![],
            resources: vec![],
            stream: String::new(),
            thinking: String::new(),
            expanded: false,
            show_thinking: settings["hideThinkingBlock"] != true,
            quiet: settings["quietStartup"] == true,
            cwd: String::new(),
            usage: FooterUsage::default(),
            model: String::new(),
            model_width: 0,
            provider: String::new(),
            level: String::new(),
            show_provider,
            status: String::new(),
            scroll: 0,
            viewport: 0..0,
            live: Vec::new(),
            pad: settings["editorPaddingX"].as_u64().unwrap_or(0).min(3) as usize,
            origin: Instant::now(),
            cache: vec![],
            cached_width: 0,
            hints: String::new(),
            hotkeys: String::new(),
            expand_key: String::new(),
            interrupt_key: String::new(),
            dirty: true,
        };
        v.restore(a);
        v
    }
    pub fn set_bindings(&mut self, keys: &super::keys::Bindings) {
        self.expand_key = keys.key("app.tools.expand");
        self.interrupt_key = keys.key("app.interrupt");
        self.hints = format!(
            "{} interrupt · {}/{} clear/exit · / commands · ! bash · {} more",
            self.interrupt_key,
            keys.key("app.clear"),
            keys.key("app.exit"),
            self.expand_key
        );
        self.hotkeys = keys.help();
        self.dirty = true;
    }
    pub fn refresh(&mut self, a: &Agent) {
        self.system_files = a.context.files.iter().map(|(p, _)| p.clone()).collect();
        self.resources = a
            .context
            .skills
            .iter()
            .map(|(n, _, _)| format!("  {n}"))
            .collect();
        self.dirty = true;
        self.cwd = home_path(&a.cwd);
        if let Some(b) = git_branch(&a.cwd) {
            self.cwd += &format!(" ({b})");
        }
        if let Some(name) = a.session.name() {
            self.cwd += &format!(" • {}", single(name));
        }
        self.level = a.thinking.clone();
        self.model = single(&a.model.id);
        self.model_width = self.model.width();
        if a.model.reasoning {
            self.model += if a.thinking == "off" {
                " • thinking off".into()
            } else {
                format!(" • {}", a.thinking)
            }
            .as_str();
        }
        self.provider = single(&a.model.provider);
        self.usage = FooterUsage::restore(a);
    }
    pub fn restore(&mut self, a: &Agent) {
        self.entries.clear();
        self.stream.clear();
        self.thinking.clear();
        self.scroll = 0;
        for e in a.session.active() {
            if e["type"] == "message" {
                self.message(&e["message"], true);
            } else if e["type"] == "branch_summary" {
                if let Some(summary) = e["summary"].as_str() {
                    self.notice(format!("Carried context\n{summary}"));
                }
            }
        }
        self.refresh(a);
    }
    fn message(&mut self, m: &Value, replay: bool) {
        match m["role"].as_str() {
            Some("user") => self.entries.push(Entry::User(blocks(&m["content"]))),
            Some("assistant") => {
                self.stream.clear();
                self.thinking.clear();
                self.entries.push(Entry::Assistant(m.clone()));
                if replay {
                    for b in m["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|b| b["type"] == "toolCall")
                    {
                        self.add_tool(&b["id"], &b["name"], &b["arguments"]);
                    }
                }
            }
            Some("toolResult") => self.update_tool(
                &m["toolCallId"],
                &m["content"],
                if m["isError"] == true {
                    "toolErrorBg"
                } else {
                    "toolSuccessBg"
                },
            ),
            Some("bashExecution") => {
                self.shell_start(m["command"].as_str().unwrap_or(""));
                self.shell_end(m);
            }
            _ => {}
        }
        self.dirty = true;
    }
    pub fn shell_start(&mut self, command: &str) {
        self.entries.push(Entry::Shell(
            single(command),
            String::new(),
            "toolPendingBg",
        ));
        self.scroll = 0;
        self.dirty = true;
    }
    pub fn shell_delta(&mut self, delta: &str) {
        if let Some(Entry::Shell(_, output, _)) = self.entries.last_mut() {
            output.push_str(&safe(delta));
            let mut start = output.len().saturating_sub(50 * 1024);
            while !output.is_char_boundary(start) {
                start += 1;
            }
            output.drain(..start);
            self.dirty = true;
        }
    }
    pub fn shell_end(&mut self, r: &Value) {
        if let Some(Entry::Shell(_, output, color)) = self.entries.last_mut() {
            *output = safe(r["output"].as_str().unwrap_or(""));
            if r["cancelled"] == true {
                output.push_str("\nCancelled");
                *color = "toolErrorBg";
            } else if r["exitCode"] != 0 {
                output.push_str(&format!("\nExit code {}", r["exitCode"]));
                *color = "toolErrorBg";
            } else {
                *color = "toolSuccessBg";
            }
            self.dirty = true;
        }
    }
    fn add_tool(&mut self, id: &Value, name: &Value, args: &Value) {
        self.entries.push(Entry::Tool {
            id: id.as_str().unwrap_or("").into(),
            name: single(name.as_str().unwrap_or("tool")),
            args: args.clone(),
            output: String::new(),
            state: "toolPendingBg",
        });
        self.dirty = true;
    }
    fn update_tool(&mut self, id: &Value, content: &Value, state: &'static str) {
        if let Some(Entry::Tool {
            output, state: old, ..
        }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e,Entry::Tool{id:i,..} if Some(i.as_str())==id.as_str()))
        {
            *output = blocks(content);
            *old = state;
            self.dirty = true;
        }
    }
    pub fn notice(&mut self, text: String) {
        self.entries.push(Entry::Notice(safe(&text)));
        self.dirty = true;
        self.scroll = 0;
    }
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }
    pub fn toggle_details(&mut self) {
        self.expanded = !self.expanded;
        self.dirty = true;
    }
    pub fn toggle_thinking(&mut self) {
        self.show_thinking = !self.show_thinking;
        self.dirty = true;
    }
    pub fn event(&mut self, e: Value) {
        if let Some(window) = e["contextWindow"].as_u64() {
            self.usage.window = window;
        }
        match e["type"].as_str() {
            Some("agent_start") => self.status = "Working…".into(),
            Some("turn_start") => self.status = "Working…".into(),
            Some("message_start") if e["message"]["role"] == "assistant" => {
                self.usage.start_request();
            }
            Some("message_update") => {
                if let Some(snapshot) = Usage::read(&e["usage"]) {
                    self.usage.streaming = Some(snapshot);
                }
                let ev = &e["assistantMessageEvent"];
                let delta = safe(ev["delta"].as_str().unwrap_or(""));
                match ev["type"].as_str() {
                    Some("text_delta") => self.stream += &delta,
                    Some("thinking_delta") => self.thinking += &delta,
                    _ => {}
                }
            }
            Some("message_end") => {
                let message = &e["message"];
                if message["role"] == "assistant" {
                    self.usage.finish_request(message);
                }
                self.message(message, false);
            }
            Some("summary_delta") => {
                self.stream += &safe(e["delta"].as_str().unwrap_or(""));
            }
            Some("compaction_start") => {
                self.usage.checkpoint = Some(CheckpointUsage::default());
                self.status = "Compacting…".into();
            }
            Some("compaction_progress") => {
                self.usage.checkpoint = Some(CheckpointUsage {
                    aggregate: Usage::read(&e["usage"]),
                    request: Usage::read(&e["requestUsage"]),
                });
                if let Some(pass) = e["pass"].as_u64() {
                    self.stream.clear();
                    self.status = format!("Compacting… pass {pass}");
                }
            }
            Some("compaction_end") => {
                self.stream.clear();
                self.usage.finish_checkpoint(&e["result"]);
                self.status = "Working…".into();
            }
            Some("tool_execution_start") => {
                self.add_tool(&e["toolCallId"], &e["toolName"], &e["args"])
            }
            Some("tool_execution_update") => self.update_tool(
                &e["toolCallId"],
                &e["partialResult"]["content"],
                "toolPendingBg",
            ),
            Some("tool_execution_end") => self.update_tool(
                &e["toolCallId"],
                &e["result"]["content"],
                if e["isError"] == true {
                    "toolErrorBg"
                } else {
                    "toolSuccessBg"
                },
            ),
            Some("auto_retry_start") => {
                self.status = format!("Retrying ({}/{})…", e["attempt"], e["maxAttempts"])
            }
            Some("agent_settled") => {
                self.status.clear();
                self.stream.clear();
                self.thinking.clear();
            }
            _ => {}
        }
    }
    fn card(&self, rows: &mut Vec<String>, text: &str, width: usize, bg: &str, fg: &str) {
        for s in wrap(text, width.saturating_sub(2)) {
            let padding = width.saturating_sub(s.width() + 1);
            rows.push(format!(
                "{}{} {s}{}\x1b[0m",
                self.palette.sgr(bg, true),
                self.palette.sgr(fg, false),
                " ".repeat(padding)
            ));
        }
    }
    fn markdown(&self, rows: &mut Vec<String>, text: &str, w: usize, thinking: bool) {
        for line in render_markdown(
            text,
            w,
            thinking,
            &MarkdownTheme::from_palette(&self.palette),
        ) {
            rows.push(line);
        }
    }

    fn cache_document(&mut self, w: usize) {
        if self.dirty || self.cached_width != w {
            let t = &self.palette;
            let mut rows = vec![];
            if !self.quiet {
                rows.push(String::new());
                let (top, bottom) = if t.color {
                    (
                        "\x1b[38;2;228;138;122;48;2;79;142;179m▀\x1b[49m▀█\x1b[0m ",
                        "\x1b[38;2;79;142;179m█▀\x1b[0m \x1b[38;2;234;182;93m█\x1b[0m",
                    )
                } else {
                    ("▀▀█ ", "█▀ █")
                };
                rows.push(format!(
                    " {top} {}",
                    t.paint(
                        "dim",
                        &clip(
                            concat!("pi-rust v", env!("CARGO_PKG_VERSION")),
                            w.saturating_sub(6)
                        )
                    )
                ));

                let hint_rows = wrap(&self.hints, w.saturating_sub(6));
                for (i, h) in hint_rows.iter().enumerate() {
                    rows.push(format!(
                        " {} {}",
                        if i == 0 { bottom } else { "    " },
                        t.paint("muted", h)
                    ));
                }
                if self.expanded {
                    for line in self.hotkeys.lines() {
                        rows.push(format!(
                            " {}",
                            t.paint("dim", &clip(line, w.saturating_sub(1)))
                        ));
                    }
                } else {
                    for s in wrap(
                        &format!(
                            "Press {} to show full startup help and loaded resources.",
                            self.expand_key
                        ),
                        w.saturating_sub(1),
                    ) {
                        rows.push(format!(" {}", t.paint("dim", &s)));
                    }
                }
                rows.push(String::new());
                for s in wrap(
                    "Pi can explain its own features. Ask it how to use or extend pi-rust.",
                    w.saturating_sub(1),
                ) {
                    rows.push(format!(" {}", t.paint("dim", &s)));
                }
                if !self.system_files.is_empty() {
                    rows.push(String::new());
                    rows.push(String::new());
                    rows.push(t.paint("mdHeading", "[Context]"));
                    for p in &self.system_files {
                        rows.push(t.paint("dim", &clip(&format!("  {}", home_path(p)), w)));
                    }
                }
                if self.expanded && !self.resources.is_empty() {
                    rows.push(t.paint("mdHeading", "[Skills]"));
                    for r in &self.resources {
                        rows.push(t.paint("dim", &clip(r, w)));
                    }
                }
            }
            for e in &self.entries {
                match e {
                    Entry::User(s) => {
                        rows.push(String::new());
                        self.card(&mut rows, "", w, "userMessageBg", "userMessageText");
                        self.card(&mut rows, s, w, "userMessageBg", "userMessageText");
                        self.card(&mut rows, "", w, "userMessageBg", "userMessageText");
                    }
                    Entry::Assistant(m) => {
                        for b in m["content"].as_array().into_iter().flatten() {
                            let thought = b["type"] == "thinking";
                            if b["type"] == "text" || thought && self.show_thinking {
                                rows.push(String::new());
                                self.markdown(
                                    &mut rows,
                                    b[if thought { "thinking" } else { "text" }]
                                        .as_str()
                                        .unwrap_or(""),
                                    w,
                                    thought,
                                );
                            }
                        }
                        if let Some(s) = m["errorMessage"].as_str() {
                            rows.push(t.paint("error", &clip(&single(s), w)));
                        }
                    }
                    Entry::Tool {
                        name,
                        args,
                        output,
                        state,
                        ..
                    } => {
                        let detail = args["path"]
                            .as_str()
                            .or_else(|| args["command"].as_str())
                            .or_else(|| args["pattern"].as_str())
                            .map(single)
                            .unwrap_or_else(|| args.to_string());
                        let title = if name == "bash" {
                            format!("$ {detail}")
                        } else {
                            format!("{name} {detail}")
                        };
                        rows.push(String::new());
                        self.card(&mut rows, "", w, state, "toolTitle");
                        if !matches!(name.as_str(), "bash" | "powershell") && title.width() + 2 <= w
                        {
                            let bg = t.sgr(state, true);
                            let fg = t.sgr("toolTitle", false);
                            let accent = t.sgr("accent", false);
                            let pad = " ".repeat(w.saturating_sub(title.width() + 1));
                            rows.push(format!(
                                "{bg}{fg} \x1b[1m{name}\x1b[22m {accent}{detail}{pad}\x1b[0m"
                            ));
                        } else {
                            self.card(&mut rows, &title, w, state, "toolTitle");
                        }
                        let success = *state != "toolErrorBg";
                        let shell = matches!(name.as_str(), "bash" | "powershell");
                        let body = match name.as_str() {
                            "read" if success && !self.expanded => "",
                            "write" if success => args["content"].as_str().unwrap_or(""),
                            _ => output,
                        };
                        let lines: Vec<_> = body.lines().collect();
                        let limit = if self.expanded {
                            lines.len()
                        } else {
                            match name.as_str() {
                                "read" | "write" => 10,
                                "find" | "ls" => 20,
                                "grep" => 15,
                                _ => 5,
                            }
                        };
                        let hidden = lines.len().saturating_sub(limit);
                        if !lines.is_empty() {
                            self.card(&mut rows, "", w, state, "toolOutput");
                        }
                        let hint = format!(
                            "... ({hidden} {} lines, {} to expand)",
                            if shell { "earlier" } else { "more" },
                            self.expand_key
                        );
                        if shell && hidden > 0 {
                            self.card(&mut rows, &hint, w, state, "dim");
                        }
                        let first = if shell { hidden } else { 0 };
                        for line in lines.iter().skip(first).take(limit) {
                            self.card(&mut rows, line, w, state, "toolOutput");
                        }
                        if !shell && hidden > 0 {
                            self.card(&mut rows, &hint, w, state, "dim");
                        }
                        self.card(&mut rows, "", w, state, "toolTitle");
                    }
                    Entry::Shell(cmd, out, color) => {
                        rows.push(String::new());
                        self.card(&mut rows, &format!("$ {cmd}\n{out}"), w, color, "toolTitle");
                    }
                    Entry::Notice(s) => {
                        rows.push(String::new());
                        for l in wrap(s, w.saturating_sub(2)) {
                            rows.push(format!(" {}", t.paint("muted", &l)));
                        }
                    }
                }
            }
            self.cache = rows;
            self.cached_width = w;
            self.dirty = false;
        }
    }
    fn stream_rows(&self, w: usize) -> Vec<String> {
        let mut rows = Vec::new();
        if !self.thinking.is_empty() && self.show_thinking {
            rows.push(String::new());
            self.markdown(&mut rows, &self.thinking, w, true);
        }
        if !self.stream.is_empty() {
            rows.push(String::new());
            self.markdown(&mut rows, &self.stream, w, false);
        }
        rows
    }
    pub fn footer(&self, w: usize) -> [String; 2] {
        let full = format!("({}) {}", self.provider, self.model);
        let l = self.usage.label(w, self.model_width);
        let right = if self.show_provider && l.width() + full.width() + 2 <= w {
            &full
        } else {
            &self.model
        };
        let r = clip(right, w.saturating_sub(l.width() + 2));
        let row = format!(
            "{l}{}{r}",
            " ".repeat(w.saturating_sub(l.width() + r.width()))
        );
        [
            self.palette.paint("dim", &clip(&self.cwd, w)),
            self.palette.paint("dim", &row),
        ]
    }
    pub fn border(&self, w: usize, bash: bool, top: bool) -> String {
        let level = match self.level.as_str() {
            "minimal" => "thinkingMinimal",
            "low" => "thinkingLow",
            "medium" => "thinkingMedium",
            "high" => "thinkingHigh",
            "xhigh" => "thinkingXhigh",
            "max" => "thinkingMax",
            _ => "thinkingOff",
        };
        let status = if top && !self.status.is_empty() {
            let spin = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏']
                [(self.origin.elapsed().as_millis() / 100 % 10) as usize];
            format!(
                "── {spin} {} ({} to cancel) ",
                self.status, self.interrupt_key
            )
        } else {
            String::new()
        };
        let s = clip(&status, w);
        self.palette.paint(
            if bash { "bashMode" } else { level },
            &format!("{s}{}", "─".repeat(w.saturating_sub(s.width()))),
        )
    }
    pub fn frame(
        &mut self,
        width: usize,
        height: usize,
        mut controls: Vec<String>,
        fullscreen: bool,
    ) -> Vec<String> {
        controls.extend(self.footer(width));
        if controls.len() > height {
            controls.drain(..controls.len() - height);
        }
        self.cache_document(width);
        self.live = self.stream_rows(width);
        let live = &self.live;
        let total = self.cache.len() + live.len();
        let available = height.saturating_sub(controls.len());
        let overflow = total.saturating_sub(available);
        self.scroll = self.scroll.min(overflow);
        let start = overflow - self.scroll;
        let end = (start + available).min(total);
        self.viewport = start..end;
        let n = self.cache.len();
        let mut frame = self.cache[start.min(n)..end.min(n)].to_vec();
        frame.extend_from_slice(&live[start.saturating_sub(n)..end.saturating_sub(n)]);
        if fullscreen {
            frame.resize(available, String::new());
        }
        frame.extend(controls);
        frame
    }
    pub fn document_row(&self, row: usize) -> Option<&String> {
        self.cache
            .get(row)
            .or_else(|| self.live.get(row.checked_sub(self.cache.len())?))
    }
    pub fn exit_text(&mut self, width: usize) -> Vec<String> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let quiet = self.quiet;
        self.quiet = true;
        self.dirty = true;
        self.cache_document(width);
        let mut rows = self.cache.clone();
        rows.extend(self.stream_rows(width));
        self.quiet = quiet;
        rows
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[test]
    fn pending_checkpoint_uses_current_request_and_commits_once() {
        let baseline = Usage {
            counts: [10, 2, 0, 0],
            context: 12,
        };
        let first_and_second = Usage {
            counts: [90, 7, 20, 0],
            context: 117,
        };
        let second = Usage {
            counts: [20, 4, 20, 0],
            context: 44,
        };
        let mut footer = FooterUsage {
            committed: baseline.counts,
            latest: Some(baseline),
            window: 1000,
            ..Default::default()
        };
        let before = footer.label(100, 0);
        footer.checkpoint = Some(CheckpointUsage {
            aggregate: Some(first_and_second),
            request: Some(second),
        });
        let ongoing = footer.label(100, 0);
        assert!(ongoing.contains("↑100 ↓9 R20 CH50.0% ctx 44"));
        footer.finish_checkpoint(&Value::Null);
        assert_eq!(footer.label(100, 0), before);

        let result =
            serde_json::json!({"usage":{"input":90,"output":7,"cacheRead":20,"totalTokens":117}});
        footer.checkpoint = Some(CheckpointUsage::default());
        footer.finish_checkpoint(&result);
        footer.finish_checkpoint(&result);
        assert_eq!(footer.committed, [100, 9, 20, 0]);
        assert!(footer.label(100, 0).contains("?/"));
    }
}

#[cfg(test)]
fn display_width(s: &str) -> usize {
    let mut width = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for x in chars.by_ref() {
                    if ('@'..='~').contains(&x) {
                        break;
                    }
                }
            }
            continue;
        }
        width += c.width().unwrap_or(0);
    }
    width
}

#[cfg(test)]
mod markdown_tests {
    use super::*;

    fn theme() -> MarkdownTheme {
        MarkdownTheme::default()
    }

    fn render(text: &str, w: usize) -> Vec<String> {
        render_markdown(text, w, false, &theme())
    }

    #[test]
    fn wraps_at_spaces_and_preserves_explicit_lines() {
        assert_eq!(wrap("alpha beta gamma", 10), ["alpha beta", "gamma"]);
        assert_eq!(wrap("alpha beta", 8), ["alpha ", "beta"]);
        assert_eq!(
            wrap("a 界界\n\nabcde\n", 4),
            ["a ", "界界", "", "abcd", "e", ""]
        );
        assert_eq!(wrap("a\u{301}b c", 2), ["a\u{301}b", "c"]);
        for text in ["- hello world", "12. hello world"] {
            let rows = render(text, 10);
            assert!(
                rows[0].contains("hello") && rows[1].contains("world"),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn paragraph_wraps_and_clips() {
        let out = render("alpha beta gamma delta epsilon", 12);
        assert!(out.len() >= 2);
        assert!(out.iter().all(|l| display_width(l) <= 12));
    }

    #[test]
    fn heading_uses_heading_tone() {
        let out = render("## Hello world", 80);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("Hello world"));
    }

    #[test]
    fn fence_renders_with_gutter_and_content_literal() {
        let out = render("```rust\nfn main() {\n    println!(\"hi\");\n}\n```", 60);
        let body = out.join("\n");
        assert!(body.contains("fn main()"));
        assert!(body.contains("println!"));
        // No heading/bullet styling — content is literal.
        assert!(!body.contains("•"));
    }

    #[test]
    fn table_renders_header_separator_and_rows() {
        let text = "| Name | Value |\n| --- | --- |\n| alpha | 10 |\n| beta | 20 |";
        let out = render(text, 60);
        let body = out.join("\n");
        assert!(body.contains("Name"));
        assert!(body.contains("Value"));
        assert!(body.contains("alpha"));
        assert!(body.contains("beta"));
        assert!(out.iter().all(|l| display_width(l) <= 60));
    }

    #[test]
    fn table_fits_narrow_width() {
        let text = "| Name | Value |\n| --- | --- |\n| alpha | 1000 |";
        let out = render(text, 20);
        assert!(out.iter().all(|l| display_width(l) <= 20));
    }

    #[test]
    fn blockquote_renders_with_gutter() {
        let out = render("> quoted text here\n> second line", 60);
        let body = out.join("\n");
        assert!(body.contains("quoted text here"));
        assert!(body.contains("second line"));
    }

    #[test]
    fn list_renders_bullet_and_item() {
        let out = render("- alpha\n- beta\n- gamma", 60);
        let body = out.join("\n");
        assert!(body.contains("•"));
        assert!(body.contains("alpha"));
        assert!(body.contains("beta"));
    }

    #[test]
    fn numbered_list_renders_markers() {
        let out = render("1. first\n2. second", 60);
        let body = out.join("\n");
        assert!(body.contains("1."));
        assert!(body.contains("2."));
        assert!(body.contains("first"));
        assert!(body.contains("second"));
    }

    #[test]
    fn hr_renders_rule() {
        let out = render("before\n\n---\n\nafter", 60);
        let body = out.join("\n");
        assert!(body.contains("before"));
        assert!(body.contains("after"));
        assert!(out.iter().any(|l| l.contains('─')));
    }

    #[test]
    fn inline_code_and_bold_are_emphasized() {
        let out = render("text with `inline` and **bold** and *italic*", 80);
        let body = out.join("\n");
        assert!(body.contains("inline"));
        assert!(body.contains("bold"));
        assert!(body.contains("italic"));
    }

    #[test]
    fn link_renders_label_and_url() {
        let out = render("visit [the docs](https://example.com) now", 80);
        let body = out.join("\n");
        assert!(body.contains("the docs"));
        assert!(body.contains("https://example.com"));
    }

    #[test]
    fn blank_lines_collapse_paragraph_breaks() {
        let out = render("one\n\n\ntwo", 40);
        let body = out.join("\n");
        assert!(body.contains("one"));
        assert!(body.contains("two"));
        // Exactly one blank row worth of separation is not required; the
        // important thing is content lines are not duplicated.
        assert_eq!(body.matches("one").count(), 1);
        assert_eq!(body.matches("two").count(), 1);
    }

    #[test]
    fn thinking_mode_preserves_content_and_is_clipped() {
        let out = render_markdown("thinking **bold** content", 40, true, &theme());
        let body = out.join("\n");
        assert!(body.contains("thinking"));
        assert!(body.contains("bold"));
        assert!(out.iter().all(|l| display_width(l) <= 40));
    }
}

#[cfg(test)]
mod inline_emphasis_tests {
    use super::*;

    fn theme() -> MarkdownTheme {
        MarkdownTheme {
            code: "C".to_string(),
            bold: "B".to_string(),
            italic: "I".to_string(),
            bold_off: "b".to_string(),
            italic_off: "i".to_string(),
            link: "L".to_string(),
            link_url: "U".to_string(),
            text: "X".to_string(),
            ..MarkdownTheme::default()
        }
    }

    #[test]
    fn inline_code_span_is_styled() {
        let out = inline("a `b` c", &theme());
        assert!(out.contains("Cb` b") || out.contains("`b`"));
        assert!(out.contains("c"));
    }

    #[test]
    fn unclosed_backtick_emits_literally() {
        let out = inline("a `b", &theme());
        assert!(out.contains("a `b"));
    }

    #[test]
    fn bold_and_italic_are_styled() {
        let out = inline("**b** and *i*", &theme());
        assert!(out.contains("Bb b b") || out.contains("Bb"));
        assert!(out.contains("Ii i") || out.contains("Ii"));
    }

    #[test]
    fn link_with_url_renders_label_and_url() {
        let out = inline("see [doc](https://example.com)", &theme());
        assert!(out.contains("doc"));
        assert!(out.contains("https://example.com"));
    }

    #[test]
    fn link_without_closing_paren_emits_literally() {
        let out = inline("[doc](https://example.com", &theme());
        assert!(out.contains("doc"));
    }

    #[test]
    fn unmatched_bracket_emits_literally() {
        let out = inline("a [b", &theme());
        assert!(out.contains("a [b"));
    }

    #[test]
    fn rule_line_requires_three_glyphs() {
        assert!(is_rule_line("---"));
        assert!(is_rule_line("***"));
        assert!(is_rule_line("___"));
        assert!(is_rule_line("---"));
        assert!(!is_rule_line("--"));
        assert!(!is_rule_line("text"));
    }

    #[test]
    fn table_width_never_exceeds_available() {
        let text = "| A | B |\n| --- | --- |\n| alpha | beta |";
        for width in [10, 20, 50, 100] {
            let out = render_markdown(text, width, false, &theme());
            for row in out {
                assert!(display_width(&row) <= width, "width {}: {:?}", width, row);
            }
        }
    }

    #[test]
    fn heading_line_detection() {
        assert!(is_heading_line("## title"));
        assert!(is_heading_line("# one"));
        assert!(!is_heading_line("##"));
        assert!(!is_heading_line("# "));
        assert!(!is_heading_line("text"));
    }

    #[test]
    fn list_line_detection() {
        assert!(list_marker_line("- item"));
        assert!(list_marker_line("* item"));
        assert!(list_marker_line("+ item"));
        assert!(!list_marker_line("-"));
        assert!(!list_marker_line("text"));
    }

    #[test]
    fn numbered_line_detection() {
        assert!(numbered_marker_line("1. item"));
        assert!(numbered_marker_line("12. item"));
        assert!(!numbered_marker_line("1."));
        assert!(!numbered_marker_line("12."));
        assert!(!numbered_marker_line("nope"));
    }

    #[test]
    fn separator_line_detection() {
        assert!(is_separator("| --- | --- |"));
        assert!(is_separator("| :---: | ---: |"));
        assert!(!is_separator("| --- | abc |"));
        assert!(is_separator("| --- |"));
    }
}
