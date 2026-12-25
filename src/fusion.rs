//! Experimental native Fusion in the ChatGPT catalog. GitHub selects and
//! validates the plan. Only Runtime events can admit a matching GPT request.
//! No router response edits, rating callbacks, or inference fallback.
use crate::{
    catalog::{Model, Profile},
    events::{Event, Events},
    history::History,
    wire::digest,
};
use anyhow::{Context, Result, ensure};
use copilot_sdk::FusionTier;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio::sync::watch;
#[cfg(test)]
mod tests;

const HIGH: &str = "@fusion-high";
const MAX: &str = "@fusion-max";

pub(crate) fn tier(id: &str) -> Option<FusionTier> {
    match id {
        HIGH => Some(FusionTier::High),
        MAX => Some(FusionTier::Max),
        _ => None,
    }
}

/// Only offer tiers enabled by this signed-in Runtime. Keep the default GPT
/// selection first and use a conservative context across eligible models.
pub(crate) fn advertise(models: &mut Vec<Model>, auto: &Value) {
    let mut supported = models.iter().filter(|m| eligible(m));
    let Some(base) = supported.next() else { return };
    let mut aggregate = base.clone();
    for m in supported {
        aggregate.window = aggregate.window.min(m.window);
        aggregate.max_window = aggregate.max_window.min(m.max_window);
        aggregate.inferred_window |= m.inferred_window;
        aggregate.max_output = aggregate.max_output.into_iter().chain(m.max_output).min();
    }
    for (key, name) in [(HIGH, "High"), (MAX, "Max")] {
        if !auto["tiers"].as_array().is_some_and(|tiers| {
            tiers.iter().any(|t| {
                t["fusionTier"] == name.to_ascii_lowercase() && t["status"]["enabled"] == true
            })
        }) {
            continue;
        }
        models.push(Model {
            slug: key.to_owned(),
            name: format!("Fusion {name}（实验 · GitHub 路由）"),
            vision: false,
            efforts: Vec::new(),
            supports_summary: false,
            ..aggregate.clone()
        });
    }
}

/// Admit only the current question, prior user questions and receipts for
/// our own recovery notices from the same SDK session.
pub(crate) struct SessionRoute {
    mode: &'static str,
    prompt: String,
    history: HashSet<String>,
    context: u32,
    models: HashMap<String, Model>,
    events: Events,
    state: watch::Sender<Progress>,
    resume: Option<Recovery>,
}

/// Kept in memory for this call only. The draft is *never* added to a router
/// request. Runtime must supply it again in the successor model's own input.
pub(crate) struct Recovery {
    pub notice: String,
    prior: String,
    original: String,
    draft: String,
}

#[derive(Default)]
struct Progress {
    requested: bool,
    routed: bool,
    id: Option<String>,
    pattern: String,
    primary: String,
    roles: HashMap<String, HashSet<String>>,
    active: HashMap<String, (String, String)>,
    seen: HashSet<String>,
    admitted: HashSet<String>,
    completed: HashSet<(String, String)>,
    accepted: Option<bool>,
    final_model: Option<String>,
    stopped: Option<String>,
    unavailable: Option<String>,
    draft: Option<String>,
    repair_ack: bool,
}

/// Only expose catalog IDs or a short, validated model name in status text.
fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}
fn eligible(model: &Model) -> bool {
    model.tools && model.slug.starts_with("gpt-") && valid_id(&model.slug)
}
fn model_id(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| valid_id(s))
}

fn phase_title(role: &str) -> &'static str {
    match role {
        "single" => "生成",
        "primary" | "draft" => "起草",
        "judge" => "审查",
        "critic" => "并行审查",
        "repair" => "修复",
        "revision" => "修订",
        _ => "执行",
    }
}

pub(crate) struct Phase {
    pub profile: Profile,
    pub review: bool,
    pub label: String,
}

impl SessionRoute {
    pub fn new(
        p: &Profile,
        models: &[Model],
        visible: &str,
        history: &History,
        events: Events,
        resume: Option<Recovery>,
    ) -> Result<Self> {
        let mode = match p.selected.model.as_str() {
            HIGH => "hydrafusion",
            MAX => "hydrafusion-max",
            _ => anyhow::bail!("Fusion 档位无效"),
        };
        let models: HashMap<_, _> = models
            .iter()
            .filter(|m| eligible(m))
            .map(|m| (m.slug.clone(), m.clone()))
            .collect();
        ensure!(!models.is_empty(), "ChatGPT 没有可供 Fusion 使用的模型");
        let mut prior_prompts = history
            .visible
            .iter()
            .map(|v| digest(&v.prompt))
            .collect::<HashSet<_>>();
        if history.native_session.is_some()
            && history.branch.as_deref() == Some(&format!("chatgpt/{}", p.selected.model))
        {
            prior_prompts.extend(history.fusion_notices.iter().cloned());
        }
        if let Some(prior) = &resume {
            prior_prompts.insert(digest(&prior.original));
        }
        Ok(Self {
            mode,
            prompt: digest(visible),
            history: prior_prompts,
            context: p.selected.context,
            models,
            events,
            resume,
            state: watch::channel(Progress::default()).0,
        })
    }
    pub fn begin(&self, v: &Value) -> Result<()> {
        let valid = v.as_object().is_some_and(|m| {
            m.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "prompt"
                        | "fusion_mode"
                        | "plan_version"
                        | "previous_user_messages"
                        | "previous_turn"
                )
            })
        }) && v["fusion_mode"] == self.mode
            && v["plan_version"] == "2"
            && v["prompt"]
                .as_str()
                .is_some_and(|s| digest(s) == self.prompt)
            && (v.get("previous_user_messages").is_none()
                || v["previous_user_messages"].as_array().is_some_and(|rows| {
                    rows.iter().all(|s| {
                        s.as_str()
                            .is_some_and(|s| self.history.contains(&digest(s)))
                    })
                }))
            && (v.get("previous_turn").is_none()
                || v["previous_turn"].as_object().is_some_and(|o| {
                    let Some(m) = model_id(&v["previous_turn"]["model_id"])
                        .and_then(|id| self.models.get(id))
                    else {
                        return false;
                    };
                    o.keys()
                        .all(|k| matches!(k.as_str(), "model_id" | "reasoning_effort"))
                        && o.get("reasoning_effort")
                            .is_none_or(|e| m.efforts.iter().any(|x| e == x))
                }));
        ensure!(valid, "Fusion 路由消息与可见对话不一致，未发送");
        let mut ok = false;
        self.state.send_modify(|s| {
            if !s.requested && s.stopped.is_none() && s.id.is_none() {
                s.requested = true;
                ok = true;
            }
        });
        ensure!(ok, "本轮已请求 Fusion，已阻止重复路由");
        self.activity("正在请求 GitHub Fusion 分配模型".into());
        Ok(())
    }
    pub fn acknowledge(&self, status: u16) {
        self.state.send_modify(|s| {
            if status == 200 && s.requested {
                s.routed = true
            } else {
                s.stopped = Some(format!("GitHub Fusion 路由失败（HTTP {status}）"))
            }
        });
    }
    fn activity(&self, line: String) {
        let _ = self.events.send(Event::Activity(line));
    }
    pub fn observe(&self, kind: &str, v: &Value) {
        if !kind.contains("fusion") {
            return;
        }
        self.state.send_modify(|s| {
            if s.stopped.is_some() {
                return;
            }
            if kind == "session.fusion_resolved"
                && self
                    .resume
                    .as_ref()
                    .is_some_and(|r| v["fusionId"] == r.prior)
            {
                s.stopped = Some("Fusion 重排沿用了失败的方案，已停止".into());
                return;
            }
            match s.observe(kind, v) {
                Ok(Some(line)) => self.activity(line),
                Ok(None) => (),
                Err(e) => s.stopped = Some(e.to_string()),
            }
        });
    }
    pub fn finish(&self, requests: usize) -> Result<()> {
        let s = self.state.borrow();
        if let Some(error) = &s.stopped {
            anyhow::bail!("{error}")
        }
        if let Some(id) = &s.unavailable {
            anyhow::bail!("Fusion 请求的 {id} 无法通过当前订阅执行，未调用其他模型")
        }
        ensure!(
            s.final_model.is_some() && s.seen.len() == requests && requests > 0,
            "Fusion 未确认整轮成功，未将中间结果当作最终回答"
        );
        Ok(())
    }
    /// Provided only after a native completion event identified the author.
    pub fn successor(&self) -> Option<(String, String)> {
        self.resume.as_ref()?;
        let state = self.state.borrow();
        let model = state.final_model.as_deref()?;
        let pattern = &state.pattern;
        Some((
            self.prompt.clone(),
            format!(
                "*GitHub Fusion 已重新编排并完成任务 · {pattern} · ChatGPT 订阅 `{model}`*\n\n"
            ),
        ))
    }
    pub fn verify_result(&self) -> Result<()> {
        let n = self.state.borrow().seen.len();
        self.finish(n)
    }
    pub fn unavailable(&self, v: &Value) -> Option<copilot_sdk::CopilotHttpResponse> {
        let id = model_id(&v["model"])?;
        if self.models.contains_key(id) {
            return None;
        }
        self.state.send_modify(|s| {
            if s.unavailable.is_some() {
                s.repair_ack = false;
                s.stopped = Some("Fusion 重复请求不可用模型，已停止".into());
            }
            s.unavailable = Some(id.to_owned());
        });
        let mut headers = http::HeaderMap::new();
        headers.insert("x-should-retry", http::HeaderValue::from_static("false"));
        headers.insert(
            "content-type",
            http::HeaderValue::from_static("application/json"),
        );
        let body = serde_json::json!({"error":{"code":"local_model_unavailable","param":"model",
            "message":format!("{id} is unavailable.")}})
        .to_string();
        Some(copilot_sdk::CopilotHttpResponse::new(
            400,
            None,
            headers,
            Box::pin(futures::stream::once(async move {
                Ok(bytes::Bytes::from(body))
            })),
        ))
    }
    pub fn recovery(&self, original: &str) -> Option<Recovery> {
        let s = self.state.borrow();
        if self.resume.is_some()
            || !s.repair_ack
            || s.final_model.is_some()
            || s.accepted != Some(false)
            || digest(original) != self.prompt
        {
            return None;
        }
        let blocked = s.unavailable.as_deref()?;
        let mut ids = self.models.keys().map(String::as_str).collect::<Vec<_>>();
        ids.sort_unstable();
        let choices = ids.join(", ");
        let notice = format!(
            "{blocked} is unavailable. Available alternatives: {choices}. Choose an available replacement and finish the original task. The draft did not pass review. Check it against all original requirements, correct it and return the completed answer in the user's language."
        );
        Some(Recovery {
            notice,
            prior: s.id.clone()?,
            original: original.to_owned(),
            draft: s.draft.clone()?,
        })
    }
    pub async fn claim(&self, raw: &Value, invocation: &str) -> Result<Phase> {
        let model = model_id(&raw["model"]).context("Fusion 未提供模型标识")?;
        let entry = self
            .models
            .get(model)
            .with_context(|| format!("Fusion 请求了当前订阅不可用的 {model}，本轮失败"))?;
        let effort = match raw["reasoning"].get("effort") {
            None | Some(Value::Null) => "auto",
            Some(v) => v.as_str().context("Fusion 的思考档位无效")?,
        };
        let mut profile = entry.profile(&self.context.to_string(), effort)?;
        profile.vision = false;
        let key = format!(
            "{invocation}/{}",
            digest(serde_json::to_vec(&raw["input"])?)
        );
        if let Some(r) = &self.resume
            && self.state.borrow().seen.is_empty()
        {
            ensure!(
                [&r.original, &r.draft, &r.notice]
                    .into_iter()
                    .all(|s| includes(&raw["input"], s)),
                "重排后的请求未带齐原题、初稿和接续指令，未向订阅发送"
            );
        }
        // The SDK delivers events and HTTP callbacks on independent channels.
        let mut rx = self.state.subscribe();
        let role = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let mut result = Ok(None);
                self.state.send_if_modified(|s| {
                    result = s.claim(model, &key);
                    false
                });
                if let Some(role) = result? {
                    return Ok::<_, anyhow::Error>(role);
                }
                rx.changed().await?;
            }
        })
        .await
        .context("未收到匹配的 Fusion 阶段，已停止")??;
        let review = matches!(role.as_str(), "judge" | "critic");
        let route = if self.resume.is_some() {
            "Fusion 重排"
        } else {
            "Fusion"
        };
        let label = format!("{route} · {} · {model}", phase_title(&role));
        Ok(Phase {
            profile,
            review,
            label,
        })
    }
}

impl Progress {
    fn add(&mut self, role: &str, id: &Value) -> Result<()> {
        let name = model_id(id).context("Fusion 方案缺少模型标识")?;
        self.roles
            .entry(role.to_owned())
            .or_default()
            .insert(name.into());
        Ok(())
    }
    fn observe(&mut self, kind: &str, v: &Value) -> Result<Option<String>> {
        let id = v["fusionId"].as_str().filter(|s| !s.is_empty());
        match kind {
            "session.fusion_route_failed" => {
                anyhow::bail!("GitHub Fusion 路由失败，已拦截普通模型回退")
            }
            "session.fusion_resolved" => {
                ensure!(
                    self.routed && self.id.is_none() && v["routeSource"] == "capi_plan",
                    "未确认 GitHub 原生 Fusion 方案"
                );
                self.id = Some(id.context("缺少 Fusion 标识")?.to_owned());
                self.primary = model_id(&v["primaryModel"])
                    .context("Fusion 方案缺少主模型")?
                    .into();
                self.pattern = v["pattern"].as_str().unwrap_or_default().to_owned();
                match self.pattern.as_str() {
                    "single" => {
                        self.add("single", &v["primaryModel"])?;
                        self.active
                            .insert("single".into(), ("single".into(), self.primary.clone()));
                    }
                    "cascade" => {
                        self.add("primary", &v["primaryModel"])?;
                        self.add("judge", &v["judgeModel"])?;
                        if !v["repairModel"].is_null() {
                            self.add("repair", &v["repairModel"])?;
                        }
                    }
                    "critique" => {
                        self.add("draft", &v["primaryModel"])?;
                        self.add("revision", &v["primaryModel"])?;
                        for critic in v["critics"].as_array().context("Fusion 未指定审查模型")?
                        {
                            self.add("critic", &critic["model"])?;
                        }
                        ensure!(self.roles.contains_key("critic"), "Fusion 审查名单为空");
                    }
                    _ => anyhow::bail!("未知的 Fusion 编排方式"),
                }
                return Ok(Some(format!(
                    "Fusion · {} · {}",
                    self.pattern, self.primary
                )));
            }
            _ if id.is_none() || self.id.as_deref() != id => return Ok(None),
            "assistant.fusion_phase_started" => {
                let role = v["phaseKind"].as_str().unwrap_or_default();
                let model = model_id(&v["model"]).context("Fusion 阶段缺少模型")?;
                ensure!(
                    self.roles.get(role).is_some_and(|r| r.contains(model)),
                    "Fusion 阶段和方案不符"
                );
                match role {
                    "judge" => ensure!(self.done("primary", &self.primary), "Fusion 初稿未完成"),
                    "repair" => ensure!(self.accepted == Some(false), "未确认 Fusion 要求修复"),
                    "critic" => ensure!(self.done("draft", &self.primary), "Fusion 初稿未完成"),
                    "revision" => ensure!(self.reviewed(), "Fusion 审查未完成"),
                    _ => (),
                }
                let phase = v["phaseId"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .context("缺少 Fusion 阶段标识")?;
                ensure!(
                    !self.active.contains_key(phase) && !self.done(role, model),
                    "重复的 Fusion 阶段"
                );
                self.active
                    .insert(phase.to_string(), (role.into(), model.into()));
                return Ok(Some(format!("Fusion · {} · {model}", phase_title(role))));
            }
            "assistant.fusion_phase_failed" => {
                if let Some(id) = self.unavailable.as_ref()
                    && let Some(phase) = v["phaseId"].as_str()
                    && self
                        .active
                        .get(phase)
                        .is_some_and(|(role, m)| role == "repair" && m == id)
                    && v["model"] == *id
                    && v["phaseKind"] == "repair"
                    && v["errorMessage"].as_str().is_some_and(|e| {
                        e.contains(&format!("{id} is unavailable."))
                            || (e.contains(id) && e.contains("local_model_unavailable"))
                    })
                {
                    self.repair_ack = true;
                    anyhow::bail!("Fusion 需要的修复模型 {id} 不可用")
                }
                anyhow::bail!(
                    "Fusion 的{}阶段失败",
                    phase_title(v["phaseKind"].as_str().unwrap_or_default())
                )
            }
            "assistant.fusion_phase_completed" => {
                let phase = v["phaseId"].as_str().context("缺少阶段标识")?;
                let (role, model) = self
                    .active
                    .remove(phase)
                    .context("未匹配到正在执行的 Fusion 阶段")?;
                ensure!(
                    v["model"] == model
                        && v["phaseKind"] == role
                        && v["status"] == "succeeded"
                        && self.admitted.contains(phase),
                    "未确认 Fusion 阶段成功"
                );
                if role == "judge" {
                    self.accepted = Some(match v["verdict"].as_str() {
                        Some("accept") => true,
                        Some("reject") => false,
                        _ => anyhow::bail!("Fusion 审查结论无效"),
                    });
                }
                if role == "primary" {
                    self.draft = v["content"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                self.completed.insert((role, model));
            }
            "session.fusion_completed" => {
                let last = model_id(&v["finalSourceModel"]).context("Fusion 缺少最终来源模型")?;
                let confirmed = match self.pattern.as_str() {
                    "single" => self.admitted.contains("single") && last == self.primary,
                    "cascade" => {
                        self.done("primary", &self.primary)
                            && match self.accepted {
                                Some(true) => last == self.primary,
                                Some(false) => self.done("repair", last),
                                None => false,
                            }
                    }
                    "critique" => {
                        self.reviewed() && self.done("revision", last) && last == self.primary
                    }
                    _ => false,
                };
                ensure!(
                    self.final_model.is_none()
                        && confirmed
                        && self.unavailable.is_none()
                        && v["outcome"] == "completed"
                        && v["degradedReason"].is_null()
                        && v["requestCount"].as_u64() == Some(self.seen.len() as u64)
                        && (v["pattern"].is_null() || v["pattern"] == self.pattern)
                        && (self.pattern == "single" || self.active.is_empty()),
                    "Fusion 未按原生方案完整完成，已拒绝降级结果"
                );
                self.final_model = Some(last.to_owned());
                return Ok(Some(format!(
                    "Fusion · {} · {last} · {} 次请求",
                    self.pattern,
                    self.seen.len()
                )));
            }
            _ => (),
        }
        Ok(None)
    }
    fn done(&self, role: &str, model: &str) -> bool {
        self.completed.iter().any(|(r, m)| r == role && m == model)
    }
    fn reviewed(&self) -> bool {
        self.roles
            .get("critic")
            .is_some_and(|names| !names.is_empty() && names.iter().all(|m| self.done("critic", m)))
    }
    fn claim(&mut self, model: &str, key: &str) -> Result<Option<String>> {
        if let Some(err) = &self.stopped {
            anyhow::bail!("{err}")
        }
        ensure!(
            self.unavailable.is_none(),
            "已阻止不可用阶段后的普通模型回退"
        );
        ensure!(
            self.final_model.is_none() && !self.seen.contains(key),
            "已拦截重复的 Fusion 推理"
        );
        let Some((phase, (role, _))) = self.active.iter().find(|(_, (_, m))| m == model) else {
            return Ok(None);
        };
        if matches!(role.as_str(), "judge" | "critic") {
            ensure!(!self.admitted.contains(phase), "重复的 Fusion 审查");
        }
        self.admitted.insert(phase.clone());
        self.seen.insert(key.to_owned());
        Ok(Some(role.clone()))
    }
}

fn includes(input: &Value, text: &str) -> bool {
    fn visit(v: &Value, text: &str, encoded: &str) -> bool {
        match v {
            Value::String(s) => s.contains(text) || s.contains(encoded),
            Value::Array(a) => a.iter().any(|item| visit(item, text, encoded)),
            Value::Object(o) => o.values().any(|item| visit(item, text, encoded)),
            _ => false,
        }
    }
    let encoded = Value::String(text.to_owned()).to_string();
    !text.is_empty() && visit(input, text, &encoded[1..encoded.len() - 1])
}
