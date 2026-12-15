//! Native terminal and script entry points.
mod rpc;
mod terminal;
use pi_rust::{
    agent::{Agent, Control},
    catalog,
    context::{text, Context},
    mcp,
    session::{self, Session},
    tool, Result,
};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
const HELP: &str = r#"pi-rust — local Rust coding agent
Usage: pi-rust [options] [@files] [prompt...]

  -p, --print                 Print the final response and exit
  --mode text|json|rpc        Terminal, JSON events, or JSONL RPC
  --model [provider/]id       Select a configured local model
  --provider name             Restrict model selection to this provider
  --list-models [filter]      List local model profiles
  --tools names               Select read,bash,edit,write,grep,find,ls,powershell
  --exclude-tools names       Exclude specific tools
  --no-tools                  Disable model tool calls
  --codemode                  Run isolated JavaScript over selected MCP tools (experimental)
  --no-mcp                    Skip configured MCP servers
  --session path-or-id        Open or create a Pi JSONL session
  --session-dir path          Choose a session directory
  -c, --continue              Continue the newest session for this directory
  -r, --resume                Pick a saved session
  --fork path-or-id           Start a session from a saved conversation
  --no-session                Keep this conversation in memory
  --name name                 Set a session display name
  --export session [html]     Export a session transcript
  --system-prompt text        Replace the default system prompt
  --append-system-prompt s    Append instructions or contents of a file
  -e, --extension path        Load a local extension after application opt-in
  --no-extensions             Disable extensions for this invocation
  --skill path                Load a Markdown skill
  --prompt-template path      Load a Markdown prompt template
  -a, --approve               Trust project-local resources for this run
  -na, --no-approve           Ignore project-local resources for this run
  -nc, --no-context-files     Skip AGENTS.md and CLAUDE.md context
  --thinking level            Configure reasoning for models that support it
  --version                   Print the native harness version

PI_RUST_BASE_URL selects an HTTP /v1 endpoint on this machine or a private LAN.
--theme PATH, --use-theme NAME, --no-themes and --verbose control terminal startup.
The default model profiles and settings are read from ~/.pi/agent.
"#;
#[derive(Default)]
struct Args {
    mode: String,
    print: bool,
    model: Option<String>,
    provider: Option<String>,
    listing: Option<String>,
    ephemeral: bool,
    session: Option<String>,
    session_id: Option<String>,
    model_scope: Option<String>,
    session_dir: Option<PathBuf>,
    name: Option<String>,
    fork: Option<String>,
    resume: bool,
    cont: bool,
    tools: Option<String>,
    exclude: Option<String>,
    no_tools: bool,
    no_builtin: bool,
    codemode: bool,
    no_mcp: bool,
    trust: Option<bool>,
    no_context: bool,
    no_skills: bool,
    no_templates: bool,
    system: Option<String>,
    append: Vec<String>,
    skills: Vec<PathBuf>,
    extensions: Vec<PathBuf>,
    no_extensions: bool,
    templates: Vec<PathBuf>,
    themes: Vec<PathBuf>,
    use_theme: Option<String>,
    no_themes: bool,
    verbose: bool,
    thinking: Option<String>,
    words: Vec<String>,
    export: Option<PathBuf>,
    key: Option<String>,
    fullscreen: Option<bool>,
}
fn parse() -> Result<Option<Args>> {
    let mut a = Args::default();
    let mut it = env::args().skip(1).peekable();
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("missing value for {k}"));
        match k.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "-v" | "--version" => {
                println!("pi-rust {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-p" | "--print" => a.print = true,
            "--mode" => a.mode = val()?,
            "--model" => a.model = Some(val()?),
            "--provider" => a.provider = Some(val()?),
            "--api-key" => a.key = Some(val()?),
            "--list-models" => {
                a.listing = Some(it.next_if(|s| !s.starts_with('-')).unwrap_or_default())
            }
            "--no-session" => a.ephemeral = true,
            "-c" | "--continue" => a.cont = true,
            "-r" | "--resume" => a.resume = true,
            "--session" => a.session = Some(val()?),
            "--session-id" => a.session_id = Some(val()?),
            "--models" => a.model_scope = Some(val()?),
            "--session-dir" => a.session_dir = Some(val()?.into()),
            "--fork" => a.fork = Some(val()?),
            "--name" | "-n" => a.name = Some(val()?),
            "--no-tools" | "-nt" => a.no_tools = true,
            "--no-builtin-tools" | "-nbt" => a.no_builtin = true,
            "-t" | "--tools" => a.tools = Some(val()?),
            "--exclude-tools" | "-xt" => a.exclude = Some(val()?),
            "--codemode" => a.codemode = true,
            "--no-mcp" => a.no_mcp = true,
            "-a" | "--approve" => a.trust = Some(true),
            "-na" | "--no-approve" => a.trust = Some(false),
            "-nc" | "--no-context-files" => a.no_context = true,
            "--no-skills" | "-ns" => a.no_skills = true,
            "--no-prompt-templates" | "-np" => a.no_templates = true,
            "--skill" => a.skills.push(val()?.into()),
            "--prompt-template" => a.templates.push(val()?.into()),
            "--system-prompt" => a.system = Some(val()?),
            "--append-system-prompt" => a.append.push(val()?),
            "--thinking" => a.thinking = Some(val()?),
            "--tui-mode" => {
                let m = val()?;
                if !matches!(m.as_str(), "regular" | "fullscreen") {
                    return Err("unknown terminal mode".into());
                }
                a.fullscreen = Some(m == "fullscreen");
            }
            "--export" => a.export = Some(val()?.into()),
            "--extension" | "-e" => a.extensions.push(val()?.into()),
            "--no-extensions" | "-ne" => a.no_extensions = true,
            "--offline" => {}
            "--no-themes" => a.no_themes = true,
            "--theme" => a.themes.push(val()?.into()),
            "--use-theme" => a.use_theme = Some(val()?),
            "--verbose" => a.verbose = true,
            "--" => {
                a.words.extend(it);
                break;
            }
            _ if k.starts_with('-') => {
                return Err(format!("unsupported option {k}; see --help").into())
            }
            _ => a.words.push(k),
        }
    }
    if !matches!(a.mode.as_str(), "" | "text" | "json" | "rpc") {
        return Err("unknown output mode".into());
    }
    if let Some(list) = &a.tools {
        let items = list.split(',').map(str::trim).collect::<Vec<_>>();
        let modifiers = items.iter().filter(|s| s.starts_with(['+', '-'])).count();
        if modifiers != 0
            && (modifiers != items.len() || items.iter().any(|s| s.contains('*') || s.len() == 1))
        {
            return Err("use either a list of tool patterns or a list of +name and -name modifiers with exact names".into());
        }
    }
    Ok(Some(a))
}
fn project_trust(cwd: &Path, over: Option<bool>) -> Result<bool> {
    if let Some(b) = over {
        return Ok(b);
    }
    let trust = catalog::read_json(&catalog::agent_dir()?.join("trust.json"))?;
    let canonical = cwd.canonicalize()?;
    Ok(canonical
        .ancestors()
        .find_map(|p| trust.get(p.to_str()?)?.as_bool())
        .unwrap_or(false))
}
fn selected(name: &str, default: bool, selection: Option<&str>) -> bool {
    let Some(list) = selection else {
        return default;
    };
    let mut result = default && list.split(',').all(|v| v.trim().starts_with(['+', '-']));
    for item in list.split(',').map(str::trim) {
        if glob(item.trim_start_matches(['+', '-']), name) {
            result = !item.starts_with('-');
        }
    }
    result
}
fn default_tool_names(items: &Value) -> Result<Vec<String>> {
    let entries = items
        .as_array()
        .ok_or("defaultTools must be an array")?
        .iter()
        .map(|v| v.as_str().ok_or("expected a tool name"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut names = entries
        .iter()
        .filter(|s| !s.starts_with(['+', '-']))
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    if names.is_empty() && !entries.is_empty() {
        names.extend(tool::DEFAULT.iter().map(|s| s.to_string()));
    }
    for entry in entries {
        if let Some(name) = entry.strip_prefix('-') {
            names.retain(|n| n != name);
        }
        if let Some(name) = entry.strip_prefix('+') {
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push(name.to_owned());
            }
        }
    }
    Ok(names)
}
fn builtin_tools(a: &Args, settings: &Value) -> Result<Vec<String>> {
    if a.no_tools || a.no_builtin {
        return Ok(vec![]);
    }
    let configured = settings
        .get("defaultTools")
        .map(default_tool_names)
        .transpose()?;
    Ok(tool::BUILTINS
        .iter()
        .copied()
        .filter(|name| {
            let default = configured.as_ref().map_or_else(
                || tool::DEFAULT.contains(name),
                |list| list.iter().any(|n| n == name),
            );
            selected(name, default, a.tools.as_deref()) && !excluded(name, a)
        })
        .map(str::to_owned)
        .collect())
}
fn excluded(name: &str, a: &Args) -> bool {
    a.exclude
        .as_ref()
        .is_some_and(|list| list.split(',').any(|p| glob(p.trim(), name)))
}
fn local_settings(cwd: &Path, trusted: bool) -> Result<Value> {
    let mut settings = catalog::read_json(&catalog::agent_dir()?.join("settings.json"))?;
    if trusted {
        let local = catalog::read_json(&cwd.join(".pi/settings.json"))?;
        for (k, value) in local.as_object().into_iter().flatten() {
            if k == "defaultTools" {
                if let (Some(base), Some(extra)) = (settings[k].as_array_mut(), value.as_array()) {
                    if extra
                        .iter()
                        .all(|v| v.as_str().is_some_and(|s| s.starts_with(['+', '-'])))
                        && !extra.is_empty()
                    {
                        base.extend(extra.iter().cloned());
                        continue;
                    }
                }
            }
            settings[k] = value.clone();
        }
    }
    Ok(settings)
}
fn load_extensions(agent: &mut Agent, a: &Args, trust: bool) -> Result<()> {
    let mut extensions =
        pi_rust::extensions::Extensions::load(&agent.cwd, trust, a.no_extensions, &a.extensions)?;
    extensions.definitions.retain(|t| {
        t["function"]["name"].as_str().is_some_and(|name| {
            !a.no_tools
                && selected(name, true, a.tools.as_deref())
                && !excluded(name, a)
                && (!tool::BUILTINS.contains(&name)
                    || agent.tools.iter().any(|t| t["function"]["name"] == name))
        })
    });
    agent.extensions = extensions;
    Ok(())
}
fn glob(p: &str, s: &str) -> bool {
    mcp::matches(p, s)
}
pub(crate) fn fresh(dir: &Path, cwd: &Path, persist: bool) -> Result<Session> {
    Session::create(cwd, dir, persist)
}
fn choose_session(dir: &Path) -> Result<PathBuf> {
    let sessions = session::list(dir)?;
    if sessions.is_empty() {
        return Err("no saved sessions".into());
    }
    if !io::stdin().is_terminal() {
        return Ok(sessions[0].clone());
    }
    for (i, s) in sessions.iter().enumerate() {
        eprintln!("{}  {}", i + 1, s.file_name().unwrap().to_string_lossy())
    }
    eprint!("Session number: ");
    io::stderr().flush()?;
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    let n = s.trim().parse::<usize>()?;
    sessions
        .get(n.saturating_sub(1))
        .cloned()
        .ok_or("invalid selection".into())
}
fn initial_session(cwd: &Path, dir: &Path, a: &Args) -> Result<Session> {
    if a.ephemeral && (a.session.is_some() || a.fork.is_some() || a.cont || a.resume) {
        return Err("choose an ephemeral or a saved session".into());
    }
    if let Some(id) = &a.session_id {
        if a.ephemeral || a.session.is_some() || a.fork.is_some() || a.cont || a.resume {
            return Err("conflicting session options".into());
        }
        return Session::open_id(cwd, dir, id);
    }
    if let Some(src) = &a.fork {
        let path = session::resolve(dir, src)?;
        if !path.is_file() {
            return Err("session not found".into());
        }
        let old = Session::open(cwd, Some(path))?;
        return old.fork(dir, cwd, old.leaf.as_deref());
    }
    let path = if let Some(f) = &a.session {
        Some(session::resolve(dir, f)?)
    } else if a.resume {
        Some(choose_session(dir)?)
    } else if a.cont {
        session::list(dir)?.into_iter().next()
    } else {
        None
    };
    if let Some(p) = path {
        Session::open(cwd, Some(p))
    } else {
        fresh(dir, cwd, !a.ephemeral)
    }
}
pub(crate) fn input(agent: &Agent, words: &[String]) -> Result<Vec<Value>> {
    let mut body = vec![];
    let mut prompt = vec![];
    for word in words {
        if let Some(file) = word.strip_prefix('@').filter(|s| !s.is_empty()) {
            let p = agent.cwd.join(file);
            if let Some(image) = tool::image(&p)? {
                body.push(image)
            } else {
                body.push(text(format!(
                    "<file name=\"{file}\">\n{}\n</file>",
                    fs::read_to_string(p)?
                )));
            }
        } else {
            prompt.push(word.as_str());
        }
    }
    if !prompt.is_empty() {
        body.push(text(agent.context.expand(&prompt.join(" "))?));
    }
    Ok(body)
}
fn session_change(agent: &mut Agent, dir: &Path, cmd: &Value) -> Result<Value> {
    switch_session(agent, dir, cmd, vec![])
}

fn switch_session(
    agent: &mut Agent,
    dir: &Path,
    cmd: &Value,
    entries: Vec<Value>,
) -> Result<Value> {
    let kind = cmd["type"].as_str().ok_or("missing session operation")?;
    let reason = match kind {
        "new_session" => "new",
        "switch_session" => "resume",
        "fork" | "clone" => "fork",
        _ => return Err("unknown session operation".into()),
    };
    let mut event = json!({"reason":reason});
    let mut path = None;
    let entry = if kind == "clone" {
        agent.session.leaf.clone()
    } else {
        cmd["entryId"].as_str().map(str::to_owned)
    };
    let before = if reason == "fork" {
        event["entryId"] = json!(entry.as_deref().ok_or("missing fork entry")?);
        event["position"] = json!(if kind == "fork" { "before" } else { "at" });
        "session_before_fork"
    } else {
        if reason == "resume" {
            let p = session::resolve(
                dir,
                cmd["sessionPath"].as_str().ok_or("missing session path")?,
            )?;
            if !p.is_file() {
                return Err("session not found".into());
            }
            event["targetSessionFile"] = json!(p);
            path = Some(p);
        }
        "session_before_switch"
    };
    let decision = agent.hook(before, event, false)?;
    if decision["cancel"] == true {
        return Ok(json!({"cancelled":true}));
    }
    let mut result = json!({"cancelled":false});
    let next = match kind {
        "new_session" => {
            Session::create_with_entries(&agent.cwd, dir, agent.session.path.is_some(), entries)?
        }
        "switch_session" => Session::open(&agent.cwd, path)?,
        "fork" => {
            let (s, selected) =
                agent
                    .session
                    .fork_before(dir, &agent.cwd, entry.as_deref().unwrap())?;
            result["text"] = json!(selected);
            s
        }
        _ => agent.session.fork(dir, &agent.cwd, entry.as_deref())?,
    };
    let previous = agent.session.path.clone();
    let mut shutdown = json!({"reason":reason});
    if let Some(target) = next.path.as_ref() {
        shutdown["targetSessionFile"] = json!(target);
    }
    agent.hook("session_shutdown", shutdown, false)?;
    agent.session = next;
    let mut start = json!({"reason":reason});
    if let Some(file) = previous {
        start["previousSessionFile"] = json!(file);
    }
    agent.hook("session_start", start, false)?;
    Ok(result)
}

fn pick_command(
    editor: &mut terminal::Editor,
    agent: &Agent,
    models: &[catalog::Model],
    dir: &Path,
    line: &str,
) -> Result<Option<String>> {
    if line.contains(' ') {
        return Ok(Some(line.into()));
    }
    let mut initial = 0;
    let items: Vec<(String, String)> = match line {
        "/model" | "/model-cycle" | "/model-previous" => {
            let models = models
                .iter()
                .filter(|m| {
                    agent.scope.is_empty()
                        || agent
                            .scope
                            .iter()
                            .any(|p| glob(p, &m.label()) || glob(p, &m.id))
                })
                .collect::<Vec<_>>();
            initial = models
                .iter()
                .position(|m| m.label() == agent.model.label())
                .unwrap_or(0);
            if line == "/model-cycle" || line == "/model-previous" {
                return Ok(models
                    .get(
                        (initial
                            + if line == "/model-previous" {
                                models.len().saturating_sub(1)
                            } else {
                                1
                            })
                            % models.len().max(1),
                    )
                    .map(|m| format!("/model {}", m.label())));
            }
            models
                .into_iter()
                .map(|m| {
                    (
                        format!("/model {}", m.label()),
                        format!("{}  {}", m.id, m.provider),
                    )
                })
                .collect()
        }
        "/thinking" | "/thinking-cycle" => {
            let levels = agent.model.levels();
            initial = levels
                .iter()
                .position(|l| *l == agent.thinking)
                .unwrap_or(0);
            if line == "/thinking-cycle" {
                return Ok(levels
                    .get((initial + 1) % levels.len().max(1))
                    .map(|l| format!("/thinking {l}")));
            }
            levels
                .into_iter()
                .map(|l| (format!("/thinking {l}"), l.into()))
                .collect()
        }
        "/resume" => session::list(dir)?
            .into_iter()
            .map(|p| {
                (
                    format!("/resume {}", p.display()),
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect(),
        "/tree" | "/fork" => agent
            .session
            .entries
            .iter()
            .filter(|e| {
                e["type"] == "message" && (line != "/fork" || e["message"]["role"] == "user")
            })
            .filter_map(|e| {
                let m = &e["message"];
                let role = m["role"].as_str()?;
                if role == "system" {
                    return None;
                }
                let id = e["id"].as_str()?;
                Some((
                    format!("{line} {id}"),
                    format!(
                        "{} {role}  {}",
                        if Some(id) == agent.session.leaf.as_deref() {
                            "•"
                        } else {
                            " "
                        },
                        pi_rust::wire::content(m).lines().next().unwrap_or("")
                    ),
                ))
            })
            .collect(),
        "/settings" => vec![
            (
                format!(
                    "/settings compaction {}",
                    if agent.compaction.enabled {
                        "off"
                    } else {
                        "on"
                    }
                ),
                format!(
                    "Auto-compaction     {}",
                    if agent.compaction.enabled {
                        "On"
                    } else {
                        "Off"
                    }
                ),
            ),
            (
                format!("/settings retry {}", if agent.retry { "off" } else { "on" }),
                format!(
                    "Auto-retry          {}",
                    if agent.retry { "On" } else { "Off" }
                ),
            ),
            (
                "/pick-thinking".into(),
                format!("Thinking level      {}", agent.thinking),
            ),
            ("/pick-theme".into(), "Theme".into()),
            ("/extensions status".into(), "Local extensions".into()),
        ],
        "/pick-theme" => editor
            .themes
            .keys()
            .map(|x| (format!("/settings theme {x}"), x.clone()))
            .collect(),
        _ => return Ok(Some(line.to_owned())),
    };
    let title = match line {
        "/model" => "Select model",
        "/thinking" => "Thinking level",
        "/resume" => "Resume session",
        "/tree" => "Session tree",
        "/fork" => "Fork from message",
        "/pick-theme" => "Theme",
        _ => "Settings",
    };
    if items.is_empty() {
        editor.notice(format!("{title}: no entries"));
        return Ok(None);
    }
    let chosen = if matches!(line, "/model" | "/thinking") {
        let (choice, save) = editor.choose_default(
            title,
            &items,
            initial,
            if line == "/model" {
                "app.models.save"
            } else {
                "app.thinking.save"
            },
        );
        if save {
            if let Some((_, value)) = choice.as_ref().and_then(|s| s.split_once(' ')) {
                let file = catalog::agent_dir()?.join("settings.json");
                if line == "/model" {
                    let m = catalog::choose(models, Some(value), None)?;
                    catalog::update_file(&file, |s| {
                        s["defaultModel"] = json!(m.id);
                        s["defaultProvider"] = json!(m.provider);
                        Ok(())
                    })?;
                } else {
                    setting("defaultThinkingLevel", json!(value))?;
                }
            }
        }
        choice
    } else {
        editor.choose(title, &items, initial)
    };
    match chosen.as_deref() {
        Some("/pick-thinking") => pick_command(editor, agent, models, dir, "/thinking"),
        Some("/pick-theme") => pick_command(editor, agent, models, dir, "/pick-theme"),
        _ => Ok(chosen),
    }
}
fn interactive(
    mut agent: Agent,
    models: &[catalog::Model],
    dir: &Path,
    first: Vec<Value>,
    a: &Args,
) -> Result<()> {
    let trusted = project_trust(&agent.cwd, a.trust)?;
    let mut settings = local_settings(&agent.cwd, trusted)?;
    let fullscreen = a
        .fullscreen
        .unwrap_or(settings["tuiMode"].as_str() != Some("regular"));
    let providers = models
        .iter()
        .map(|m| &m.provider)
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        > 1;
    let themes = terminal::discover_themes(&agent.cwd, trusted, a.no_themes, &a.themes)?;
    if let Some(spec) = &a.use_theme {
        let (light, dark) = spec.split_once('/').unwrap_or((spec, spec));
        if !themes.contains_key(light) || !themes.contains_key(dark) {
            return Err(format!("unknown theme {spec}").into());
        }
        settings["theme"] = json!({"light":light,"dark":dark});
    }
    if a.verbose {
        settings["quietStartup"] = json!(false);
    }
    let mut editor = terminal::Editor::open(&agent, &settings, themes, fullscreen, providers)?;
    editor.bind(&mut agent, "startup")?;
    macro_rules! say {($($arg:tt)*)=>{editor.notice(format!($($arg)*))};}
    if !first.is_empty() {
        if let Err(e) = editor.turn(&mut agent, first) {
            editor.notice(e.to_string());
        }
    }
    loop {
        editor.view.refresh(&agent);
        editor.suggestions_from(&agent);
        let Some(s) = editor.line() else {
            break;
        };
        let Some(s) = pick_command(&mut editor, &agent, models, dir, s.trim_end())? else {
            continue;
        };
        let line = s.trim_end();
        if line.is_empty() {
            continue;
        }
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        let result = (|| -> Result<()> {
            match cmd {
                "/quit" | "/exit" => {}
                "/hotkeys"=>say!("{}",editor.hotkeys()),
                "/help" => say!("{}\n!command runs Bash; !!command excludes its output from model context.",editor.names()),
                "/extensions"=>{
                    match arg.split_once(' ').unwrap_or((arg,"")){
                        ("enable",path) if !path.is_empty()=>{
                            if a.no_extensions{return Err("restart without --no-extensions before enabling the engine".into())}
                            pi_rust::extensions::configure(Some(Path::new(path)))?;
                            let trusted=project_trust(&agent.cwd,a.trust)?;load_extensions(&mut agent,a,trusted)?;editor.bind(&mut agent,"reload")?;
                            say!("Extensions enabled.");
                        },
                        ("disable","")=>{pi_rust::extensions::configure(None)?;agent.extensions=Default::default();editor.clear_extension_ui();say!("Extensions disabled.");},
                        ("","")|("status","")=>{let v=pi_rust::extensions::settings()?;say!("Extensions {}. Use /extensions enable /absolute/path/to/node or /extensions disable.",if v["extensions"]["enabled"]==true&&!a.no_extensions{"enabled"}else{"disabled"});},
                        _=>return Err("use /extensions enable /absolute/path/to/node or /extensions disable".into())
                    }
                }
                "/login"|"/logout"=>{
                    let provider=if arg.is_empty(){&agent.model.provider}else{arg};
                    if !models.iter().any(|m|m.provider==provider){return Err("choose a configured local provider".into())}
                    let key=if cmd=="/login"{let key=editor.secret("Local provider API key:")?;if key.is_empty(){return Err("empty API key".into())}Some(key)}else{None};
                    catalog::update_file(&catalog::agent_dir()?.join("auth.json"),|v|{if let Some(k)=&key{v[provider]=json!({"type":"api_key","key":k})}else if let Some(obj)=v.as_object_mut(){obj.remove(provider);}Ok(())})?;
                    if agent.model.provider==provider{agent.model=catalog::choose(&catalog::load()?,Some(&agent.model.id),Some(provider))?;}
                    say!("Updated local provider authentication.");
                }
                "/settings" if arg.is_empty()=>{
                    say!("Thinking: {}\nAuto-compaction: {}\nAuto-retry: {}\nSteering: {}\nFollow-ups: {}\nUse /settings <compaction|retry> <on|off>, /thinking <level>, /scoped-models, or /extensions.",agent.thinking,agent.compaction.enabled,agent.retry,if agent.steer_all{"all"}else{"one-at-a-time"},if agent.follow_all{"all"}else{"one-at-a-time"});
                }
                "/settings" if arg.starts_with("theme ")=>{
                    let name=arg.trim_start_matches("theme ");
                    if !editor.themes.contains_key(name){return Err(format!("unknown theme {name}").into());}
                    setting("theme",json!(name))?;settings["theme"]=json!(name);editor.apply_theme(&settings);
                }
                "/settings"=>{let(key,value)=arg.split_once(' ').ok_or("use /settings <compaction|retry> <on|off>")?;
                    let enabled=match value{"on"=>true,"off"=>false,_=>return Err("expected on or off".into())};
                    if !matches!(key,"compaction"|"retry"){return Err("unknown setting".into())}
                    catalog::update_file(&catalog::agent_dir()?.join("settings.json"),|v|{v[key]["enabled"]=json!(enabled);Ok(())})?;
                    if key=="retry"{agent.retry=enabled}else{agent.compaction.enabled=enabled}
                }
                "/scoped-models" if arg.is_empty()=>say!("{}\nUse /scoped-models <comma-separated model patterns> or /scoped-models all.",if agent.scope.is_empty(){"all local models".to_owned()}else{agent.scope.join(", ")}),
                "/scoped-models"=>{let scope=if arg=="all"{vec![]}else{arg.split(',').map(|s|s.trim().to_owned()).collect::<Vec<_>>()};
                    if scope.iter().any(|p|!models.iter().any(|m|glob(p,&m.label())||glob(p,&m.id))){return Err("a model pattern matched no local profile".into())}
                    setting("enabledModels",json!(scope))?;agent.scope=scope;
                }
                "/trust" if arg.is_empty()=>say!("{} is {}. Use /trust yes or /trust no.",agent.cwd.display(),if project_trust(&agent.cwd,None)?{"trusted"}else{"untrusted"}),
                "/trust"=>{let value=match arg{"yes"=>true,"no"=>false,_=>return Err("use /trust yes or /trust no".into())};
                    catalog::update_file(&catalog::agent_dir()?.join("trust.json"),|v|{v[agent.cwd.canonicalize()?.to_str().ok_or("invalid project path")?]=json!(value);Ok(())})?;
                    reload(&mut agent,a)?;editor.bind(&mut agent,"reload")?;},
                "/import"=>{
                    if arg.is_empty(){return Err("use /import <session.jsonl>".into())}
                    let source=agent.cwd.join(arg);let next=Session::import(dir,&source)?;
                    agent.cwd=Path::new(next.header["cwd"].as_str().ok_or("session working directory missing")?).canonicalize()?;agent.session=next;reload(&mut agent,a)?;editor.bind(&mut agent,"reload")?;
                    say!("Imported {}",source.display());
                }
                "/llama"=>{
                    let(action,model)=arg.split_once(' ').unwrap_or((arg,""));
                    let config=catalog::read_json(&catalog::agent_dir()?.join("models.json"))?;
                    let auth=catalog::read_json(&catalog::agent_dir()?.join("auth.json"))?;
                    let configured=std::env::var("LLAMA_BASE_URL").ok();
                    let base=configured.as_deref().or(config["providers"]["llama.cpp"]["baseUrl"].as_str()).or(auth["llama.cpp"]["baseUrl"].as_str()).unwrap_or("http://127.0.0.1:8080").trim_end_matches('/').trim_end_matches("/v1");
                    let ep=pi_rust::endpoint::Endpoint::parse(base)?;
                    let(method,route,body)=match(action,model){(""|"list","")=>("GET","models",None),("load"|"unload",m) if !m.is_empty()=>("POST",if action=="load"{"models/load"}else{"models/unload"},Some(serde_json::to_vec(&json!({"model":m}))?)),_=>return Err("use /llama [load|unload <model>]".into())};
                    let headers=if let Some(m)=models.iter().find(|m|m.provider=="llama.cpp" && m.endpoint.url().trim_end_matches("/v1")==ep.url()){m.headers.clone()}else{std::env::var("LLAMA_API_KEY").ok().map(|key|vec![("Authorization".into(),format!("Bearer {key}"))]).unwrap_or_default()};
                    let mut out=vec![];ep.exchange(route,method,body.as_deref(),&headers,&Default::default(),&mut out)?;say!("{}",String::from_utf8_lossy(&out));
                }
                "/reload"=>{reload(&mut agent,a)?;editor.bind(&mut agent,"reload")?;say!("Reloaded project resources and extensions.");},
                "/mcp"=>{if arg=="reconnect"{reload(&mut agent,a)?;editor.bind(&mut agent,"reload")?;}else if !arg.is_empty(){return Err("use /mcp or /mcp reconnect".into())}
                    let tools=agent.mcp.definitions();for t in &tools{say!("{}",t["function"]["name"].as_str().unwrap_or(""))}say!("{} directly exposed MCP tools",tools.len());},
                "/copy"=>{let msg=agent.session.messages().into_iter().rev().find(|m|m["role"]=="assistant").ok_or("no assistant reply")?;
                    let data=pi_rust::wire::content(&msg);print!("\x1b]52;c;{}\x07",tool::base64(data.as_bytes()));io::stdout().flush()?;},
                "/changelog"=>say!("pi-rust {} (Pi 1.5.2 interface)\nNative local inference, interactive extension controls, session inspection, and RPC.",env!("CARGO_PKG_VERSION")),
                "/thinking" if arg.is_empty()=>say!("{} ({})",agent.thinking,agent.model.levels().join(", ")),
                "/thinking"=>rpc::change_level(&mut agent,arg)?,

                "/model" if arg.is_empty() => { for m in models { say!("{}",m.label()); } }
                "/model" => {
                    let m=catalog::choose(models,Some(arg),None)?;
                    agent.session.record(json!({"type":"model_change","provider":m.provider,"modelId":m.id}))?;
                    agent.model=m;
                }
                "/session" => say!("{}",serde_json::to_string_pretty(&agent.session.stats(agent.model.context))?),
                "/clear" | "/carry" => {
                    let entries = if cmd == "/carry" {
                        editor.carry(&mut agent, arg)?
                    } else {
                        vec![]
                    };
                    let empty = entries.is_empty();
                    let changed = editor.extension_task(|| {
                        switch_session(&mut agent, dir, &json!({"type":"new_session"}), entries)
                    })?;
                    if changed["cancelled"] != true {
                        editor.view.restore(&agent);
                        if empty {
                            say!("Context cleared.");
                        }
                    }
                }
                "/new" | "/clone" | "/resume" | "/fork" => {
                    let action = match cmd {
                        "/new" => json!({"type":"new_session"}),
                        "/resume" => json!({"type":"switch_session","sessionPath":arg}),
                        "/fork" => json!({"type":"fork","entryId":arg}),
                        _ => json!({"type":"clone"}),
                    };
                    let changed = editor.extension_task(||session_change(&mut agent,dir,&action))?;
                    if let Some(text) = changed["text"].as_str() { editor.set_text(text); }
                }
                "/compact" => {
                    editor.compact(&mut agent, arg)?;
                    say!("Session compacted.");
                }
                "/tree" => agent.session.branch(arg)?,
                "/export" => {
                    let path=if arg.is_empty(){"session.html"}else{arg};
                    agent.session.export(Path::new(path))?;
                    say!("{path}");
                }
                "/name" if arg.trim().is_empty()=>say!("{}",agent.session.name().unwrap_or("(unnamed)")),
                "/name" => agent.session.record(json!({"type":"session_info","name":arg}))?,
                _ if line.starts_with('!') => editor.shell(&mut agent,line)?,
                _ if line.starts_with('/') && agent.extensions.commands.iter().any(|c|Some(c["name"].as_str().unwrap_or(""))==cmd.strip_prefix('/')) && editor.extension_task(||agent.extension_command(line))?=>{},
                _ => {let msg=input(&agent,&[line.to_owned()])?;editor.turn(&mut agent,msg)?;}
            }
            Ok(())
        })();
        if result.is_ok()
            && matches!(
                cmd,
                "/new" | "/clone" | "/resume" | "/import" | "/tree" | "/fork"
            )
        {
            editor.view.restore(&agent);
        }
        if let Err(e) = result {
            if cmd == "/reload"
                || (cmd == "/trust" && !arg.is_empty())
                || cmd == "/import"
                || (cmd == "/extensions" && arg.starts_with("enable "))
                || (cmd == "/mcp" && arg == "reconnect")
            {
                return Err(format!(
                    "{e}. Restart with --no-extensions to recover or disable the engine."
                )
                .into());
            }
            editor.notice(e.to_string());
        }
        if matches!(cmd, "/quit" | "/exit") {
            break;
        }
    }
    editor.extension_task(|| agent.hook("session_shutdown", json!({"reason":"quit"}), false))?;
    Ok(())
}
fn load_context(cwd: &Path, a: &Args, trust: bool) -> Result<Context> {
    let mut ctx = Context::load(cwd, trust, !a.no_context)?;
    if a.no_skills {
        ctx.skills.clear()
    }
    if a.no_templates {
        ctx.template_info.clear();
        ctx.templates.clear()
    }
    for p in &a.skills {
        ctx.add_skill(p)?
    }
    for p in &a.templates {
        ctx.add_template(p)?
    }
    if let Some(custom) = &a.system {
        ctx.custom = Some(custom.clone());
    }
    for s in &a.append {
        ctx.append.push(if Path::new(s).is_file() {
            fs::read_to_string(s)?
        } else {
            s.clone()
        });
    }
    Ok(ctx)
}
fn configured_mcp(cwd: &Path, trust: bool, a: &Args) -> Result<mcp::Servers> {
    if a.no_tools {
        return Ok(Default::default());
    }
    let mut servers = if !a.no_mcp && !a.no_extensions {
        mcp::Servers::open(cwd, trust)?
    } else {
        Default::default()
    };
    servers.configure(a.codemode, |name| {
        selected(name, true, a.tools.as_deref()) && !excluded(name, a)
    });
    Ok(servers)
}
fn reload(agent: &mut Agent, a: &Args) -> Result<()> {
    agent.extensions = Default::default();
    agent.mcp = Default::default();
    agent.context = Default::default();
    agent.tools.clear();
    let trust = project_trust(&agent.cwd, a.trust)?;
    let next = load_context(&agent.cwd, a, trust)?;
    let settings = local_settings(&agent.cwd, trust)?;
    let tools = tool::definitions(&builtin_tools(a, &settings)?)?;
    let mcp = configured_mcp(&agent.cwd, trust, a)?;
    agent.context = next;
    agent.tools = tools;
    agent.mcp = mcp;
    load_extensions(agent, a, trust)
}
fn setting(key: &str, value: Value) -> Result<()> {
    let path = catalog::agent_dir()?.join("settings.json");
    catalog::update_file(&path, |v| {
        v[key] = value;
        Ok(())
    })
}
fn go() -> Result<()> {
    let Some(a) = parse()? else { return Ok(()) };
    let cwd = env::current_dir()?;
    let dir = session::dir(&cwd, a.session_dir.as_deref())?;
    if let Some(f) = &a.export {
        if !f.is_file() {
            return Err("session file not found".into());
        }
        let session = Session::open(&cwd, Some(f.clone()))?;
        let output = a
            .words
            .first()
            .map(PathBuf::from)
            .unwrap_or_else(|| f.with_extension("html"));
        session.export(&output)?;
        println!("{}", output.display());
        return Ok(());
    }
    let mut models = catalog::load()?;
    if let Some(filter) = &a.listing {
        println!("provider  model  context  max-out");
        for m in &models {
            if m.label().to_lowercase().contains(&filter.to_lowercase()) {
                println!("{}  {}  {}  {}", m.provider, m.id, m.context, m.max_tokens);
            }
        }
        return Ok(());
    }
    let mut session = initial_session(&cwd, &dir, &a)?;
    let previous_model = session
        .active()
        .into_iter()
        .rev()
        .find(|e| e["type"] == "model_change")
        .and_then(|e| {
            Some(format!(
                "{}/{}",
                e["provider"].as_str()?,
                e["modelId"].as_str()?
            ))
        });
    let mut model = catalog::choose(
        &models,
        a.model.as_deref().or(previous_model
            .as_deref()
            .filter(|s| models.iter().any(|m| m.label() == *s))),
        a.provider.as_deref(),
    )?;
    if let Some(key) = &a.key {
        model
            .headers
            .retain(|(n, _)| !n.eq_ignore_ascii_case("authorization"));
        model
            .headers
            .push(("Authorization".into(), format!("Bearer {key}")));
    }
    let trust = project_trust(&cwd, a.trust)?;
    let ctx = load_context(&cwd, &a, trust)?;
    if let Some(name) = &a.name {
        session.record(json!({"type":"session_info","name":name}))?;
    }
    let saved_thinking = session
        .active()
        .into_iter()
        .rev()
        .find(|e| e["type"] == "thinking_level_change")
        .and_then(|e| e["thinkingLevel"].as_str())
        .map(str::to_owned);
    let settings = local_settings(&cwd, trust)?;
    let mut agent = Agent::new(model, session, cwd, ctx, &builtin_tools(&a, &settings)?)?;
    if let Some(profile) = models
        .iter_mut()
        .find(|m| m.id == agent.model.id && m.provider == agent.model.provider)
    {
        profile.context = agent.model.context;
    }
    agent.compaction = pi_rust::compaction::Settings::load(&settings);
    let retry = &settings["retry"];
    agent.retry = retry["enabled"].as_bool().unwrap_or(true);
    agent.retries = retry["maxRetries"].as_u64().unwrap_or(3) as usize;
    agent.retry_delay_ms = retry["baseDelayMs"].as_u64().unwrap_or(2000);
    agent.steer_all = settings["steeringMode"] == "all";
    agent.follow_all = settings["followUpMode"] == "all";
    agent.scope = settings["enabledModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if let Some(scope) = &a.model_scope {
        agent.scope = scope.split(',').map(|v| v.trim().to_owned()).collect();
    }
    let requested = a
        .thinking
        .as_deref()
        .or(saved_thinking.as_deref())
        .or(settings["defaultThinkingLevel"].as_str())
        .unwrap_or("medium");
    agent.thinking = agent.model.effective_level(requested)?.into();
    agent.mcp = configured_mcp(&agent.cwd, trust, &a)?;
    load_extensions(&mut agent, &a, trust)?;
    if a.mode == "rpc" {
        return rpc::run(agent, models, dir);
    }
    let terminal =
        io::stdin().is_terminal() && io::stdout().is_terminal() && !a.print && a.mode != "json";
    let mut body = input(&agent, &a.words)?;
    if terminal {
        return interactive(agent, &models, &dir, body, &a);
    }
    agent.hook("session_start", json!({"reason":"startup"}), false)?;
    if !io::stdin().is_terminal() {
        let mut s = String::new();
        io::stdin().read_to_string(&mut s)?;
        if !s.trim().is_empty() {
            body.push(text(s));
        }
    }
    if body.len() == 1
        && body[0]["text"].as_str().is_some_and(|s| s.starts_with('/'))
        && agent.extension_command(body[0]["text"].as_str().unwrap().trim_end())?
    {
        agent.hook("session_shutdown", json!({"reason":"quit"}), false)?;
        return Ok(());
    }
    if body.is_empty() {
        return Err("a prompt is required in print mode".into());
    }
    let json_mode = a.mode == "json";
    if json_mode {
        println!("{}", agent.session.header);
    }
    let last = agent.prompt(body, &Control::default(), &mut |e| {
        if json_mode {
            println!("{e}");
        }
    })?;
    if !json_mode {
        println!("{last}");
    }
    agent.hook("session_shutdown", json!({"reason":"quit"}), false)?;
    Ok(())
}
fn main() -> ExitCode {
    match go() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pi-rust: {e}");
            ExitCode::FAILURE
        }
    }
}
