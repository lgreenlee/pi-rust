//! Locally configured Pi models and on-demand OpenAI-compatible discovery.
use crate::{endpoint::Endpoint, Result};
use serde_json::{json, Value};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub struct Model {
    pub provider: String,
    pub id: String,
    pub api: String,
    pub endpoint: Endpoint,
    pub context: u64,
    pub max_tokens: u64,
    pub reasoning: bool,
    pub image: bool,
    pub headers: Vec<(String, String)>,
    pub config: Value,
}
impl Model {
    pub fn public(&self) -> Value {
        json!({"id":self.id,"name":self.config["name"].as_str().unwrap_or(&self.id),
        "provider":self.provider,"api":self.api,"baseUrl":self.endpoint.url(),"contextWindow":self.context,
        "maxTokens":self.max_tokens,"reasoning":self.reasoning,"input":if self.image{vec!["text","image"]}else{vec!["text"]}})
    }
    /// A local server may serve a smaller window than the model profile allows.
    /// Keep the current window if the selected endpoint supplies no usable limit.
    pub fn refresh_context_window(&mut self, cancel: &crate::http::Cancel) {
        let mut reply = Vec::new();
        if self
            .endpoint
            .exchange("models", "GET", None, &self.headers, cancel, &mut reply)
            .is_err()
        {
            return;
        }
        let Ok(list) = serde_json::from_slice::<Value>(&reply) else {
            return;
        };
        let advertised = list["data"].as_array().and_then(|models| {
            models
                .iter()
                .find(|model| model["id"] == self.id)
                .and_then(|model| model["max_model_len"].as_u64())
                .filter(|limit| *limit > 0)
        });
        if let Some(limit) = advertised {
            self.context = self.config["contextWindow"]
                .as_u64()
                .unwrap_or(limit)
                .min(limit);
        }
    }
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}
pub fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is unset".into())
}
pub fn agent_dir() -> Result<PathBuf> {
    Ok(match env::var_os("PI_CODING_AGENT_DIR") {
        Some(dir) => dir.into(),
        None => home()?.join(".pi/agent"),
    })
}
pub fn read_json(path: &Path) -> Result<Value> {
    match fs::read(path) {
        Ok(data) => {
            serde_json::from_slice(&data).map_err(|e| format!("{}: {e}", path.display()).into())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.into()),
    }
}
fn secret(s: &str) -> Option<String> {
    if let Some(key) = s.strip_prefix('$') {
        env::var(key).ok()
    } else if s.starts_with('!') {
        None
    } else {
        Some(s.to_string())
    }
}
pub fn load() -> Result<Vec<Model>> {
    let config = read_json(&agent_dir()?.join("models.json"))?;
    let credentials = read_json(&agent_dir()?.join("auth.json"))?;
    let mut profiles = config["providers"].as_object().cloned().unwrap_or_default();
    let explicit = env::var("PI_RUST_BASE_URL").ok();
    if explicit.is_some()
        || !profiles.values().any(|p| {
            p["baseUrl"]
                .as_str()
                .is_some_and(|s| Endpoint::parse(s).is_ok())
        })
    {
        let endpoint = Endpoint::parse(explicit.as_deref().unwrap_or("http://127.0.0.1:8080/v1"))?;
        let mut buf = vec![];
        match endpoint.request("models", None, &mut buf) {
            Ok(()) => {
                let v: Value = serde_json::from_slice(&buf)?;
                let models = v["data"]
                    .as_array()
                    .ok_or("invalid /models response")?
                    .iter()
                    .map(|m| json!({"id":m["id"],"contextWindow":m["max_model_len"]}))
                    .collect::<Vec<_>>();
                profiles.insert(
                    "local".into(),
                    json!({"baseUrl":endpoint.url(),"models":models}),
                );
            }
            Err(e) if explicit.is_some() => return Err(e.into()),
            Err(_) => {}
        }
    }
    let mut out = vec![];
    for (provider, p) in profiles {
        let Some(base) = p["baseUrl"].as_str() else {
            continue;
        };
        for m in p["models"].as_array().into_iter().flatten() {
            let (Some(id), Ok(endpoint)) = (
                m["id"].as_str(),
                Endpoint::parse(m["baseUrl"].as_str().unwrap_or(base)),
            ) else {
                continue;
            };
            let api = m["api"]
                .as_str()
                .or(p["api"].as_str())
                .unwrap_or("openai-completions");
            if !matches!(api, "openai-completions" | "openai-responses") {
                continue;
            }
            let mut headers = vec![];
            if let Some(key) = credentials[&provider]["key"]
                .as_str()
                .filter(|_| credentials[&provider]["type"] == "api_key")
                .or(p["apiKey"].as_str())
                .and_then(secret)
            {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            }
            for map in [&p["headers"], &m["headers"]] {
                for (k, v) in map.as_object().into_iter().flatten() {
                    if let Some(s) = v.as_str().and_then(secret) {
                        headers.retain(|(key, _): &(String, String)| !key.eq_ignore_ascii_case(k));
                        headers.push((k.clone(), s));
                    }
                }
            }
            out.push(Model {
                provider: provider.clone(),
                id: id.into(),
                api: api.into(),
                endpoint,
                headers,
                context: m["contextWindow"].as_u64().unwrap_or(128000),
                max_tokens: m["maxTokens"].as_u64().unwrap_or(16384),
                reasoning: m["reasoning"].as_bool().unwrap_or(false),
                image: m["input"]
                    .as_array()
                    .is_some_and(|x| x.iter().any(|i| i == "image")),
                config: m.clone(),
            });
        }
    }
    Ok(out)
}
pub fn choose(models: &[Model], pattern: Option<&str>, provider: Option<&str>) -> Result<Model> {
    let settings = read_json(&agent_dir()?.join("settings.json"))?;
    if pattern.is_none() && provider.is_none() {
        if let Some(m) = models
            .iter()
            .find(|m| settings["defaultModel"] == m.id && settings["defaultProvider"] == m.provider)
        {
            return Ok(m.clone());
        }
    }
    let matching: Vec<_> = models
        .iter()
        .filter(|m| {
            provider.is_none_or(|p| p == m.provider)
                && pattern.is_none_or(|p| p == m.id || p == m.label())
        })
        .collect();
    if matching.len() > 1 && pattern.is_some() {
        return Err("ambiguous model; use provider/model".into());
    }
    matching
        .first()
        .map(|m| (*m).clone())
        .ok_or_else(|| "local model unavailable; use --list-models or set PI_RUST_BASE_URL".into())
}

impl Model {
    pub fn effective_level(&self, level: &str) -> Result<&'static str> {
        let possible = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
        let i = possible
            .iter()
            .position(|s| *s == level)
            .ok_or("unknown thinking level")?;
        let levels = self.levels();
        possible[i..]
            .iter()
            .chain(possible[..i].iter().rev())
            .copied()
            .find(|v| levels.contains(v))
            .ok_or_else(|| "model has no thinking levels".into())
    }
    pub fn levels(&self) -> Vec<&'static str> {
        if !self.reasoning {
            return vec!["off"];
        }
        ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .filter(|k| {
                let m = self.config["thinkingLevelMap"].get(k);
                !m.is_some_and(|v| v.is_null()) && (!matches!(*k, "xhigh" | "max") || m.is_some())
            })
            .collect()
    }
}

/// Serialize concurrent settings updates through a stable companion lock.
pub fn update_file(path: &Path, update: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().ok_or("settings path has no parent")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("pi-rust.lock"))?;
    lock.lock()?;
    let mut current = read_json(path)?;
    if current.is_null() {
        current = json!({})
    }
    if !current.is_object() {
        return Err("expected settings object".into());
    }
    update(&mut current)?;
    crate::tool::save(path, &serde_json::to_vec_pretty(&current)?)
}
