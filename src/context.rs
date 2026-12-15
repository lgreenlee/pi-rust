//! Render Pi's tool loadout, project context, and Markdown resources.
use crate::{catalog, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Default)]
pub struct Context {
    pub custom: Option<String>,
    pub append: Vec<String>,
    pub files: Vec<(PathBuf, String)>,
    pub skills: Vec<(String, PathBuf, String)>,
    pub templates: Vec<(String, String)>,
    pub template_info: Vec<Value>,
}
fn markdown(dir: &Path, kind: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(files) = fs::read_dir(dir) {
        for f in files.flatten() {
            let p = f.path();
            if kind == "skills" && p.is_dir() && p.join("SKILL.md").is_file() {
                out.push(p.join("SKILL.md"))
            } else if p.is_file() && p.extension().is_some_and(|e| e == "md") {
                out.push(p)
            }
        }
    }
    out.sort();
    out
}
fn frontmatter(text: &str, key: &str) -> Option<String> {
    let rest = text.strip_prefix("---\n")?;
    rest.split_once("\n---")?.0.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k == key).then(|| v.trim().trim_matches(['\'', '"']).to_string())
    })
}
impl Context {
    pub fn load(cwd: &Path, project: bool, read_context: bool) -> Result<Self> {
        let agent = catalog::agent_dir()?;
        let mut ctx = Self::default();
        let mut roots = vec![agent.clone()];
        if project {
            let mut ancestors: Vec<_> = cwd.ancestors().collect();
            ancestors.reverse();
            for a in ancestors {
                if read_context {
                    ctx.instructions(a)?;
                }
            }
            roots.push(cwd.join(".pi"));
        }
        if read_context {
            for f in ["AGENTS.md", "CLAUDE.md"] {
                let p = agent.join(f);
                if p.is_file() {
                    ctx.files.insert(0, (p.clone(), fs::read_to_string(p)?));
                    break;
                }
            }
        }
        for root in roots {
            for (p, append) in [
                (root.join("SYSTEM.md"), false),
                (root.join("APPEND_SYSTEM.md"), true),
            ] {
                if p.is_file() {
                    let t = fs::read_to_string(p)?;
                    if append {
                        ctx.append.push(t)
                    } else {
                        ctx.custom = Some(t)
                    }
                }
            }
            for path in markdown(&root.join("skills"), "skills") {
                ctx.add_skill(&path)?;
            }
            for path in markdown(&root.join("prompts"), "prompts") {
                ctx.add_template(&path)?;
            }
        }
        Ok(ctx)
    }
    fn instructions(&mut self, dir: &Path) -> Result<()> {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let p = dir.join(name);
            if p.is_file() {
                self.files.push((p.clone(), fs::read_to_string(p)?));
                break;
            }
        }
        Ok(())
    }
    pub fn add_skill(&mut self, p: &Path) -> Result<()> {
        let path = if p.is_dir() {
            p.join("SKILL.md")
        } else {
            p.into()
        };
        let src = fs::read_to_string(&path)?;
        let name = frontmatter(&src, "name")
            .or_else(|| path.parent()?.file_name()?.to_str().map(String::from))
            .ok_or("skill has no name")?;
        self.skills.push((
            name,
            path,
            frontmatter(&src, "description").unwrap_or_default(),
        ));
        Ok(())
    }
    pub fn add_template(&mut self, p: &Path) -> Result<()> {
        let t = fs::read_to_string(p)?;
        let body = t
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .map(|(_, b)| b)
            .unwrap_or(&t);
        self.template_info.push(json!({"name":p.file_stem().and_then(|v|v.to_str()),"description":frontmatter(&t,"description").unwrap_or_else(||body.lines().next().unwrap_or("").to_owned()),"source":"prompt","sourceInfo":{"path":p,"source":"local","origin":"top-level"}}));
        self.templates.push((
            p.file_stem()
                .and_then(|v| v.to_str())
                .ok_or("invalid template path")?
                .into(),
            body.into(),
        ));
        Ok(())
    }
    pub fn expand(&self, input: &str) -> Result<String> {
        if let Some(cmd) = input.strip_prefix('/') {
            let (name, args) = cmd.split_once(' ').unwrap_or((cmd, ""));
            if let Some(skill) = name
                .strip_prefix("skill:")
                .and_then(|n| self.skills.iter().find(|s| s.0 == n))
            {
                return Ok(format!("{}\n\n{}", fs::read_to_string(&skill.1)?, args));
            }
            if let Some((_, t)) = self.templates.iter().rev().find(|(n, _)| n == name) {
                let mut result = t.replace("$ARGUMENTS", args).replace("$@", args);
                for (i, arg) in args
                    .split_whitespace()
                    .enumerate()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    result = result.replace(&format!("${}", i + 1), arg);
                }
                return Ok(result);
            }
        }
        Ok(input.to_string())
    }
    pub fn render(&self, cwd: &Path, tools: &[Value]) -> String {
        let spec: Value = serde_json::from_str(include_str!("../data/prompt.json")).unwrap();
        let names: Vec<_> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        let mut sections = vec![self
            .custom
            .clone()
            .unwrap_or_else(|| spec["preamble"].as_str().unwrap().into())];
        if self.custom.is_none() {
            let mut lines = names
                .iter()
                .filter_map(|n| spec["snippets"][n].as_str().map(|t| format!("- {n}: {t}")))
                .collect::<Vec<_>>();
            if lines.is_empty() {
                lines.push("(none)".into());
            }
            sections.push(format!(
                "<tools>\n{}\n\nAdditional tools may be available.\n</tools>",
                lines.join("\n")
            ));
            let mut rules = vec![];
            let mut add = |v: &Value| {
                if let Some(t) = v.as_str() {
                    rules.push(format!("- {t}"));
                } else if let Some(list) = v.as_array() {
                    for t in list.iter().filter_map(Value::as_str) {
                        rules.push(format!("- {t}"));
                    }
                }
            };
            if names.contains(&"bash")
                && !names.iter().any(|n| matches!(*n, "find" | "grep" | "ls"))
            {
                add(&spec["guidelines"]["bash-list"]);
            }
            for n in &names {
                add(&spec["guidelines"][n]);
            }
            add(&spec["guidelines"]["always"]);
            sections.push(format!("<rules>\n{}\n</rules>", rules.join("\n")));
        }
        sections.extend(self.append.iter().cloned());
        if !self.files.is_empty() {
            let blocks = self
                .files
                .iter()
                .map(|(p, t)| {
                    format!(
                        "<project_instructions path=\"{}\">\n{t}\n</project_instructions>",
                        p.display()
                    )
                })
                .collect::<Vec<_>>();
            sections.push(format!(
                "Project-specific instructions and guidelines:\n\n{}",
                blocks.join("\n\n")
            ));
        }
        if !self.skills.is_empty() {
            let entries=self.skills.iter().map(|(n,p,d)|format!("<skill><name>{n}</name><description>{d}</description><location>{}</location></skill>",p.display())).collect::<Vec<_>>();
            sections.push(format!(
                "<available_skills>\n{}\n</available_skills>",
                entries.join("\n")
            ));
        }
        sections.push(format!("<cwd>\n{}\n</cwd>", cwd.display()));
        sections.join("\n\n")
    }
}
pub fn text(s: impl Into<String>) -> Value {
    json!({"type":"text","text":s.into()})
}
