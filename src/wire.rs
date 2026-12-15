//! OpenAI-compatible model messages and streamed tool calls, without a provider SDK.
use crate::{catalog::Model, http::Cancel, now_ms, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, Write},
};

pub fn content(m: &Value) -> String {
    if let Some(s) = m["content"].as_str() {
        return s.into();
    }
    m["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
pub fn chat_messages(system: &str, history: &[Value], vision: bool) -> Vec<Value> {
    let mut out = vec![json!({"role":"system","content":system})];
    for m in history {
        let blocks = m["content"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let images = || {
            blocks.iter().filter(|b|b["type"]=="image" && vision).map(|b|json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}",b["mimeType"].as_str().unwrap_or("image/png"),b["data"].as_str().unwrap_or(""))}})).collect::<Vec<_>>()
        };
        match m["role"].as_str() {
            Some("bashExecution") if m["excludeFromContext"] != true => {
                let command = m["command"].as_str().unwrap_or("");
                let output = m["output"].as_str().unwrap_or("");
                let mut s = format!("Ran `{command}`\n");
                if output.is_empty() {
                    s.push_str("(no output)")
                } else {
                    s.push_str(&format!("```\n{output}\n```"))
                }
                if m["cancelled"] == true {
                    s.push_str("\n\n(command cancelled)")
                } else if let Some(code) = m["exitCode"].as_i64().filter(|n| *n != 0) {
                    s.push_str(&format!("\n\nCommand exited with code {code}"))
                }
                if let Some(path) = m["fullOutputPath"].as_str() {
                    s.push_str(&format!("\n\n[Output truncated. Full output: {path}]"))
                }
                out.push(json!({"role":"user","content":[{"type":"text","text":s}]}));
            }
            Some("user") => {
                let mut c = vec![];
                if !content(m).is_empty() {
                    c.push(json!({"type":"text","text":content(m)}));
                }
                c.extend(images());
                out.push(json!({"role":"user","content":c}));
            }
            Some("assistant") => {
                let s = content(m);
                let mut msg = json!({"role":"assistant","content":if s.is_empty(){Value::Null}else{json!(s)}});
                let calls:Vec<_>=blocks.iter().filter(|b|b["type"]=="toolCall").map(|b|json!({"id":b["id"],"type":"function","function":{"name":b["name"],"arguments":b["arguments"].to_string()}})).collect();
                if !calls.is_empty() {
                    msg["tool_calls"] = calls.into();
                }
                out.push(msg);
            }
            Some("toolResult") => {
                out.push(
                    json!({"role":"tool","tool_call_id":m["toolCallId"],"content":content(m)}),
                );
                let img = images();
                if !img.is_empty() {
                    out.push(json!({"role":"user","content":img}));
                }
            }
            _ => {}
        }
    }
    out
}
fn responses_input(chat: &[Value]) -> Vec<Value> {
    let mut input = vec![];
    for m in &chat[1..] {
        match m["role"].as_str(){
        Some("tool")=>input.push(json!({"type":"function_call_output","call_id":m["tool_call_id"],"output":m["content"]})),
        Some("assistant")=>{if let Some(text)=m["content"].as_str(){input.push(json!({"role":"assistant","content":text}));}for t in m["tool_calls"].as_array().into_iter().flatten(){input.push(json!({"type":"function_call","call_id":t["id"],"name":t["function"]["name"],"arguments":t["function"]["arguments"]}));}},
        Some("user")=>{let parts=m["content"].as_array().into_iter().flatten().map(|b| if b["type"]=="image_url"{json!({"type":"input_image","image_url":b["image_url"]["url"]})}else{json!({"type":"input_text","text":b["text"]})}).collect::<Vec<_>>();input.push(json!({"role":"user","content":parts}));},_=>{}
    }
    }
    input
}
#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
    slot: Option<usize>,
}
struct Stream<'a> {
    msg: Value,
    calls: BTreeMap<u64, Call>,
    text_slot: Option<usize>,
    think_slot: Option<usize>,
    finish: Option<String>,
    buf: Vec<u8>,
    data: Vec<String>,
    plain: Option<Vec<u8>>,
    started: bool,
    has_usage: bool,
    usage_pending: bool,
    notify: &'a mut dyn FnMut(Value),
    cancel: &'a Cancel,
}
impl Stream<'_> {
    fn emit(&mut self, e: Value) {
        self.usage_pending = false;
        (self.notify)(
            json!({"type":"message_update","usage":self.has_usage.then_some(&self.msg["usage"]),"assistantMessageEvent":e}),
        );
    }
    fn slot(&mut self, b: Value) -> usize {
        let blocks = self.msg["content"].as_array_mut().unwrap();
        blocks.push(b);
        blocks.len() - 1
    }
    fn add_text(&mut self, t: &str, think: bool) {
        if t.is_empty() {
            return;
        }
        let (kind, key) = if think {
            ("thinking", "thinking")
        } else {
            ("text", "text")
        };
        let index = if let Some(i) = if think {
            self.think_slot
        } else {
            self.text_slot
        } {
            i
        } else {
            let i = self.slot(json!({"type":kind,key:""}));
            if think {
                self.think_slot = Some(i)
            } else {
                self.text_slot = Some(i)
            };
            self.emit(json!({"type":format!("{kind}_start"),"contentIndex":i}));
            i
        };
        if let Value::String(ref mut s) = self.msg["content"][index][key] {
            s.push_str(t);
        }
        self.emit(json!({"type":format!("{kind}_delta"),"contentIndex":index,"delta":t}));
    }
    fn add_call(&mut self, idx: u64, id: &str, name: &str, args: &str) {
        let call = self.calls.entry(idx).or_default();
        call.id.push_str(id);
        call.name.push_str(name);
        call.args.push_str(args);
        let (id, name, old) = (call.id.clone(), call.name.clone(), call.slot);
        let slot = old.unwrap_or_else(|| {
            let i = self.slot(json!({"type":"toolCall","id":id,"name":name,"arguments":{}}));
            self.calls.get_mut(&idx).unwrap().slot = Some(i);
            self.emit(json!({"type":"toolcall_start","contentIndex":i,"id":id,"toolName":name}));
            i
        });
        if !args.is_empty() {
            self.emit(json!({"type":"toolcall_delta","contentIndex":slot,"delta":args}));
        }
    }
    fn usage(&mut self, u: &Value) {
        let prompt = u["prompt_tokens"].as_u64().or(u["input_tokens"].as_u64());
        let completion = u["completion_tokens"]
            .as_u64()
            .or(u["output_tokens"].as_u64());
        let total = u["total_tokens"].as_u64();
        if prompt.is_none() && completion.is_none() && total.is_none() {
            return;
        }
        let usage = &mut self.msg["usage"];
        let previous_cache = usage["cacheRead"].as_u64().unwrap_or(0);
        let prompt = prompt.unwrap_or_else(|| {
            usage["input"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(previous_cache)
        });
        // vLLM sends cache details in the first and last snapshots only.
        let cache = u["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or(u["input_tokens_details"]["cached_tokens"].as_u64())
            .unwrap_or(previous_cache);
        let input = prompt.saturating_sub(cache);
        let output = completion.or(usage["output"].as_u64()).unwrap_or(0);
        let total = total.unwrap_or_else(|| prompt.saturating_add(output));
        self.usage_pending |= !self.has_usage
            || usage["input"] != input
            || usage["output"] != output
            || usage["cacheRead"] != cache
            || usage["totalTokens"] != total;
        self.has_usage = true;
        usage["input"] = json!(input);
        usage["output"] = json!(output);
        usage["cacheRead"] = json!(cache);
        usage["totalTokens"] = json!(total);
    }
    fn item(&mut self, v: &Value) -> Result<()> {
        if !v["error"].is_null() {
            return Err(format!("local model error: {}", v["error"]).into());
        }
        if !v["usage"].is_null() {
            self.usage(&v["usage"]);
        }
        if let Some(c) = v["choices"].as_array().and_then(|x| x.first()) {
            let d = if c["delta"].is_object() {
                &c["delta"]
            } else {
                &c["message"]
            };
            if let Some(t) = d["reasoning_content"].as_str().or(d["reasoning"].as_str()) {
                self.add_text(t, true);
            }
            if let Some(t) = d["content"].as_str() {
                self.add_text(t, false);
            }
            for (i, b) in d["tool_calls"].as_array().into_iter().flatten().enumerate() {
                self.add_call(
                    b["index"].as_u64().unwrap_or(i as u64),
                    b["id"].as_str().unwrap_or(""),
                    b["function"]["name"].as_str().unwrap_or(""),
                    b["function"]["arguments"].as_str().unwrap_or(""),
                );
            }
            if let Some(f) = c["finish_reason"].as_str() {
                self.finish = Some(f.into());
            }
        } else {
            let idx = v["output_index"].as_u64().unwrap_or(0);
            match v["type"].as_str().unwrap_or("") {
                "response.output_text.delta" => {
                    self.add_text(v["delta"].as_str().unwrap_or(""), false)
                }
                "response.reasoning_summary_text.delta" => {
                    self.add_text(v["delta"].as_str().unwrap_or(""), true)
                }
                "response.output_item.added" if v["item"]["type"] == "function_call" => {
                    let i = &v["item"];
                    self.add_call(
                        idx,
                        i["call_id"].as_str().unwrap_or(""),
                        i["name"].as_str().unwrap_or(""),
                        i["arguments"].as_str().unwrap_or(""),
                    );
                }
                "response.function_call_arguments.delta" => {
                    self.add_call(idx, "", "", v["delta"].as_str().unwrap_or(""))
                }
                "response.completed" | "response.incomplete" => self.response(&v["response"])?,
                "response.failed" | "error" => {
                    return Err(format!("local inference failed: {}", v).into())
                }
                _ if v["object"] == "response" => self.response(v)?,
                _ => {}
            }
        }
        if self.usage_pending {
            self.emit(json!({"type":"usage"}));
        }
        Ok(())
    }
    fn response(&mut self, r: &Value) -> Result<()> {
        if !r["usage"].is_null() {
            self.usage(&r["usage"]);
        }
        let had_text = self.text_slot.is_some();
        for (i, b) in r["output"].as_array().into_iter().flatten().enumerate() {
            if b["type"] == "function_call" {
                let idx = i as u64;
                if let Some(c) = self.calls.get_mut(&idx) {
                    if let Some(a) = b["arguments"].as_str() {
                        c.args = a.into();
                    }
                } else {
                    self.add_call(
                        idx,
                        b["call_id"].as_str().unwrap_or(""),
                        b["name"].as_str().unwrap_or(""),
                        b["arguments"].as_str().unwrap_or(""),
                    );
                }
            } else if !had_text {
                for part in b["content"].as_array().into_iter().flatten() {
                    if let Some(t) = part["text"].as_str() {
                        self.add_text(t, false);
                    }
                }
            }
        }
        self.finish = Some(
            if r["status"] == "incomplete" {
                "length"
            } else {
                "stop"
            }
            .into(),
        );
        Ok(())
    }
    fn event(&mut self) -> Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.data).join("\n");
        if data.trim() == "[DONE]" {
            return Ok(());
        }
        self.item(&serde_json::from_str(&data)?)
    }
    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        if self.cancel.aborted() {
            return Err("aborted".into());
        }
        if !self.started {
            if let Some(&first) = bytes.iter().find(|b| !b.is_ascii_whitespace()) {
                self.started = true;
                if first == b'{' {
                    self.plain = Some(vec![]);
                }
            }
        }
        if let Some(b) = &mut self.plain {
            b.extend_from_slice(bytes);
            return Ok(());
        }
        self.buf.extend_from_slice(bytes);
        let mut pos = 0;
        while let Some(n) = self.buf[pos..].iter().position(|b| *b == b'\n') {
            let end = pos + n;
            let line = std::str::from_utf8(&self.buf[pos..end])?.trim_end_matches('\r');
            if line.is_empty() {
                self.event()?
            } else if let Some(val) = line.strip_prefix("data:") {
                self.data.push(val.trim_start().into());
            }
            pos = end + 1;
        }
        self.buf.drain(..pos);
        Ok(())
    }
    fn finish(mut self) -> Result<Value> {
        if let Some(b) = self.plain.take() {
            self.item(&serde_json::from_slice(&b)?)?;
        } else {
            self.feed(b"\n\n")?;
        }
        let raw = self
            .finish
            .take()
            .ok_or("local model stream ended before a completion status")?;
        let reason = match raw.as_str() {
            "length" => "length",
            "stop" | "tool_calls" | "function_call" if !self.calls.is_empty() => "toolUse",
            "stop" => "stop",
            _ => return Err(format!("model completion stopped: {raw}").into()),
        };
        for (_, call) in std::mem::take(&mut self.calls) {
            let args = if reason == "length" {
                Value::Null
            } else {
                let a: Value = serde_json::from_str(&call.args)?;
                if !a.is_object() || call.name.is_empty() || call.id.is_empty() {
                    return Err("invalid tool call in model response".into());
                }
                a
            };
            let slot = call.slot.unwrap();
            let block = json!({"type":"toolCall","id":call.id,"name":call.name,"arguments":args});
            self.msg["content"][slot] = block.clone();
            self.emit(json!({"type":"toolcall_end","contentIndex":slot,"toolCall":block}));
        }
        for (slot, kind) in [(self.think_slot, "thinking"), (self.text_slot, "text")] {
            if let Some(i) = slot {
                self.emit(json!({"type":format!("{kind}_end"),"contentIndex":i,"content":self.msg["content"][i][kind]}));
            }
        }
        self.msg["stopReason"] = json!(reason);
        self.msg["rawStopReason"] = json!(raw);
        Ok(self.msg)
    }
}
impl Write for Stream<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.feed(b).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub fn infer(
    model: &Model,
    system: &str,
    history: &[Value],
    tools: &[Value],
    thinking: &str,
    cancel: &Cancel,
    notify: &mut dyn FnMut(Value),
) -> Result<Value> {
    let chat = chat_messages(system, history, model.image);
    let (route, mut req) = if model.api == "openai-responses" {
        (
            "responses",
            json!({"model":model.id,"instructions":system,"input":responses_input(&chat),"stream":true,"store":false,"max_output_tokens":model.max_tokens}),
        )
    } else {
        (
            "chat/completions",
            json!({"model":model.id,"messages":chat,"stream":true,"stream_options":{"include_usage":true},"store":false,"max_completion_tokens":model.max_tokens}),
        )
    };
    if !tools.is_empty() {
        req["tools"] = if route == "responses" {
            json!(tools
                .iter()
                .map(|t| {
                    let mut f = t["function"].clone();
                    f["type"] = json!("function");
                    f
                })
                .collect::<Vec<_>>())
        } else {
            json!(tools)
        };
    }
    if model.reasoning && thinking != "off" {
        if route == "responses" {
            req["reasoning"] = json!({"effort":thinking});
        } else {
            req["reasoning_effort"] = json!(thinking);
        }
    }
    if let Some(params) = model.config["samplingParams"].as_object() {
        for (k, v) in params {
            if !matches!(
                k.as_str(),
                "messages" | "input" | "tools" | "model" | "stream"
            ) {
                req[k] = v.clone();
            }
        }
    }
    if route == "chat/completions" && req["stream_options"]["include_usage"] == true {
        req["stream_options"]
            .as_object_mut()
            .unwrap()
            .entry("continuous_usage_stats")
            .or_insert(json!(true));
    }
    let msg = json!({"role":"assistant","api":model.api,"provider":model.provider,"model":model.id,"content":[],"timestamp":now_ms(),"stopReason":"stop","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}});
    notify(json!({"type":"message_start","message":msg}));
    let mut stream = Stream {
        msg,
        calls: BTreeMap::new(),
        text_slot: None,
        think_slot: None,
        finish: None,
        buf: vec![],
        data: vec![],
        plain: None,
        started: false,
        has_usage: false,
        usage_pending: false,
        notify,
        cancel,
    };
    let send = |request: &Value, stream: &mut Stream<'_>| -> Result<()> {
        Ok(model.endpoint.exchange(
            route,
            "POST",
            Some(&serde_json::to_vec(request)?),
            &model.headers,
            cancel,
            stream,
        )?)
    };
    if let Err(err) = send(&req, &mut stream) {
        if stream.started
            || cancel.aborted()
            || req["stream_options"]["continuous_usage_stats"] != true
            || !rejects_continuous_usage(&err.to_string())
        {
            return Err(err);
        }
        req["stream_options"]
            .as_object_mut()
            .unwrap()
            .remove("continuous_usage_stats");
        send(&req, &mut stream)?;
    }
    stream.finish()
}

/// Only recover from a provider rejection of the input context. An output
/// limit, a truncated answer or a malformed tool call needs a different action.
pub(crate) fn is_context_overflow(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    let Some(status) = text.strip_prefix("local model server returned http ") else {
        return false;
    };
    let Some(detail) = ["400:", "413:", "422:"]
        .into_iter()
        .find_map(|code| status.strip_prefix(code))
    else {
        return false;
    };
    if detail.contains("cannot be greater than max_model_len") {
        return false;
    }
    detail.contains("context_length_exceeded")
        || detail.contains("context_window_exceeded")
        || (detail.contains("maximum context length")
            && (detail.contains("input token")
                || detail.contains("prompt")
                || detail.contains("messages resulted")))
        || detail.contains("prompt is too long")
        || detail.contains("input exceeds the available context")
}

fn rejects_continuous_usage(message: &str) -> bool {
    (message.starts_with("local model server returned HTTP 400:")
        || message.starts_with("local model server returned HTTP 422:"))
        && message.contains("continuous_usage_stats")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse_events(items: &[Value]) -> Result<Value> {
        parse_with(items, &mut |_| {})
    }
    fn parse_with(items: &[Value], notify: &mut dyn FnMut(Value)) -> Result<Value> {
        let cancel = Cancel::default();
        let mut stream = Stream {
            msg: json!({"content":[]}),
            calls: BTreeMap::new(),
            text_slot: None,
            think_slot: None,
            finish: None,
            buf: vec![],
            data: vec![],
            plain: None,
            started: false,
            has_usage: false,
            usage_pending: false,
            notify,
            cancel: &cancel,
        };
        for item in items {
            let event = format!("data: {item}\n\n");
            for part in event.as_bytes().chunks(3) {
                stream.feed(part)?;
            }
        }
        stream.finish()
    }
    #[test]
    fn only_input_context_rejections_trigger_compaction() {
        assert!(is_context_overflow("local model server returned HTTP 400: This model's maximum context length is 262144 tokens. However, your prompt contains at least 262145 input tokens"));
        assert!(is_context_overflow(
            "local model server returned HTTP 422: context_length_exceeded"
        ));
        for error in [
            "local model server returned HTTP 400: max_completion_tokens=320001 cannot be greater than max_model_len=262144",
            "local model server returned HTTP 400: invalid tool schema",
            "local model server returned HTTP 500: prompt is too long",
            "model completion stopped: length",
        ] {
            assert!(!is_context_overflow(error));
        }
    }

    #[test]
    fn streaming_usage_preserves_cache_and_emits_usage_only_frames() {
        let mut events = Vec::new();
        let message = parse_with(&[
            json!({"choices":[{"delta":{"role":"assistant"}}],"usage":{"prompt_tokens":100,"completion_tokens":0,"prompt_tokens_details":{"cached_tokens":80}}}),
            json!({"choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":100,"completion_tokens":3}}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":null}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":4,"total_tokens":104,"prompt_tokens_details":{"cached_tokens":80}}}),
        ], &mut |e| events.push(e)).unwrap();
        assert_eq!(
            events.first().unwrap()["assistantMessageEvent"]["type"],
            "usage"
        );
        assert_eq!(events.first().unwrap()["usage"]["totalTokens"], 100);
        let text_event = events
            .iter()
            .find(|event| event["assistantMessageEvent"]["type"] == "text_delta")
            .unwrap();
        assert_eq!(text_event["usage"]["input"], 20);
        assert_eq!(text_event["usage"]["cacheRead"], 80);
        assert_eq!(text_event["usage"]["totalTokens"], 103);
        let usage: Vec<_> = events
            .iter()
            .filter(|event| event["assistantMessageEvent"]["type"] == "usage")
            .collect();
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[1]["usage"], message["usage"]);
        assert_eq!(message["usage"]["output"], 4);
    }
    #[test]
    fn providers_with_only_final_usage_do_not_report_early_estimates() {
        let mut events = Vec::new();
        parse_with(&[
            json!({"choices":[{"delta":{"content":"abc"},"finish_reason":"stop"}],"usage":null}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1}}),
        ], &mut |e| events.push(e)).unwrap();
        let text = events
            .iter()
            .find(|event| event["assistantMessageEvent"]["type"] == "text_delta")
            .unwrap();
        assert!(text["usage"].is_null());
        let usage = events
            .iter()
            .find(|event| event["assistantMessageEvent"]["type"] == "usage")
            .unwrap();
        assert_eq!(usage["usage"]["totalTokens"], 11);
    }
    #[test]
    fn incomplete_and_invalid_tool_calls_never_dispatch() {
        let tool = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"write","arguments":"{"}}]}}]});
        assert!(parse_events(std::slice::from_ref(&tool)).is_err());
        let invalid = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        assert!(parse_events(&[tool.clone(), invalid]).is_err());
        let truncated = json!({"choices":[{"delta":{},"finish_reason":"length"}]});
        let msg = parse_events(&[tool, truncated]).unwrap();
        assert_eq!(msg["stopReason"], "length");
        assert!(msg["content"][0]["arguments"].is_null());
    }
    #[test]
    fn responses_tool_arguments_are_assembled_across_frames() {
        let msg=parse_events(&[
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","name":"read","call_id":"c"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"résumé\"}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}})
        ]).unwrap();
        assert_eq!(msg["stopReason"], "toolUse");
        assert_eq!(msg["content"][0]["arguments"]["path"], "résumé");
    }
}
