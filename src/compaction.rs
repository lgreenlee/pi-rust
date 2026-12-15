//! Retain recent messages and commit a summary only after local inference succeeds.
use crate::{
    agent::{Agent, Control},
    catalog::Model,
    context::text,
    session::ContextEntry,
    wire, Result,
};
use serde_json::{json, Value};

pub struct Settings {
    pub enabled: bool,
    pub reserve: u64,
    pub keep: u64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve: 16384,
            keep: 20000,
        }
    }
}
impl Settings {
    pub fn load(settings: &Value) -> Self {
        let config = &settings["compaction"];
        let defaults = Self::default();
        Self {
            enabled: config["enabled"].as_bool().unwrap_or(defaults.enabled),
            reserve: config["reserveTokens"].as_u64().unwrap_or(defaults.reserve),
            keep: config["keepRecentTokens"].as_u64().unwrap_or(defaults.keep),
        }
    }
}
fn estimate(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

fn requested_output(model: &Model) -> u64 {
    let params = &model.config["samplingParams"];
    if model.api == "openai-responses" {
        params["max_output_tokens"].as_u64()
    } else {
        params["max_completion_tokens"]
            .as_u64()
            .or(params["max_tokens"].as_u64())
    }
    .unwrap_or(model.max_tokens)
}

fn wire_bytes(message: &Value, vision: bool) -> usize {
    wire::chat_messages("", std::slice::from_ref(message), vision)
        .iter()
        .skip(1)
        .map(|m| m.to_string().len())
        .sum()
}

fn transcript_line(message: &Value) -> Result<String> {
    let role = message["role"].as_str().unwrap_or("");
    let blocks: Vec<_> = message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] != "image" && b["type"] != "thinking")
        .collect();
    let content = if role == "bashExecution" {
        wire::chat_messages("", std::slice::from_ref(message), false)
            .get(1)
            .map(wire::content)
            .unwrap_or_default()
    } else if blocks.is_empty() {
        wire::content(message)
    } else {
        serde_json::to_string(&blocks)?
    };
    Ok(format!("[{role}] {content}\n"))
}

fn summary_prompt(
    templates: &Value,
    transcript: &str,
    previous: &str,
    instructions: &str,
) -> String {
    let mut prompt = format!("<conversation>\n{transcript}</conversation>\n\n");
    if !previous.is_empty() {
        prompt.push_str(&format!(
            "<previous-summary>\n{previous}\n</previous-summary>\n\n"
        ));
    }
    prompt.push_str(
        templates[if previous.is_empty() {
            "initial"
        } else {
            "update"
        }]
        .as_str()
        .unwrap(),
    );
    if !instructions.is_empty() {
        prompt.push_str("\n\nAdditional focus: ");
        prompt.push_str(instructions);
    }
    prompt
}

// Prefer complete transcript lines. An individual tool result or message can itself
// exceed the server window, so a UTF-8 boundary is also a valid summary-pass boundary.
fn chunk_end(s: &str, bytes: usize) -> usize {
    let end = s.floor_char_boundary(bytes.min(s.len()));
    let end = if end == 0 {
        s.chars().next().map_or(0, char::len_utf8)
    } else {
        end
    };
    s[..end].rfind('\n').map_or(end, |i| i + 1)
}

fn combined_usage(completed: &Value, current: &Value) -> Value {
    let mut totals = current.clone();
    for key in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        let previous = completed[key].as_u64().unwrap_or(0);
        totals[key] = json!(previous.saturating_add(current[key].as_u64().unwrap_or(0)));
    }
    totals
}

fn summarize(
    model: &Model,
    thinking: &str,
    mut lines: impl Iterator<Item = Result<String>>,
    mut previous: String,
    instructions: &str,
    ctl: &Control,
    notify: &mut dyn FnMut(Value),
) -> Result<(String, Value)> {
    let templates: Value = serde_json::from_str(include_str!("../data/compaction.json"))?;
    let system = templates["system"].as_str().unwrap();
    // Small local profiles can request more output than the serving window.
    let mut model = model.clone();
    model.max_tokens = requested_output(&model).min((model.context / 2).max(1));
    if let Some(params) = model.config["samplingParams"].as_object_mut() {
        for key in if model.api == "openai-responses" {
            &["max_output_tokens"][..]
        } else {
            &["max_completion_tokens", "max_tokens"][..]
        } {
            if let Some(value) = params.get_mut(*key) {
                *value = json!(model.max_tokens);
            }
        }
    }
    let input_limit = model.context.saturating_sub(model.max_tokens);
    let mut buffer = String::new();
    let mut offset = 0;
    let mut retry_cap = usize::MAX;
    let mut completed_usage = Value::Null;
    let mut pass = 0u64;
    loop {
        if ctl.cancel.aborted() {
            return Err("aborted".into());
        }
        let fixed = summary_prompt(&templates, "", &previous, instructions);
        let overhead = estimate(system.len() + fixed.len());
        // Spend at most one new transcript byte per available input token. A server
        // rejection halves the remaining chunk even when its tokenizer differs.
        let available = if overhead < input_limit {
            input_limit - overhead
        } else {
            input_limit.max(1)
        };
        let cap = usize::try_from(available)
            .unwrap_or(usize::MAX)
            .min(retry_cap);
        if buffer.len() - offset < cap {
            buffer.drain(..offset);
            offset = 0;
            while buffer.len() < cap {
                let Some(line) = lines.next() else {
                    break;
                };
                buffer.push_str(&line?);
            }
        }
        let pending = &buffer[offset..];
        if pending.is_empty() {
            return Ok((previous, completed_usage));
        }
        pass += 1;
        notify(
            json!({"type":"compaction_progress","pass":pass,"usage":completed_usage,"requestUsage":null}),
        );
        let mut end = chunk_end(pending, cap);
        loop {
            let prompt = summary_prompt(&templates, &pending[..end], &previous, instructions);
            let mut current = Value::Null;
            let result = wire::infer(
                &model,
                system,
                &[json!({"role":"user","content":[text(prompt)]})],
                &[],
                thinking,
                &ctl.cancel,
                &mut |event| {
                    let delta = &event["assistantMessageEvent"];
                    if delta["type"] == "text_delta" {
                        notify(json!({"type":"summary_delta","delta":delta["delta"]}));
                    }
                    let usage = &event["usage"];
                    if usage.is_object() && *usage != current {
                        current = usage.clone();
                        notify(json!({"type":"compaction_progress","pass":pass,
                            "usage":combined_usage(&completed_usage,usage),"requestUsage":usage}));
                    }
                },
            );
            match result {
                Err(err)
                    if !ctl.cancel.aborted() && wire::is_context_overflow(&err.to_string()) =>
                {
                    let smaller = chunk_end(pending, end / 2);
                    if smaller >= end {
                        return Err(format!("compaction summary instructions, previous summary, and one character exceed the serving context: {err}").into());
                    }
                    retry_cap = retry_cap.min((end / 2).max(1));
                    end = smaller;
                }
                other => {
                    let message = other?;
                    let summary = wire::content(&message);
                    if message["stopReason"] != "stop" || summary.trim().is_empty() {
                        return Err("local model did not finish the summary".into());
                    }
                    if current.is_object() {
                        completed_usage = combined_usage(&completed_usage, &current);
                    }
                    previous = summary;
                    offset += end;
                    break;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Trigger {
    Manual,
    Threshold,
    Overflow,
}

impl Agent {
    fn retain_conversation(history: &mut Vec<ContextEntry<'_>>) {
        history.retain(|(_, m)| {
            matches!(
                m["role"].as_str(),
                Some("user" | "assistant" | "toolResult")
            ) || (m["role"] == "bashExecution" && m["excludeFromContext"] != true)
        });
    }

    /// Review earlier messages while preserving the latest exchange verbatim.
    pub fn carry_entries(
        &mut self,
        focus: &str,
        ctl: &Control,
        notify: &mut dyn FnMut(Value),
    ) -> Result<Vec<Value>> {
        let mut history = self.session.full_history();
        Self::retain_conversation(&mut history);
        let start = history
            .iter()
            .rposition(|(e, m)| e["type"] == "message" && m["role"] == "user")
            .unwrap_or(history.len());
        let turn = history.split_off(start);
        let mut entries = Vec::new();
        if !history.is_empty() {
            self.model.refresh_context_window(&ctl.cancel);
            let task = turn
                .first()
                .map(|(_, m)| wire::content(m))
                .unwrap_or_default();
            let focus = [task.as_str(), focus]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let lines = history.iter().map(|(_, message)| transcript_line(message));
            notify(
                json!({"type":"compaction_start","reason":"carry","contextWindow":self.model.context}),
            );
            let result = summarize(
                &self.model,
                &self.thinking,
                lines,
                String::new(),
                &focus,
                ctl,
                notify,
            );
            notify(json!({"type":"compaction_end","aborted":ctl.cancel.aborted()}));
            let (summary, _) = result?;
            if ctl.cancel.aborted() {
                return Err("aborted".into());
            }
            entries.push(json!({"type":"branch_summary","summary":summary}));
        }
        entries.extend(
            turn.into_iter()
                .map(|(_, message)| json!({"type":"message","carried":true,"message":message})),
        );
        Ok(entries)
    }

    pub fn compact(
        &mut self,
        manual: bool,
        instructions: &str,
        ctl: &Control,
        notify: &mut dyn FnMut(Value),
    ) -> Result<Option<Value>> {
        if manual {
            self.model.refresh_context_window(&ctl.cancel);
        }
        let tools = self.connected_tools();
        let system = self.context.render(&self.cwd, &tools);
        self.compact_history(
            if manual {
                Trigger::Manual
            } else {
                Trigger::Threshold
            },
            &system,
            &tools,
            instructions,
            ctl,
            notify,
        )
    }

    pub(crate) fn compact_if_needed(
        &mut self,
        system: &str,
        tools: &[Value],
        ctl: &Control,
        notify: &mut dyn FnMut(Value),
    ) -> Result<Option<Value>> {
        self.compact_history(Trigger::Threshold, system, tools, "", ctl, notify)
    }

    pub(crate) fn compact_after_overflow(
        &mut self,
        system: &str,
        tools: &[Value],
        ctl: &Control,
        notify: &mut dyn FnMut(Value),
    ) -> Result<Option<Value>> {
        self.compact_history(Trigger::Overflow, system, tools, "", ctl, notify)
    }

    fn measured_context(&self, history: &[ContextEntry<'_>]) -> Option<(usize, u64)> {
        for e in self.session.active().into_iter().rev() {
            let m = &e["message"];
            // The old measurement included the old instructions, tools and history.
            if matches!(
                e["type"].as_str(),
                Some("compaction" | "context_edit" | "branch_summary")
            ) || e["carried"] == true
                || m["role"] == "system"
            {
                break;
            }
            if m["role"] != "assistant"
                || m["model"] != self.model.id
                || m["provider"] != self.model.provider
                || !matches!(
                    m["stopReason"].as_str(),
                    Some("stop" | "toolUse" | "length")
                )
            {
                continue;
            }
            let usage = &m["usage"];
            let total = usage["totalTokens"]
                .as_u64()
                .filter(|n| *n > 0)
                .unwrap_or_else(|| {
                    ["input", "cacheRead", "cacheWrite", "output"]
                        .iter()
                        .filter_map(|k| usage[*k].as_u64())
                        .fold(0, u64::saturating_add)
                });
            if total > 0 {
                return history
                    .iter()
                    .rposition(|(source, _)| std::ptr::eq(*source, e))
                    .map(|i| (i + 1, total));
            }
        }
        None
    }

    fn compact_history(
        &mut self,
        trigger: Trigger,
        system: &str,
        tools: &[Value],
        instructions: &str,
        ctl: &Control,
        notify: &mut dyn FnMut(Value),
    ) -> Result<Option<Value>> {
        if trigger != Trigger::Manual && !self.compaction.enabled {
            return Ok(None);
        }
        let (checkpoint, mut history) = self.session.context_entries();
        let previous = checkpoint.and_then(|e| e["summary"].as_str()).unwrap_or("");
        Self::retain_conversation(&mut history);
        let static_size = estimate(
            json!({"messages":[{"role":"system","content":system}],"tools":tools})
                .to_string()
                .len(),
        );
        let reserve = self
            .compaction
            .reserve
            .min(self.model.context / 2)
            .max(requested_output(&self.model).min(self.model.context));
        let limit = self.model.context.saturating_sub(reserve);
        let (start, base) = self
            .measured_context(&history)
            .unwrap_or((0, static_size + estimate(previous.len())));
        let tokens = history[start..]
            .iter()
            .map(|(_, m)| estimate(wire_bytes(m, self.model.image)))
            .fold(base, u64::saturating_add);
        if trigger == Trigger::Threshold && tokens <= limit {
            return Ok(None);
        }

        let user = history
            .iter()
            .rposition(|(e, m)| e["type"] == "message" && m["role"] == "user");
        let sizes: Vec<_> = history
            .iter()
            .map(|(_, m)| estimate(wire_bytes(m, self.model.image)))
            .collect();
        let target = self.compaction.keep.min(limit / 2);
        // Always leave the current user request intact. When it precedes tool
        // traffic it can be pinned separately and the whole last tool group folded.
        let furthest_cut = user
            .filter(|&i| i + 1 == history.len())
            .unwrap_or(history.len());
        let folded = |cut: usize| cut > usize::from(user.is_some_and(|i| i < cut));
        let mut cut = furthest_cut;
        let mut have_suffix = false;
        let mut suffix: u64 = 0;
        for i in (1..history.len()).rev() {
            suffix = suffix.saturating_add(sizes[i]);
            if history[i].1["role"] == "toolResult" {
                continue;
            }
            let pinned = user.filter(|&u| u < i).map_or(0, |u| sizes[u]);
            if suffix.saturating_add(pinned).saturating_add(static_size) > limit {
                break;
            }
            if (suffix > target && have_suffix) || !folded(i) {
                break;
            }
            cut = i;
            have_suffix = true;
            if suffix >= target {
                break;
            }
        }
        if !folded(cut) {
            if trigger == Trigger::Manual {
                return Err("session has too few messages to compact".into());
            }
            return Ok(None);
        }
        let kept = history.get(cut).map(|(e, _)| e["id"].clone());
        let pinned = user
            .filter(|&i| i < cut)
            .map(|i| history[i].0["id"].clone());
        let reason = match trigger {
            Trigger::Manual => "manual",
            Trigger::Threshold => "threshold",
            Trigger::Overflow => "overflow",
        };
        notify(
            json!({"type":"compaction_start","reason":reason,"contextWindow":self.model.context}),
        );
        let result = (|| -> Result<Value> {
            let lines = history[..cut]
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != user)
                .map(|(_, (_, m))| transcript_line(m));
            let (summary, usage) = summarize(
                &self.model,
                &self.thinking,
                lines,
                previous.to_owned(),
                instructions,
                ctl,
                &mut |event| {
                    if event["type"] != "summary_delta" {
                        notify(event);
                    }
                },
            )?;
            if ctl.cancel.aborted() {
                return Err("aborted".into());
            }
            let mut record = json!({"type":"compaction","summary":summary,"firstKeptEntryId":kept,"tokensBefore":tokens});
            if usage.is_object() {
                record["usage"] = usage;
            }
            if let Some(id) = pinned {
                record["preservedUserEntryId"] = id;
            }
            Ok(record)
        })();
        let result = result.and_then(|record| {
            self.session.record(record.clone())?;
            Ok(record)
        });
        notify(
            json!({"type":"compaction_end","result":result.as_ref().ok(),"aborted":ctl.cancel.aborted()}),
        );
        result.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::chunk_end;

    #[test]
    fn chunks_always_advance_on_unicode_boundaries() {
        let transcript = "a\n🌒𐐷é\nz";
        assert_eq!(chunk_end(transcript, 6), 2);
        let mut rest = transcript;
        let mut chunks = Vec::new();
        while !rest.is_empty() {
            let (chunk, tail) = rest.split_at(chunk_end(rest, 1));
            assert!(!chunk.is_empty());
            chunks.push(chunk);
            rest = tail;
        }
        assert_eq!(chunks.concat(), transcript);
    }
}
