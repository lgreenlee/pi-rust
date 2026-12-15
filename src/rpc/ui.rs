//! Read dialog replies even while the command handler is waiting inside an extension.
use pi_rust::extensions::UiRequest;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

#[derive(Default)]
struct Dialog {
    closed: bool,
    waiting: Option<(String, mpsc::Sender<Value>)>,
}

pub(super) fn connect() -> (mpsc::Receiver<io::Result<String>>, mpsc::Sender<UiRequest>) {
    let (lines, input) = mpsc::channel();
    let (requests, ui) = mpsc::channel::<UiRequest>();
    let dialog = Arc::new(Mutex::new(Dialog::default()));
    let reader = dialog.clone();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if let Some(response) = line
                .as_ref()
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .filter(|v| v["type"] == "extension_ui_response")
            {
                let mut d = reader.lock().unwrap();
                if d.waiting
                    .as_ref()
                    .is_some_and(|(id, _)| response["id"] == *id)
                {
                    let (_, channel) = d.waiting.take().unwrap();
                    let _ = channel.send(response);
                }
            } else if lines.send(line).is_err() {
                break;
            }
        }
        let mut d = reader.lock().unwrap();
        d.closed = true;
        d.waiting.take();
    });
    thread::spawn(move || {
        for (seq, req) in ui.iter().enumerate() {
            let id = format!("ui-{}", seq + 1);
            let args = &req.args;
            let method = req.method.as_str();
            let mut event = json!({"type":"extension_ui_request","id":id,"method":method});
            let (remote, fields): (&str, &[(&str, &str)]) = match method {
                "status" => ("setStatus", &[("key", "statusKey"), ("text", "statusText")]),
                "widget" => (
                    "setWidget",
                    &[
                        ("key", "widgetKey"),
                        ("lines", "widgetLines"),
                        ("placement", "widgetPlacement"),
                    ],
                ),
                "title" => ("setTitle", &[("title", "title")]),
                "setEditorText" => ("set_editor_text", &[("text", "text")]),
                "notify" => ("notify", &[("message", "message"), ("type", "notifyType")]),
                "confirm" => (
                    "confirm",
                    &[
                        ("title", "title"),
                        ("message", "message"),
                        ("timeout", "timeout"),
                    ],
                ),
                "select" => (
                    "select",
                    &[
                        ("title", "title"),
                        ("options", "options"),
                        ("timeout", "timeout"),
                    ],
                ),
                "input" => (
                    "input",
                    &[
                        ("title", "title"),
                        ("placeholder", "placeholder"),
                        ("timeout", "timeout"),
                    ],
                ),
                "editor" => ("editor", &[("title", "title"), ("prefill", "prefill")]),
                _ => {
                    let _ = req.answer.send(Value::Null);
                    continue;
                }
            };
            event["method"] = json!(remote);
            for &(local, remote) in fields {
                if let Some(v) = args.get(local) {
                    event[remote] = v.clone();
                }
            }
            if method == "widget" && event["widgetPlacement"].is_null() {
                event["widgetPlacement"] = json!("aboveEditor");
            }
            let is_dialog = matches!(method, "confirm" | "select" | "input" | "editor");
            let (tx, rx) = mpsc::channel();
            if is_dialog {
                let mut d = dialog.lock().unwrap();
                if !d.closed {
                    d.waiting = Some((id, tx));
                } else {
                    drop(tx);
                }
            }
            println!("{event}");
            let value = if is_dialog {
                let response = match args["timeout"].as_u64() {
                    Some(ms) => rx.recv_timeout(Duration::from_millis(ms)).ok(),
                    None => rx.recv().ok(),
                }
                .unwrap_or(Value::Null);
                dialog.lock().unwrap().waiting.take();
                if method == "confirm" {
                    json!(response["cancelled"] != true && response["confirmed"] == true)
                } else if response["cancelled"] != true {
                    response["value"].clone()
                } else {
                    Value::Null
                }
            } else {
                Value::Null
            };
            let _ = req.answer.send(value);
        }
    });
    (input, requests)
}
