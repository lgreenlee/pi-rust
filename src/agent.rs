//! Native Pi agent loop and embedding API.
pub use crate::http::Cancel;
use crate::{
    catalog::Model,
    context::{self, Context},
    now_ms,
    session::Session,
    tool, wire, Result,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};

type MessageQueue = VecDeque<Vec<Value>>;

#[derive(Clone, Default)]
pub struct Control {
    pub cancel: Cancel,
    queues: Arc<Mutex<(MessageQueue, MessageQueue)>>,
    pub retry_abort: Arc<std::sync::atomic::AtomicBool>,
}
impl Control {
    pub fn next_turn(&self) -> Self {
        Self {
            queues: self.queues.clone(),
            ..Default::default()
        }
    }
    pub fn queue(&self, text: String, follow: bool) {
        self.queue_blocks(vec![context::text(text)], follow);
    }
    pub fn queue_blocks(&self, blocks: Vec<Value>, follow: bool) {
        let mut q = self.queues.lock().unwrap();
        if follow {
            q.1.push_back(blocks)
        } else {
            q.0.push_back(blocks)
        }
    }
    pub fn clear(&self) -> Value {
        let mut q = self.queues.lock().unwrap();
        fn drain(q: &mut VecDeque<Vec<Value>>) -> Vec<String> {
            q.drain(..)
                .map(|b| {
                    b.iter()
                        .filter_map(|v| v["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect()
        }
        json!({"steering":drain(&mut q.0),"followUp":drain(&mut q.1)})
    }
    pub fn pending(&self) -> usize {
        let q = self.queues.lock().unwrap();
        q.0.len() + q.1.len()
    }
    fn take(&self, follow: bool, all: bool) -> Vec<Vec<Value>> {
        let mut q = self.queues.lock().unwrap();
        let list = if follow { &mut q.1 } else { &mut q.0 };
        let count = if all { list.len() } else { list.len().min(1) };
        list.drain(..count).collect()
    }
}
pub struct Agent {
    pub model: Model,
    pub steer_all: bool,
    pub follow_all: bool,
    pub retry: bool,
    pub retries: usize,
    pub retry_delay_ms: u64,
    pub scope: Vec<String>,
    pub compaction: crate::compaction::Settings,
    pub session: Session,
    pub context: Context,
    pub cwd: PathBuf,
    pub tools: Vec<Value>,
    pub thinking: String,
    pub mcp: crate::mcp::Servers,
    pub extensions: crate::extensions::Extensions,
}
impl Agent {
    pub fn new(
        mut model: Model,
        session: Session,
        cwd: PathBuf,
        context: Context,
        names: &[String],
    ) -> Result<Self> {
        if let Some(window) = session
            .last_context_assistant()
            .filter(|m| m["model"] == model.id && m["provider"] == model.provider)
            .and_then(|m| m["contextWindow"].as_u64())
            .filter(|n| *n > 0)
        {
            model.context = model.context.min(window);
        }
        model.refresh_context_window(&Cancel::default());
        let thinking = model.effective_level("medium")?.to_owned();
        Ok(Self {
            model,
            steer_all: false,
            follow_all: false,
            retry: true,
            retries: 3,
            retry_delay_ms: 2000,
            scope: vec![],
            compaction: Default::default(),
            session,
            cwd,
            context,
            tools: tool::definitions(names)?,
            thinking,
            mcp: Default::default(),
            extensions: Default::default(),
        })
    }
    pub fn connected_tools(&self) -> Vec<Value> {
        let mut tools = self.tools.clone();
        tools.extend(self.mcp.definitions());
        self.extensions.merged(tools)
    }
    pub fn extension_context(&self, streaming: bool) -> Value {
        let tools = self.connected_tools();
        json!({"cwd":self.cwd,"model":self.model.public(),"sessionId":self.session.header["id"],"sessionFile":self.session.path,
            "leafId":self.session.leaf,"entries":self.session.entries,"branch":self.session.active(),"thinkingLevel":self.thinking,
            "isStreaming":streaming,"tools":tools.iter().map(|t|&t["function"]["name"]).collect::<Vec<_>>(),"systemPrompt":self.context.render(&self.cwd,&tools)})
    }
    pub fn hook(&mut self, name: &str, event: Value, streaming: bool) -> Result<Value> {
        if !self.extensions.interested(name) {
            return Ok(Value::Null);
        }
        self.extensions
            .event(name, event, &self.extension_context(streaming))
    }
    pub fn user_shell(
        &mut self,
        command: &str,
        exclude: bool,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&str),
    ) -> Result<Value> {
        let r = tool::execute_shell(
            &self.cwd,
            &json!({"command":command}),
            cancel,
            &[],
            &mut |_, delta| {
                if !delta.is_empty() {
                    progress(delta)
                }
            },
        )?;
        let mut m = r.clone();
        m["role"] = json!("bashExecution");
        m["command"] = json!(command);
        m["excludeFromContext"] = json!(exclude);
        m["timestamp"] = json!(now_ms());
        self.session.message(&m)?;
        Ok(r)
    }
    pub fn extension_command(&mut self, input: &str) -> Result<bool> {
        let Some(input) = input.strip_prefix('/') else {
            return Ok(false);
        };
        let (name, args) = input.split_once(' ').unwrap_or((input, ""));
        if !self.extensions.commands.iter().any(|c| c["name"] == name) {
            return Ok(false);
        }
        self.extensions
            .command(name, args, &self.extension_context(false))?;
        Ok(true)
    }
    fn transcript(
        &mut self,
        msg: Value,
        new: &mut Vec<Value>,
        notify: &mut dyn FnMut(Value),
        started: bool,
    ) -> Result<()> {
        if !started {
            notify(json!({"type":"message_start","message":msg}));
        }
        self.session.message(&msg)?;
        notify(json!({"type":"message_end","message":msg}));
        new.push(msg);
        Ok(())
    }
    pub fn prompt(
        &mut self,
        content: Vec<Value>,
        ctl: &Control,
        notify: &mut dyn FnMut(Value),
    ) -> Result<String> {
        notify(json!({"type":"agent_start"}));
        self.model.refresh_context_window(&ctl.cancel);
        let mut new = vec![];
        let last = self
            .session
            .active()
            .into_iter()
            .rev()
            .find(|e| e["message"]["role"] == "system");
        self.mcp.restore(
            last.map(|e| &e["message"]["toolsAdded"])
                .unwrap_or(&Value::Null),
        );
        let tools = self.connected_tools();
        let mut system = self.context.render(&self.cwd, &tools);
        let prompt = content
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut turn_index = 0;
        let result = (|| -> Result<String> {
            let before = self.hook("before_agent_start", json!({"messageType":"user","prompt":prompt,"systemPrompt":system,"images":content.iter().filter(|b|b["type"]=="image").collect::<Vec<_>>()}),true)?;
            if let Some(replacement) = before["systemPrompt"].as_str() {
                system = replacement.into();
            }
            self.hook("agent_start", json!({}), true)?;
            let mut pending = vec![content];
            loop {
                if ctl.cancel.aborted() {
                    return Err("aborted".into());
                }
                self.hook(
                    "turn_start",
                    json!({"turnIndex":turn_index,"timestamp":now_ms()}),
                    true,
                )?;
                turn_index += 1;
                notify(json!({"type":"turn_start","contextWindow":self.model.context}));
                let tools = self.connected_tools();
                if before["systemPrompt"].as_str().is_none() {
                    system = self.context.render(&self.cwd, &tools);
                }
                let prior = self.session.messages();
                let previous = prior.iter().rev().find(|m| m["role"] == "system");
                let declarations = tools
                    .iter()
                    .map(|t| t["function"].clone())
                    .collect::<Vec<_>>();
                if previous.is_none_or(|m| {
                    m["content"] != system || m["toolsAdded"] != json!(declarations)
                }) {
                    if self.session.entries.is_empty() {
                        self.session.record(json!({"type":"model_change","provider":self.model.provider,"modelId":self.model.id}))?;
                        self.session.record(
                            json!({"type":"thinking_level_change","thinkingLevel":self.thinking}),
                        )?;
                    }
                    self.transcript(json!({"role":"system","content":system,"toolsAdded":declarations,"timestamp":now_ms()}),&mut new,notify,false)?;
                }
                for c in std::mem::take(&mut pending) {
                    self.transcript(
                        json!({"role":"user","content":c,"timestamp":now_ms()}),
                        &mut new,
                        notify,
                        false,
                    )?;
                }
                self.compact_if_needed(&system, &tools, ctl, notify)?;
                let start = now_ms();
                let mut attempt = 0;
                let mut msg = loop {
                    let response = wire::infer(
                        &self.model,
                        &system,
                        &self.session.messages(),
                        &tools,
                        &self.thinking,
                        &ctl.cancel,
                        notify,
                    );
                    if let Err(error) = &response {
                        if self.compaction.enabled
                            && !ctl.cancel.aborted()
                            && wire::is_context_overflow(&error.to_string())
                            && self
                                .compact_after_overflow(&system, &tools, ctl, notify)?
                                .is_some()
                        {
                            continue;
                        }
                    }
                    match response {
                        Ok(m) => {
                            if attempt > 0 {
                                notify(
                                    json!({"type":"auto_retry_end","success":true,"attempt":attempt}),
                                );
                            }
                            break m;
                        }
                        Err(e)
                            if self.retry
                                && attempt < self.retries
                                && !ctl.cancel.aborted()
                                && transient(e.as_ref()) =>
                        {
                            use std::sync::atomic::Ordering;
                            attempt += 1;
                            let delay = self
                                .retry_delay_ms
                                .saturating_mul(1u64 << attempt.saturating_sub(1).min(20))
                                .min(60000);
                            ctl.retry_abort.store(false, Ordering::Release);
                            notify(
                                json!({"type":"auto_retry_start","attempt":attempt,"maxAttempts":self.retries,"delayMs":delay,"errorMessage":e.to_string()}),
                            );
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_millis(delay);
                            loop {
                                if ctl.cancel.aborted() || ctl.retry_abort.load(Ordering::Acquire) {
                                    notify(
                                        json!({"type":"auto_retry_end","success":false,"attempt":attempt,"finalError":"aborted"}),
                                    );
                                    return Err("aborted".into());
                                }
                                let wait =
                                    deadline.saturating_duration_since(std::time::Instant::now());
                                if wait.is_zero() {
                                    break;
                                }
                                std::thread::sleep(wait.min(std::time::Duration::from_millis(25)));
                            }
                        }
                        Err(e) => {
                            if attempt > 0 {
                                notify(
                                    json!({"type":"auto_retry_end","success":false,"attempt":attempt,"finalError":e.to_string()}),
                                );
                            }
                            let msg = json!({"role":"assistant","provider":self.model.provider,"model":self.model.id,"api":self.model.api,"content":[],"stopReason":if ctl.cancel.aborted(){"aborted"}else{"error"},"errorMessage":e.to_string(),"timestamp":start});
                            self.transcript(msg.clone(), &mut new, notify, true)?;
                            notify(json!({"type":"turn_end","message":msg,"toolResults":[]}));
                            return Err(e);
                        }
                    }
                };
                msg["durationMs"] = json!(now_ms().saturating_sub(start));
                msg["thinkingLevel"] = json!(self.thinking);
                msg["contextWindow"] = json!(self.model.context);
                self.transcript(msg.clone(), &mut new, notify, true)?;
                let calls: Vec<_> = msg["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| c["type"] == "toolCall")
                    .collect();
                let mut results = vec![];
                for call in &calls {
                    let id = &call["id"];
                    let name = call["name"].as_str().unwrap_or("");
                    let args = &call["arguments"];
                    let t = now_ms();
                    notify(
                        json!({"type":"tool_execution_start","toolCallId":id,"toolName":name,"args":args}),
                    );
                    let allowed = tools.iter().any(|t| t["function"]["name"] == name);
                    let decision = if allowed {
                        self.hook(
                            "tool_call",
                            json!({"toolCallId":id,"toolName":name,"input":args}),
                            true,
                        )?
                    } else {
                        Value::Null
                    };
                    let args = decision.get("input").unwrap_or(args);
                    self.hook(
                        "tool_execution_start",
                        json!({"toolCallId":id,"toolName":name,"args":args}),
                        true,
                    )?;
                    let mut details = Value::Null;
                    let mut r = if decision["block"] == true {
                        tool::ToolResult {
                            error: true,
                            blocks: vec![context::text(
                                decision["reason"]
                                    .as_str()
                                    .unwrap_or("Tool call blocked by extension"),
                            )],
                        }
                    } else if msg["stopReason"] == "length" || ctl.cancel.aborted() {
                        tool::ToolResult {
                            error: true,
                            blocks: vec![context::text("Tool call did not complete.")],
                        }
                    } else if !allowed {
                        tool::ToolResult {
                            error: true,
                            blocks: vec![context::text(format!("Unknown tool: {name}"))],
                        }
                    } else if self
                        .extensions
                        .definitions
                        .iter()
                        .any(|t| t["function"]["name"] == name)
                    {
                        let ctx = self.extension_context(true);
                        match self.extensions.tool(name, id, args, &ctx) {
                            Ok(v) => {
                                details = v["details"].clone();
                                tool::ToolResult {
                                    error: v["isError"] == true,
                                    blocks: v["content"]
                                        .as_array()
                                        .cloned()
                                        .ok_or("extension tool returned invalid content")?,
                                }
                            }
                            Err(e) => tool::ToolResult {
                                error: true,
                                blocks: vec![context::text(e.to_string())],
                            },
                        }
                    } else if matches!(name, "bash" | "powershell") {
                        let mut env = vec![
                            ("PI_PROVIDER", self.model.provider.as_str()),
                            ("PI_MODEL", self.model.id.as_str()),
                            ("PI_REASONING_LEVEL", self.thinking.as_str()),
                            (
                                "PI_SESSION_ID",
                                self.session.header["id"].as_str().unwrap_or(""),
                            ),
                        ];
                        if let Some(file) = self.session.path.as_ref().and_then(|p| p.to_str()) {
                            env.push(("PI_SESSION_FILE", file));
                        }
                        tool::model_shell(name,&self.cwd,args,&ctl.cancel,&env,&mut |blocks| notify(json!({"type":"tool_execution_update","toolCallId":id,"toolName":name,"args":args,"partialResult":{"content":blocks}})))
                            .unwrap_or_else(|e|tool::ToolResult{error:true,blocks:vec![context::text(e.to_string())]})
                    } else if name == "codemode" && self.mcp.contains(name) {
                        self.codemode(id, args, &ctl.cancel, notify)
                    } else if self.mcp.contains(name) {
                        self.mcp.call(name, args, &ctl.cancel)
                    } else {
                        tool::run(&self.cwd, name, args, &ctl.cancel)
                    };
                    if allowed {
                        let update=self.hook("tool_result",json!({"toolCallId":id,"toolName":name,"input":args,"content":r.blocks,"details":details,"isError":r.error}),true)?;
                        if let Some(content) = update["content"].as_array() {
                            r.blocks = content.clone();
                        }
                        if let Some(d) = update.get("details") {
                            details = d.clone();
                        }
                        if let Some(error) = update["isError"].as_bool() {
                            r.error = error;
                        }
                    }
                    let mut m = json!({"role":"toolResult","toolCallId":id,"toolName":name,"content":r.blocks,"isError":r.error,"durationMs":now_ms().saturating_sub(t),"timestamp":now_ms()});
                    let mut result = json!({"content":r.blocks});
                    if !details.is_null() {
                        m["details"] = details.clone();
                        result["details"] = details;
                    }
                    let event = json!({"type":"tool_execution_end","toolCallId":id,"toolName":name,"result":result,"isError":r.error});
                    self.hook("tool_execution_end", event.clone(), true)?;
                    notify(event);
                    self.transcript(m.clone(), &mut new, notify, false)?;
                    results.push(m);
                }
                notify(json!({"type":"turn_end","message":msg,"toolResults":results}));
                pending = ctl.take(false, self.steer_all);
                if !pending.is_empty() || !calls.is_empty() {
                    continue;
                }
                pending = ctl.take(true, self.follow_all);
                if !pending.is_empty() {
                    continue;
                }
                return Ok(wire::content(&msg));
            }
        })();
        let end = self.hook("agent_end", json!({"messages":new}), false);
        notify(json!({"type":"agent_end","messages":new}));
        let settled = self.hook(
            "agent_settled",
            json!({"aborted":ctl.cancel.aborted()}),
            false,
        );
        notify(json!({"type":"agent_settled","aborted":ctl.cancel.aborted()}));
        end?;
        settled?;
        result
    }
}

fn transient(err: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    if let Some(e) = err.downcast_ref::<std::io::Error>() {
        if matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::BrokenPipe
        ) {
            return true;
        }
    }
    err.to_string()
        .strip_prefix("local model server returned HTTP ")
        .and_then(|s| s.get(..3))
        .and_then(|s| s.parse::<u16>().ok())
        .is_some_and(|code| matches!(code, 408 | 429 | 500 | 502 | 503 | 504 | 529))
}
