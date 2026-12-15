//! The RPC reader stays responsive while a worker streams a model turn.
mod ui;
use pi_rust::{
    agent::{Agent, Control},
    catalog::{self, Model},
    context::text,
    wire, Result,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};

fn response(cmd: &Value, result: Result<Value>) {
    let mut r = json!({"type":"response","command":cmd["type"]});
    if let Some(id) = cmd.get("id") {
        r["id"] = id.clone();
    }
    match result {
        Ok(data) => {
            r["success"] = json!(true);
            if !data.is_null()
                || matches!(
                    cmd["type"].as_str(),
                    Some("cycle_model" | "cycle_thinking_level")
                )
            {
                r["data"] = data;
            }
        }
        Err(e) => {
            r["success"] = json!(false);
            r["error"] = json!(e.to_string());
        }
    }
    println!("{r}");
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().ok_or_else(|| format!("missing {k}").into())
}
fn state(agent: &Agent) -> Value {
    json!({"model":agent.model.public(),"thinkingLevel":agent.thinking,"isStreaming":false,"isCompacting":false,
        "sessionId":agent.session.header["id"],"sessionFile":agent.session.path,"messageCount":agent.session.messages().len(),
        "steeringMode":mode(agent.steer_all),"followUpMode":mode(agent.follow_all),"pendingMessageCount":0,"autoCompactionEnabled":agent.compaction.enabled,"sessionName":agent.session.name()})
}
fn mode(all: bool) -> &'static str {
    if all {
        "all"
    } else {
        "one-at-a-time"
    }
}
fn set_level(agent: &mut Agent, level: &str) -> Result<()> {
    let actual = agent.model.effective_level(level)?;
    if agent.thinking != actual {
        agent
            .session
            .record(json!({"type":"thinking_level_change","thinkingLevel":actual}))?;
        agent.thinking = actual.to_string();
    }
    Ok(())
}
pub(crate) fn change_level(agent: &mut Agent, level: &str) -> Result<()> {
    set_level(agent, level)
}
fn idle(agent: &mut Agent, models: &[Model], dir: &Path, cmd: &Value) -> Result<Value> {
    match field(cmd, "type")? {
        "get_state" => Ok(state(agent)),
        "get_messages" => Ok(json!({"messages":agent.session.messages()})),
        "get_last_assistant_text" => Ok(
            json!({"text":agent.session.messages().iter().rev().find(|m|m["role"]=="assistant").map(wire::content)}),
        ),
        "set_model" => {
            let model = catalog::choose(
                models,
                Some(field(cmd, "modelId")?),
                Some(field(cmd, "provider")?),
            )?;
            agent.session.record(
                json!({"type":"model_change","provider":model.provider,"modelId":model.id}),
            )?;
            agent.model = model;
            Ok(agent.model.public())
        }
        "set_thinking_level" => {
            set_level(agent, field(cmd, "level")?)?;
            Ok(Value::Null)
        }
        "get_available_thinking_levels" => Ok(json!({"levels":agent.model.levels()})),
        "cycle_thinking_level" => {
            let levels = agent.model.levels();
            if levels.len() < 2 {
                return Ok(Value::Null);
            }
            let level = levels[(levels
                .iter()
                .position(|s| *s == agent.thinking)
                .unwrap_or(0)
                + 1)
                % levels.len()];
            set_level(agent, level)?;
            Ok(json!({"level":level}))
        }
        "cycle_model" => {
            let options = models
                .iter()
                .filter(|m| {
                    agent.scope.is_empty()
                        || agent
                            .scope
                            .iter()
                            .any(|p| super::glob(p, &m.label()) || super::glob(p, &m.id))
                })
                .collect::<Vec<_>>();
            if options.len() < 2 {
                return Ok(Value::Null);
            }
            let index = options
                .iter()
                .position(|m| m.label() == agent.model.label())
                .map_or(0, |i| (i + 1) % options.len());
            let m = options[index];
            agent
                .session
                .record(json!({"type":"model_change","provider":m.provider,"modelId":m.id}))?;
            agent.model = m.clone();
            set_level(agent, &agent.thinking.clone())?;
            Ok(
                json!({"model":m.public(),"thinkingLevel":agent.thinking,"isScoped":!agent.scope.is_empty()}),
            )
        }
        "set_steering_mode" | "set_follow_up_mode" => {
            let all = match field(cmd, "mode")? {
                "all" => true,
                "one-at-a-time" => false,
                _ => return Err("unknown queue mode".into()),
            };
            if cmd["type"] == "set_steering_mode" {
                agent.steer_all = all;
            } else {
                agent.follow_all = all;
            }
            Ok(Value::Null)
        }
        "set_auto_retry" => {
            agent.retry = cmd["enabled"].as_bool().ok_or("expected boolean enabled")?;
            Ok(Value::Null)
        }
        "get_session_stats" => Ok(agent.session.stats(agent.model.context)),
        "get_tree" => Ok(json!({"tree":agent.session.tree(),"leafId":agent.session.leaf})),
        "get_entries" => {
            let start = if let Some(s) = cmd.get("since") {
                agent
                    .session
                    .entries
                    .iter()
                    .position(|e| e["id"] == *s)
                    .ok_or("entry not found")?
                    + 1
            } else {
                0
            };
            Ok(json!({"entries":agent.session.entries[start..],"leafId":agent.session.leaf}))
        }
        "get_commands" => {
            let mut commands = agent.extensions.commands.clone();
            commands.extend(agent.context.template_info.clone());
            commands.extend(agent.context.skills.iter().map(|(n,p,d)|json!({"name":format!("skill:{n}"),"description":d,"source":"skill","sourceInfo":{"path":p,"source":"local","origin":"top-level"}})));
            Ok(json!({"commands":commands}))
        }
        "new_session" | "switch_session" | "fork" | "clone" => {
            super::session_change(agent, dir, cmd)
        }
        "set_session_name" => {
            agent
                .session
                .record(json!({"type":"session_info","name":field(cmd,"name")?}))?;
            Ok(Value::Null)
        }
        "set_auto_compaction" => {
            agent.compaction.enabled =
                cmd["enabled"].as_bool().ok_or("expected boolean enabled")?;
            Ok(Value::Null)
        }
        "compact" => Ok(agent
            .compact(
                true,
                cmd["customInstructions"].as_str().unwrap_or(""),
                &Control::default(),
                &mut |_| {},
            )?
            .unwrap_or(Value::Null)),
        "get_fork_messages" => Ok(
            json!({"messages":agent.session.entries.iter().filter(|e|e["message"]["role"]=="user").map(|e|json!({"entryId":e["id"],"text":wire::content(&e["message"])})).collect::<Vec<_>>()}),
        ),
        "export_html" => {
            let p = cmd["outputPath"].as_str().unwrap_or("session.html");
            agent.session.export(Path::new(p))?;
            Ok(json!({"path":p}))
        }
        _ => Err("unknown RPC command".into()),
    }
}

pub(super) fn run(mut agent: Agent, models: Vec<Model>, dir: PathBuf) -> Result<()> {
    let (input, ui) = ui::connect();
    agent.extensions.attach_ui(ui, "rpc");
    agent.hook("session_start", json!({"reason":"startup"}), false)?;
    let agent = Arc::new(Mutex::new(agent));
    let available = json!({"models":models.iter().map(Model::public).collect::<Vec<_>>()});
    let mut worker: Option<JoinHandle<()>> = None;
    let settled = Arc::new(AtomicBool::new(false));
    let mut control = Control::default();
    let mut shell_mode = false;
    let mut shell_cancel = pi_rust::agent::Cancel::default();
    let mut cached = state(&agent.lock().unwrap());
    for line in input {
        let cmd: Value = match serde_json::from_str(&line?) {
            Ok(v) => v,
            Err(e) => {
                response(&Value::Null, Err(e.into()));
                continue;
            }
        };
        if worker
            .as_ref()
            .is_some_and(|w| w.is_finished() || settled.load(Ordering::Acquire))
        {
            worker
                .take()
                .unwrap()
                .join()
                .map_err(|_| "RPC worker failed")?;
        }
        let busy = worker.is_some();
        if !busy {
            shell_mode = false;
        }
        let kind = cmd["type"].as_str().unwrap_or("");
        match kind {
            "get_available_models" => response(&cmd, Ok(available.clone())),
            "abort_bash" => {
                shell_cancel.abort();
                response(&cmd, Ok(Value::Null));
            }
            "abort_retry" => {
                control.retry_abort.store(true, Ordering::Release);
                response(&cmd, Ok(Value::Null));
            }
            "bash" if !busy => {
                let command = match field(&cmd, "command") {
                    Ok(s) => s.to_owned(),
                    Err(e) => {
                        response(&cmd, Err(e));
                        continue;
                    }
                };
                let shared = agent.clone();
                cached = state(&agent.lock().unwrap());
                shell_mode = true;
                shell_cancel = Default::default();
                let cancel = shell_cancel.clone();
                settled.store(false, Ordering::Release);
                let done = settled.clone();
                worker = Some(thread::spawn(move || {
                    let mut a = shared.lock().unwrap();
                    let result = a.user_shell(
                        &command,
                        cmd["excludeFromContext"] == true,
                        &cancel,
                        &mut |chunk| {
                            let mut e = json!({"type":"bash_execution_update","delta":chunk});
                            if let Some(id) = cmd.get("id") {
                                e["id"] = id.clone();
                            }
                            println!("{e}");
                        },
                    );
                    done.store(true, Ordering::Release);
                    response(&cmd, result);
                }));
            }
            "abort" => {
                if busy && !shell_mode {
                    control.cancel.abort();
                    worker
                        .take()
                        .unwrap()
                        .join()
                        .map_err(|_| "RPC worker failed")?;
                }
                response(&cmd, Ok(Value::Null));
            }
            "get_state" if busy => {
                let mut st = cached.clone();
                st["isStreaming"] = json!(!shell_mode);
                st["pendingMessageCount"] = json!(control.pending());
                response(&cmd, Ok(st));
            }
            "clear_queue" => {
                response(&cmd, Ok(control.clear()));
            }
            "get_state" => {
                let mut st = state(&agent.lock().unwrap());
                st["pendingMessageCount"] = json!(control.pending());
                response(&cmd, Ok(st));
            }
            "steer" | "follow_up" | "prompt"
                if busy && !shell_mode || !busy && matches!(kind, "steer" | "follow_up") =>
            {
                let behavior = if kind == "prompt" {
                    cmd["streamingBehavior"].as_str().unwrap_or("")
                } else {
                    kind
                };
                let r = match behavior {
                    "steer" | "follow_up" | "followUp" => field(&cmd, "message").map(|s| {
                        let mut b = cmd["images"].as_array().cloned().unwrap_or_default();
                        b.push(text(s));
                        control.queue_blocks(b, behavior != "steer");
                        json!({"disposition":"queued"})
                    }),
                    _ => Err("agent is streaming; specify streamingBehavior".into()),
                };
                response(&cmd, r);
            }
            "prompt" if !busy => {
                let s = match field(&cmd, "message") {
                    Ok(s) => s,
                    Err(e) => {
                        response(&cmd, Err(e));
                        continue;
                    }
                };
                let mut body = cmd["images"].as_array().cloned().unwrap_or_default();
                {
                    let mut a = agent.lock().unwrap();
                    match a.extension_command(s) {
                        Ok(true) => {
                            response(&cmd, Ok(json!({"disposition":"handled"})));
                            continue;
                        }
                        Err(e) => {
                            response(&cmd, Err(e));
                            continue;
                        }
                        Ok(false) => {}
                    }
                    cached = state(&a);
                    match a.context.expand(s) {
                        Ok(s) => body.push(text(s)),
                        Err(e) => {
                            response(&cmd, Err(e));
                            continue;
                        }
                    }
                }
                control = control.next_turn();
                let ctl = control.clone();
                let shared = agent.clone();
                response(&cmd, Ok(json!({"disposition":"started"})));
                settled.store(false, Ordering::Release);
                let settled = settled.clone();
                worker = Some(thread::spawn(move || {
                    let _ = shared.lock().unwrap().prompt(body, &ctl, &mut |event| {
                        if event["type"] == "agent_settled" {
                            settled.store(true, Ordering::Release);
                        }
                        println!("{event}");
                    });
                }));
            }
            _ if busy => response(&cmd, Err("agent is streaming".into())),
            _ => response(&cmd, idle(&mut agent.lock().unwrap(), &models, &dir, &cmd)),
        }
    }
    if let Some(w) = worker {
        w.join().map_err(|_| "RPC worker failed")?;
    }
    agent
        .lock()
        .unwrap()
        .hook("session_shutdown", json!({"reason":"quit"}), false)?;
    Ok(())
}
