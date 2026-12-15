//! SGR mouse coordinates are one-based. Store transcript positions in
//! document rows so the anchor survives scrolling in either direction.
use super::{safe, view::component_cells, Editor};
use std::io::Write;
use unicode_width::UnicodeWidthChar;

type Point = (usize, usize); // row, cell

#[derive(Default)]
pub(super) struct Mouse {
    selection: Option<Selection>,
    pointer: Option<Point>,
}

struct Selection {
    anchor: Point,
    focus: Point,
    transcript: bool,
}

fn report(key: &str) -> Option<(u8, Point, bool)> {
    let release = key.ends_with('m');
    let mut fields = key.strip_prefix('<')?.strip_suffix(['M', 'm'])?.split(';');
    let button = fields.next()?.parse().ok()?;
    let column = fields.next()?.parse::<usize>().ok()?.checked_sub(1)?;
    let row = fields.next()?.parse::<usize>().ok()?.checked_sub(1)?;
    Some((button, (row, column), release))
}

// Snap either half of a wide character to the entire character. Keep
// combining marks with their base, including at the right boundary.
fn span(text: &str, left: usize, right: usize) -> std::ops::Range<usize> {
    let mut cell = 0;
    let mut start = None;
    for (i, ch) in text.char_indices() {
        let width = ch.width().unwrap_or(0);
        if width == 0 {
            continue;
        }
        if cell > right {
            return start.unwrap_or(i)..i;
        }
        cell += width;
        if cell > left {
            start.get_or_insert(i);
        }
    }
    start.unwrap_or(text.len())..text.len()
}

impl Selection {
    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let first = self.anchor.min(self.focus);
        let last = self.anchor.max(self.focus);
        if first == last || row < first.0 || row > last.0 {
            return None;
        }
        Some((
            if row == first.0 { first.1 } else { 0 },
            if row == last.0 { last.1 } else { usize::MAX },
        ))
    }
}

impl Editor {
    pub(super) fn highlight(&mut self, rows: &mut [String]) {
        let Some(selection) = &mut self.mouse.selection else {
            return;
        };
        let viewport = &self.view.viewport;
        let offset = if selection.transcript {
            viewport.start
        } else {
            0
        };
        if let Some((y, x)) = self.mouse.pointer {
            let row = if selection.transcript {
                y.min(viewport.len().saturating_sub(1))
            } else {
                y
            };
            selection.focus = (offset + row, x);
        }
        for (y, line) in rows.iter_mut().enumerate() {
            if selection.transcript && y >= viewport.len() {
                break;
            }
            let Some((left, right)) = selection.columns(offset + y) else {
                continue;
            };
            let plain = safe(line);
            let range = span(&plain, left, right);
            if !range.is_empty() {
                let cells = |s: &str| s.chars().filter_map(UnicodeWidthChar::width).sum::<usize>();
                let before = cells(&plain[..range.start]);
                let selected = &plain[range];
                let prefix = component_cells(line, 0, before).0;
                let suffix = component_cells(line, before + cells(selected), self.size.0).0;
                *line = format!("{prefix}\x1b[7m{selected}\x1b[0m{suffix}");
            }
        }
    }

    fn selected_text(&self) -> Option<String> {
        let selection = self.mouse.selection.as_ref()?;
        let first = selection.anchor.min(selection.focus);
        let last = selection.anchor.max(selection.focus);
        if first == last {
            return None;
        }
        let mut result = String::new();
        for row in first.0..=last.0 {
            let line = if selection.transcript {
                self.view.document_row(row)?
            } else {
                self.last_rows.get(row)?
            };
            let plain = safe(line);
            let (left, right) = selection.columns(row)?;
            if row != first.0 {
                result.push('\n');
            }
            let part = &plain[span(&plain, left, right)];
            result.push_str(if row == last.0 {
                part
            } else {
                part.trim_end_matches(' ')
            });
        }
        Some(result)
    }

    pub(super) fn mouse_key(&mut self, key: &str) -> bool {
        if !self.mouse_capture {
            return false;
        }
        if let Some((button, (y, x), release)) = report(key) {
            let y = y.min(self.size.1 - 1);
            let x = x.min(self.size.0 - 1);
            // Ignore Shift, Meta and Control bits on mouse reports.
            match (button & !(4 | 8 | 16), release) {
                (64, false) => self.view.scroll = self.view.scroll.saturating_add(3),
                (65, false) => self.view.scroll = self.view.scroll.saturating_sub(3),
                (0, false) => {
                    let transcript = y < self.view.viewport.len();
                    let anchor = (
                        if transcript {
                            self.view.viewport.start + y
                        } else {
                            y
                        },
                        x,
                    );
                    self.mouse.selection = Some(Selection {
                        anchor,
                        focus: anchor,
                        transcript,
                    });
                    self.mouse.pointer = Some((y, x));
                }
                (32, false) | (0, true) if self.mouse.pointer.is_some() => {
                    self.mouse.pointer = Some((y, x));
                    self.redraw();
                    if release {
                        self.mouse.pointer = None;
                        if let Some(text) = self.selected_text() {
                            self.clipboard = text;
                        } else {
                            self.mouse = Mouse::default();
                        }
                    }
                    return true;
                }
                _ => {}
            }
            self.redraw();
            return true;
        }
        if self.mouse.selection.is_none() {
            return false;
        }
        if matches!(key, "pageup" | "pagedown" | "ctrl+pageup" | "ctrl+pagedown") {
            return false;
        }
        let copy = self.keys.matches("app.selection.copy", key) && self.mouse.pointer.is_none();
        self.mouse = Mouse::default();
        if copy && !self.clipboard.is_empty() {
            let data = pi_rust::tool::base64(self.clipboard.as_bytes());
            let _ = write!(self.terminal, "\x1b]52;c;{data}\x07");
            let _ = self.terminal.flush();
        }
        self.redraw();
        copy || key == "escape"
    }

    pub(super) fn drag_tick(&mut self) {
        let Some((row, _)) = self.mouse.pointer else {
            return;
        };
        let Some(s) = &self.mouse.selection else {
            return;
        };
        if !s.transcript || s.anchor == s.focus {
            return;
        }
        if row == 0 {
            self.view.scroll = self.view.scroll.saturating_add(1);
        } else if row + 1 >= self.view.viewport.len() {
            self.view.scroll = self.view.scroll.saturating_sub(1);
        } else {
            return;
        }
        self.redraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cell_boundaries() {
        let text = "a界e\u{301}z";
        assert_eq!(&text[span(text, 2, 3)], "界e\u{301}");
        assert_eq!(&text[span(text, 1, 1)], "界");
    }
    #[test]
    fn reverse_drag() {
        let s = Selection {
            anchor: (8, 2),
            focus: (4, 3),
            transcript: true,
        };
        assert_eq!(s.columns(4), Some((3, usize::MAX)));
        assert_eq!(s.columns(6), Some((0, usize::MAX)));
        assert_eq!(s.columns(8), Some((0, 2)));
        assert_eq!(s.columns(9), None);
    }
}
