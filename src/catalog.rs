use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub slug: String,
    pub name: String,
    pub window: u32,
    pub max_window: u32,
    pub max_output: Option<u32>,
    pub efforts: Vec<String>,
    pub supports_summary: bool,
    pub supports_verbosity: bool,
    #[serde(default)]
    pub supports_fast: bool,
    pub vision: bool,
    pub tools: bool,
    pub inferred_window: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub model: String,
    pub context: u32,
    pub effort: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub selected: Selection,
    pub effort: Option<String>,
    pub(crate) priority: bool,
    pub supports_summary: bool,
    pub supports_verbosity: bool,
    pub output: u32,
    pub vision: bool,
}
impl Profile {
    pub fn prompt(&self) -> u32 {
        self.selected.context - self.output
    }
    pub fn describe(&self) -> String {
        let e = match &self.effort {
            Some(w) if w != &self.selected.effort => format!("{} → {w}", self.selected.effort),
            _ => self.selected.effort.clone(),
        };
        format!(
            "{} · {} 上下文 · {} 输入预算 · 思考 {}",
            self.selected.model,
            self.selected.context,
            self.prompt(),
            e
        )
    }
}

pub fn window(raw: &str) -> Result<u32> {
    let s = raw.trim().to_ascii_lowercase();
    let (n, m) = if let Some(v) = s.strip_suffix('k') {
        (v, 1000)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 1_000_000)
    } else {
        (s.as_str(), 1)
    };
    let n = n
        .parse::<u32>()
        .ok()
        .and_then(|v| v.checked_mul(m))
        .context("上下文应为整数，例如 128k、272000 或 1m")?;
    ensure!(n >= 4096, "上下文至少需要 4096 个令牌");
    Ok(n)
}
fn number(v: &Value, key: &str) -> Option<u32> {
    v[key]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&x| x > 0)
}
fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 120
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
pub fn catalog(body: &Value) -> Result<Vec<Model>> {
    let mut result = vec![];
    let mut seen = BTreeSet::new();
    for v in body["models"].as_array().context("模型目录格式错误")? {
        if v["visibility"] != "list" {
            continue;
        }
        let Some(slug) = v["slug"].as_str().filter(|s| valid_slug(s)) else {
            continue;
        };
        if !seen.insert(slug) {
            continue;
        }
        let default = number(v, "context_window");
        let max = number(v, "max_context_window");
        let max_window = max.or(default).unwrap_or(32_000);
        if max_window < 4096 {
            continue;
        }
        let window = default.unwrap_or(max_window).clamp(4096, max_window);
        let efforts = v["supported_reasoning_levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["effort"].as_str().or_else(|| r.as_str()))
            // Persistent and Ultra are Codex agent execution modes. Neither
            // is a reasoning effort accepted by a Copilot session.
            .filter(|e| valid_slug(e) && !matches!(*e, "persistent" | "ultra" | "disabled"))
            .map(str::to_owned)
            .collect();
        let vision = v["input_modalities"]
            .as_array()
            .is_some_and(|m| m.iter().any(|k| k == "image"));
        result.push(Model {
            slug: slug.to_owned(),
            name: v["display_name"]
                .as_str()
                .unwrap_or(slug)
                .chars()
                .filter(|c| !c.is_control())
                .take(100)
                .collect(),
            window,
            max_window,
            max_output: number(v, "max_output_tokens"),
            efforts,
            // Codex ModelInfo defaults this flag to true when omitted.
            supports_summary: v["supports_reasoning_summary_parameter"] != false,
            supports_verbosity: v["support_verbosity"] == true,
            supports_fast: ["service_tiers", "additional_speed_tiers"]
                .iter()
                .any(|field| {
                    v[*field].as_array().is_some_and(|tiers| {
                        tiers.iter().any(|tier| {
                            matches!(
                                tier.as_str().or_else(|| tier["id"].as_str()),
                                Some("priority" | "fast")
                            )
                        })
                    })
                }),
            vision,
            tools: v["supports_tool_calls"] != false && v["supports_function_calling"] != false,
            inferred_window: default.is_none() && max.is_none(),
        });
    }
    ensure!(
        !result.is_empty(),
        "当前账号没有可显示的 ChatGPT 订阅模型。请检查工作区与套餐授权"
    );
    Ok(result)
}

impl Model {
    fn resolve(&self, effort: &str) -> Result<Option<String>> {
        if effort == "auto" {
            return Ok(None);
        }
        ensure!(
            self.efforts.iter().any(|e| e == effort),
            "{} 不支持此思考强度。可选 auto {}",
            self.slug,
            self.efforts.join(" ")
        );
        Ok(Some(effort.to_owned()))
    }
    pub fn profile(&self, requested: &str, effort: &str) -> Result<Profile> {
        let n = match requested {
            "auto" => self.window,
            "max" => self.max_window,
            x => window(x)?,
        };
        ensure!(
            n <= self.max_window,
            "{} 的目录上限为 {}，请求为 {n}",
            self.slug,
            self.max_window
        );
        ensure!(self.tools, "此模型不支持 Copilot 工具");
        let output = (n / 4).min(16384).min(self.max_output.unwrap_or(u32::MAX));
        Ok(Profile {
            selected: Selection {
                model: self.slug.clone(),
                context: n,
                effort: effort.to_owned(),
            },
            effort: self.resolve(effort)?,
            priority: false,
            supports_summary: self.supports_summary,
            supports_verbosity: self.supports_verbosity,
            output,
            vision: self.vision,
        })
    }
    pub fn windows(&self) -> BTreeSet<u32> {
        // Use the two windows advertised by this subscription. Long lists
        // clip the largest option in the native VS Code segmented control.
        BTreeSet::from([self.window, self.max_window])
    }
}
pub fn find<'a>(models: &'a [Model], id: &str) -> Result<&'a Model> {
    if let Some(m) = models.iter().find(|m| m.slug == id) {
        return Ok(m);
    }
    bail!("{} 不在当前账号可用模型列表中，请使用 models 查看", id)
}
