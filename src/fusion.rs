//! Native Fusion in the ChatGPT catalog. GitHub selects and
//! validates the plan. Only Runtime events can admit a matching GPT request.
//! No router response edits, rating callbacks, or inference fallback.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[cfg(feature = "fusion-preview")]
use crate::{
    catalog::{Model, Profile},
    events::{Event, Events},
    history::History,
    wire::digest,
};
#[cfg(feature = "fusion-preview")]
use copilot_sdk::FusionTier;
#[cfg(feature = "fusion-preview")]
use std::time::Duration;
#[cfg(feature = "fusion-preview")]
use tokio::sync::watch;
mod native;
pub(crate) use native::{Claim, FusionNotice, NativeFusion};
mod plan;
#[cfg(feature = "fusion-preview")]
mod review;
#[cfg(feature = "fusion-preview")]
mod reviewed;
#[cfg(feature = "fusion-preview")]
mod strict;
#[cfg(feature = "fusion-preview")]
pub(crate) use strict::{ModelReadRejected, TierRejectedAfterRetraction};
#[cfg(all(test, feature = "fusion-preview"))]
mod tests;
#[cfg(feature = "fusion-preview")]
mod upgrade;
#[cfg(feature = "fusion-preview")]
pub(crate) use upgrade::ReviewOffer;

#[cfg(feature = "fusion-preview")]
const HIGH: &str = "@fusion-high";
#[cfg(feature = "fusion-preview")]
const REVIEWED: &str = "@fusion-reviewed";
#[cfg(feature = "fusion-preview")]
const GPT: &str = "@fusion-gpt";
#[cfg(feature = "fusion-preview")]
const MAX: &str = "@fusion-max";

#[cfg(feature = "fusion-preview")]
pub(crate) fn tier(id: &str) -> Option<FusionTier> {
    match id {
        HIGH | GPT | REVIEWED => Some(FusionTier::High),
        MAX => Some(FusionTier::Max),
        _ => None,
    }
}

/// Only offer tiers enabled by this signed-in Runtime. Keep the default GPT
/// selection first and use a conservative context across eligible models.
#[cfg(feature = "fusion-preview")]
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
        if models.iter().any(|m| m.slug == key)
            || !auto["tiers"].as_array().is_some_and(|tiers| {
                tiers.iter().any(|t| {
                    t["fusionTier"] == name.to_ascii_lowercase()
                        && t["status"]["enabled"] == true
                        && t["status"]["pickerVisible"] != false
                })
            })
        {
            continue;
        }
        models.push(Model {
            slug: key.to_owned(),
            name: format!("Fusion {name}（实验 · GitHub 路由）"),
            vision: false,
            efforts: Vec::new(),
            supports_summary: false,
            supports_verbosity: false,
            ..aggregate.clone()
        });
    }
    if models.iter().any(|m| m.slug == HIGH)
        && !models.iter().any(|m| m.slug == REVIEWED)
        && models
            .iter()
            .any(|m| eligible(m) && m.slug != aggregate.slug)
    {
        models.push(Model {
            slug: REVIEWED.to_owned(),
            name: "Fusion High · 多模型复核（实验）".to_owned(),
            vision: false,
            efforts: Vec::new(),
            supports_summary: false,
            supports_verbosity: false,
            ..aggregate.clone()
        });
    }
    // Enterprise policies can remove Max while keeping High. Strict
    // admission still makes sense with just one authorized tier.
    if models.iter().any(|m| m.slug == HIGH) && !models.iter().any(|m| m.slug == GPT) {
        models.push(Model {
            slug: GPT.to_owned(),
            name: "Fusion · 仅 GPT（严格）".to_owned(),
            vision: false,
            efforts: Vec::new(),
            supports_summary: false,
            supports_verbosity: false,
            ..aggregate
        });
    }
}

/// Admit only the current question, prior user questions and receipts for
/// our own recovery notices from the same SDK session.
#[cfg(feature = "fusion-preview")]
pub(crate) struct SessionRoute {
    mode: &'static str,
    strict: bool,
    require_review: bool,
    inline: std::sync::OnceLock<reviewed::Inline>,
    pub(crate) manual_compaction: bool,
    pub(super) provisional: Option<String>,
    prompt: String,
    history: HashSet<String>,
    context: u32,
    models: HashMap<String, Model>,
    events: Events,
    state: watch::Sender<Progress>,
    #[cfg(test)]
    pub(crate) deny_once: parking_lot::Mutex<Option<String>>,
    resume: Option<Recovery>,
}

/// Kept in memory for this call only. The draft is *never* added to a router
/// request. Runtime must supply it again in the successor model's own input.
/// A failure before any subscription request needs only the visible
/// question. Keep repair notices separate so missing drafts are fatal.
#[cfg(feature = "fusion-preview")]
pub(crate) struct Recovery {
    pub notice: String,
    prior: Vec<String>,
    original: String,
    draft: Option<String>,
    review: Option<review::Review>,
    from_model: String,
    upgrade: Option<Value>,
    alternate: Option<RejectedPlan>,
}
#[cfg(feature = "fusion-preview")]
struct RejectedPlan {
    turn: String,
    from_max: bool,
}
#[cfg(feature = "fusion-preview")]
impl Recovery {
    pub(crate) fn changes_tier(&self) -> bool {
        self.alternate.is_some()
    }

    fn has_handoff(&self, input: &Value) -> bool {
        includes(input, &self.original)
            && (self.upgrade.is_some() || includes(input, &self.notice))
            && self.draft.as_ref().is_none_or(|d| includes(input, d))
            && self.review.as_ref().is_none_or(|r| r.present(input))
    }
    pub fn activity(&self) -> String {
        if let Some(rejected) = &self.alternate {
            let (from, to) = if rejected.from_max {
                ("Max", "High")
            } else {
                ("High", "Max")
            };
            return format!(
                "Fusion {from} 方案含 {}，尚未执行，请求 {to} 重新编排",
                self.from_model
            );
        }
        if let Some(target) = &self.upgrade {
            if self.draft.is_some() {
                return format!(
                    "Fusion 正在按 GitHub 预设方案复审 {} 的回答",
                    self.from_model
                );
            }
            return format!(
                "Fusion 主模型 {} 不可用，启用 GitHub 预设升级 · {}",
                self.from_model,
                target["modelId"].as_str().unwrap_or_default()
            );
        }
        let stage = if self.draft.is_some() {
            "修复模型"
        } else {
            "主模型"
        };
        format!(
            "Fusion {stage} {} 不可用，正在请求 GitHub 重新编排",
            self.from_model
        )
    }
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
    seen: HashSet<(String, [u8; 32])>,
    completed_children: HashMap<String, Arc<AtomicUsize>>,
    admitted: HashMap<String, usize>,
    repair_handoff: Option<RepairHandoff>,
    completed: HashSet<(String, String)>,
    accepted: Option<bool>,
    final_model: Option<String>,
    stopped: Option<String>,
    unavailable: Option<String>,
    #[cfg(feature = "fusion-preview")]
    draft: Option<String>,
    #[cfg(feature = "fusion-preview")]
    review: Option<review::Review>,
    repair_ack: bool,
    turn_id: Option<String>,
    primary_ack: bool,
    zero_failure: bool,
    #[cfg(feature = "fusion-preview")]
    other_denied: Option<String>,
    escalation: Option<Value>,
    #[cfg(feature = "fusion-preview")]
    dispatch_message: Option<String>,
    #[cfg(feature = "fusion-preview")]
    policy_denial: Option<String>,
    #[cfg(feature = "fusion-preview")]
    held: bool,
}

struct RepairHandoff {
    target: String,
    failed: String,
    unreported: usize,
}

/// Only expose catalog IDs or a short, validated model name in status text.
pub(crate) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}
#[cfg(feature = "fusion-preview")]
fn eligible(model: &Model) -> bool {
    model.tools && model.slug.starts_with("gpt-") && valid_id(&model.slug)
}
fn model_id(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| valid_id(s))
}

fn check_compaction_tools(raw: &Value) -> Result<()> {
    ensure!(
        raw["tools"].is_null()
            || raw["tools"]
                .as_array()
                .is_some_and(|tools| { tools.is_empty() || raw["tool_choice"] == "none" }),
        "Fusion 压缩请求不能调用工具"
    );
    Ok(())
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

#[cfg(feature = "fusion-preview")]
pub(crate) struct Phase {
    pub profile: Profile,
    pub review: bool,
    pub label: String,
}

#[cfg(feature = "fusion-preview")]
impl SessionRoute {
    pub fn new(
        p: &Profile,
        models: &[Model],
        visible: &str,
        manual_compaction: bool,
        history: &History,
        events: Events,
        resume: Option<Recovery>,
    ) -> Result<Self> {
        let mode = match p.selected.model.as_str() {
            GPT if resume
                .as_ref()
                .and_then(|r| r.alternate.as_ref())
                .is_some_and(|r| !r.from_max) =>
            {
                "hydrafusion-max"
            }
            HIGH | GPT | REVIEWED => "hydrafusion",
            MAX => "hydrafusion-max",
            _ => anyhow::bail!("Fusion 档位无效"),
        };
        let has_max = models.iter().any(|m| m.slug == MAX);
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
        let requested = resume.as_ref().is_some_and(|r| r.upgrade.is_some());
        Ok(Self {
            mode,
            strict: p.selected.model == GPT,
            require_review: p.selected.model == REVIEWED,
            inline: Default::default(),
            manual_compaction,
            provisional: (p.selected.model == GPT
                && has_max
                && resume.is_none()
                && !manual_compaction)
                .then(|| uuid::Uuid::new_v4().to_string()),
            prompt: digest(visible),
            history: prior_prompts,
            context: p.selected.context,
            models,
            events,
            resume,
            #[cfg(test)]
            deny_once: Default::default(),
            state: watch::channel(Progress {
                requested,
                ..Default::default()
            })
            .0,
        })
    }
    pub fn begin(&self, v: &Value) -> Result<()> {
        ensure!(!self.manual_compaction, "手动压缩不应请求 Fusion 路由");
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
                    let Some(id) = model_id(&v["previous_turn"]["model_id"]) else {
                        return false;
                    };
                    if !o.keys().all(|k| {
                        matches!(k.as_str(), "model_id" | "reasoning_effort" | "escalated")
                    }) || o
                        .get("escalated")
                        .is_some_and(|x| !x.is_boolean() || self.history.is_empty())
                    {
                        return false;
                    }
                    if let Some(m) = self.models.get(id) {
                        return o
                            .get("reasoning_effort")
                            .is_none_or(|e| m.efforts.iter().any(|x| e == x));
                    }
                    // A denied primary can still appear as previous_turn.
                    self.resume
                        .as_ref()
                        .is_some_and(|r| r.draft.is_none() && r.from_model == id)
                        && o.get("reasoning_effort").is_none_or(|e| {
                            matches!(
                                e.as_str(),
                                Some(
                                    "none"
                                        | "minimal"
                                        | "low"
                                        | "medium"
                                        | "high"
                                        | "xhigh"
                                        | "max"
                                        | "ultra"
                                )
                            )
                        })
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
        if !kind.contains("fusion") && !matches!(kind, "session.error" | "session.escalated") {
            return;
        }
        self.state.send_modify(|s| {
            if !s.requested && kind != "session.fusion_route_failed" {
                return;
            }
            if s.stopped.is_some() {
                return;
            }
            if kind == "session.fusion_resolved"
                && (self
                    .resume
                    .as_ref()
                    .is_some_and(|r| r.prior.iter().any(|id| v["fusionId"] == *id))
                    || self.inline.get().is_some_and(|i| v["fusionId"] == i.id))
            {
                s.stopped = Some("Fusion 重排沿用了失败的方案，已停止".into());
                return;
            }
            if self.strict
                && kind == "session.fusion_resolved"
                && s.routed
                && v["routeSource"] == "capi_plan"
            {
                match self.check_models(v) {
                    Ok(Some(id)) => {
                        self.reject_plan(s, id);
                        return;
                    }
                    Err(e) => {
                        s.stopped = Some(e.to_string());
                        return;
                    }
                    Ok(None) => (),
                }
            }
            if let Err(e) = self.check_upgrade(s, kind, v) {
                s.stopped = Some(e.to_string());
                return;
            }
            match s.observe(kind, v).and_then(|line| {
                if self.require_review && kind == "session.fusion_resolved" {
                    self.validate_workflow(s)?;
                }
                Ok(line)
            }) {
                Ok(Some(line)) => self.activity(line),
                Ok(None) => (),
                Err(e) => s.stopped = Some(e.to_string()),
            }
        });
    }
    pub fn finish(&self, requests: usize) -> Result<()> {
        let s = self.state.borrow();
        if let Some(id) = &s.unavailable
            && self.resume.as_ref().is_some_and(|r| r.upgrade.is_none())
        {
            anyhow::bail!(
                "GitHub Fusion 重排后仍要求当前订阅不可用的 {id}，未执行该请求。本轮未完成"
            )
        }
        if let Some(error) = &s.stopped {
            anyhow::bail!("{error}")
        }
        if let Some(id) = &s.unavailable {
            anyhow::bail!("Fusion 请求的 {id} 无法通过当前订阅执行，已停止")
        }
        if self.require_review {
            self.verify_reviewed(&s)?;
        }
        ensure!(
            s.final_model.is_some() && s.seen.len() == requests && requests > 0,
            "Fusion 未确认整轮成功，未将中间结果当作最终回答"
        );
        Ok(())
    }
    pub fn notice_digest(&self) -> Option<String> {
        self.resume
            .as_ref()
            .filter(|r| r.upgrade.is_none() && !self.strict && !self.state.borrow().seen.is_empty())
            .map(|_| self.prompt.clone())
    }

    pub fn completed_single(&self) -> bool {
        let s = self.state.borrow();
        s.pattern == "single" && s.final_model.as_ref() == Some(&s.primary) && s.stopped.is_none()
    }

    /// Provided only after a native completion event identified the author.
    pub fn successor(&self) -> Option<String> {
        if !self.strict && !self.require_review {
            self.resume.as_ref()?;
        }
        let state = self.state.borrow();
        let model = state.final_model.as_deref()?;
        let pattern = &state.pattern;
        let action = if self.require_review {
            if state.accepted == Some(false) {
                "原生多模型审查与指定修复已完成"
            } else {
                "已完成原生多模型复核"
            }
        } else if self.strict {
            if self.mode == "hydrafusion-max" {
                "仅 GPT · Max 已完成任务"
            } else {
                "仅 GPT · High 已完成任务"
            }
        } else if self.is_upgrade() {
            "已按预设升级并完成任务"
        } else if pattern == "single" && self.resume.as_ref().is_some_and(|r| r.draft.is_some()) {
            "已重新编排并完成单模型修订，修订稿未经再次复核"
        } else {
            "已重新编排并完成任务"
        };
        Some(format!(
            "*GitHub Fusion {action} · {pattern} · ChatGPT 订阅 `{model}`*\n\n"
        ))
    }
    pub fn verify_result(&self) -> Result<()> {
        let n = self.state.borrow().seen.len();
        self.finish(n)
    }
    pub fn unavailable(&self, v: &Value) -> Option<copilot_sdk::CopilotHttpResponse> {
        let id = model_id(&v["model"])?;
        if self.models.contains_key(id) {
            #[cfg(test)]
            self.deny_once.lock().take_if(|denied| denied == id)?;
            #[cfg(not(test))]
            return None;
        }
        self.state.send_modify(|s| {
            if s.unavailable.as_deref() == Some(s.primary.as_str())
                && s.seen.is_empty()
                && s.roles
                    .get("repair")
                    .is_some_and(|names| names.contains(id))
                && s.other_denied.is_none()
            {
                // Cascade can ask for its repair directly if the primary failed.
                s.other_denied = Some(id.to_owned());
                return;
            }
            if s.unavailable.is_some() {
                s.primary_ack = false;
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
        // Independent review must finish the selected native workflow.
        // Never substitute a second draft/judge round for a missing repair.
        if self.require_review {
            return None;
        }
        let s = self.state.borrow();
        #[cfg(test)]
        if let Some(limit) = Self::review_canary()
            && !(limit == 4
                && self.is_upgrade()
                && s.repair_ack
                && s.review.is_some()
                && s.seen.len() == 2
                && s.unavailable
                    .as_ref()
                    .is_some_and(|m| m.starts_with("claude-")))
        {
            return None;
        }
        if self.strict {
            if !s.routed || s.final_model.is_some() || digest(original) != self.prompt {
                return None;
            }
            return self.alternate_tier(&s, original);
        }
        // A pre-minted dispatch has not spent a replan. Its conditional
        // repair can still ask for one, but a replan cannot recurse.
        if self.resume.is_some() && !(self.is_upgrade() && s.repair_ack)
            || !s.routed
            || s.final_model.is_some()
            || digest(original) != self.prompt
        {
            return None;
        }
        let blocked = s.unavailable.as_deref()?;
        let mut ids = self
            .models
            .keys()
            .map(String::as_str)
            .filter(|id| *id != blocked && Some(*id) != s.other_denied.as_deref())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        let choices = ids.join(", ");
        let (notice, draft) = if s.repair_ack && s.accepted == Some(false) {
            (
                format!(
                    "{blocked} is unavailable. Available alternatives: {choices}. Choose an available replacement and finish the original task. The draft did not pass review. Check it against all original requirements, correct it and return the completed answer in the user's language."
                ),
                Some(s.draft.clone()?),
            )
        } else if s.primary_ack
            && s.seen.is_empty()
            && s.primary == blocked
            && (s.pattern != "single" || s.zero_failure)
        {
            let other = s
                .other_denied
                .as_ref()
                .map(|id| format!(" {id} is unavailable."))
                .unwrap_or_default();
            (
                format!(
                    "{blocked} is unavailable.{other} Available alternatives: {choices}. Select a new Fusion plan for the original task using available models. No work has started. Complete all original requirements and answer in the user's language."
                ),
                None,
            )
        } else {
            return None;
        };
        let upgrade = s
            .escalation
            .as_ref()
            .filter(|offer| s.pattern == "single" && s.zero_failure && self.supports_offer(offer))
            .cloned();
        let notice = if upgrade.is_some() {
            original.to_owned()
        } else {
            notice
        };
        let mut prior = self
            .resume
            .as_ref()
            .map(|r| r.prior.clone())
            .unwrap_or_default();
        prior.push(s.id.clone()?);
        Some(Recovery {
            notice,
            prior,
            original: original.to_owned(),
            review: draft.as_ref().and(s.review.clone()),
            draft,
            from_model: blocked.to_owned(),
            upgrade,
            alternate: None,
        })
    }
    fn profile(&self, raw: &Value) -> Result<Profile> {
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
        Ok(profile)
    }
    /// Compaction belongs to the session, never a Fusion role. Keep the
    /// Runtime's own summary prompt, model and effort. No tool calls.
    pub(crate) fn summary(&self, raw: &Value) -> Result<Profile> {
        #[cfg(test)]
        ensure!(Self::review_canary().is_none(), "复审验证不允许提交摘要");
        let state = self.state.borrow();
        ensure!(
            state.stopped.is_none()
                && state.unavailable.is_none()
                && (self.manual_compaction || (state.routed && state.id.is_some())),
            "尚未确认可压缩的 Fusion 会话"
        );
        check_compaction_tools(raw)?;
        self.profile(raw)
    }
    pub async fn claim(&self, raw: &Value, invocation: &str) -> Result<Phase> {
        ensure!(!self.manual_compaction, "手动压缩不允许普通推理");
        let profile = self.profile(raw)?;
        let model = profile.selected.model.as_str();
        let input = crate::wire::hash(&raw["input"]);
        if self.state.borrow().seen.is_empty() {
            if let Some(r) = &self.resume {
                ensure!(
                    r.has_handoff(&raw["input"]),
                    "重排后的请求未带齐原题或接续内容，未向订阅发送"
                );
            } else if let Some(held) = self.inline.get() {
                ensure!(
                    includes(&raw["input"], &held.task),
                    "升级后未收到原题，未向订阅发送"
                );
            }
        }
        // The SDK delivers events and HTTP callbacks on independent channels.
        let mut rx = self.state.subscribe();
        let role = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let mut result = Ok(None);
                self.state.send_if_modified(|s| {
                    if self.require_review && s.pattern == "single" {
                        result = Err(anyhow::anyhow!("多模型复核不允许执行 Single"));
                    } else if !self.is_upgrade()
                        || s.dispatch_message.is_some()
                        || s.stopped.is_some()
                    {
                        result = s.claim(model, invocation, input);
                    }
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
        #[cfg(test)]
        if Self::review_canary().is_some() {
            self.check_review_canary(&role, model, raw)?;
        }
        #[cfg(test)]
        if std::env::var("C3_NATIVE_TEST").as_deref() == Ok("fusion-live-astra-once") {
            ensure!(
                self.strict
                    && role == "single"
                    && model == "gpt-6.3-astra"
                    && self.state.borrow().pattern == "single",
                "Astra 验证只允许单模型原生方案"
            );
        }
        let review = matches!(role.as_str(), "judge" | "critic");
        let route = if self.require_review {
            "Fusion 复核"
        } else if self.strict {
            if self.mode == "hydrafusion-max" {
                "Fusion 仅 GPT · Max"
            } else {
                "Fusion 仅 GPT · High"
            }
        } else if self.is_upgrade() {
            "Fusion 升级"
        } else if self.resume.is_some() {
            "Fusion 重排"
        } else {
            "Fusion"
        };
        let handoff = if self.resume.as_ref().is_some_and(|r| r.review.is_some()) && !review {
            " · 已带审查意见"
        } else {
            ""
        };
        let label = format!("{route} · {} · {model}{handoff}", phase_title(&role));
        Ok(Phase {
            profile,
            review,
            label,
        })
    }
}

impl Progress {
    fn request_count(&self) -> usize {
        self.seen.len()
            + self
                .completed_children
                .values()
                .map(|n| n.load(Ordering::Relaxed))
                .sum::<usize>()
    }

    fn handoff(&mut self, v: &Value, target: &str) -> Result<()> {
        let phase = v["phaseId"].as_str().context("缺少失败阶段标识")?;
        let (role, model) = self.active.get(phase).context("未匹配到失败阶段")?;
        ensure!(
            self.pattern == "cascade"
                && self.unavailable.is_none()
                && self.repair_handoff.is_none()
                && self.roles.contains_key("repair")
                && !target.is_empty()
                && target != phase
                && v["status"] == "failed"
                && v["reason"] == "model_call"
                && matches!(role.as_str(), "primary" | "judge")
                && v["phaseKind"] == *role
                && v["model"] == *model,
            "Fusion 失败阶段与修复方案不符"
        );
        // 最后一次请求可能在产生用量前断流。它仍占用本地预算和去重键。
        let reported = v["usage"]["requestCount"]
            .as_u64()
            .context("缺少失败阶段用量")?;
        let count = self.admitted.get(phase).context("失败阶段未提交推理")?
            + self
                .completed_children
                .get(phase)
                .map_or(0, |n| n.load(Ordering::Relaxed));
        let unreported = count
            .checked_sub(usize::try_from(reported)?)
            .filter(|n| *n <= 1)
            .context("Fusion 失败阶段请求数不符")?;
        self.repair_handoff = Some(RepairHandoff {
            target: target.into(),
            failed: role.clone(),
            unreported,
        });
        self.active.remove(phase);
        Ok(())
    }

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
                self.turn_id = v["turnId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                if v["escalation"]["available"] == true && v["escalation"]["target"].is_object() {
                    self.escalation = Some(v["escalation"]["target"].clone());
                }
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
                        if let Some(critics) = v["critics"].as_array() {
                            for critic in critics {
                                self.add("critic", &critic["model"])?;
                            }
                        } else {
                            self.add("critic", &v["secondaryModel"])?;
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
            "session.error"
                if self.pattern == "single"
                    && self.turn_id.is_some()
                    && self.seen.is_empty()
                    && self.unavailable.as_deref() == Some(self.primary.as_str())
                    && v["statusCode"] == 400
                    && v["providerErrorCode"] == "local_model_unavailable"
                    && v["message"].as_str().is_some_and(|msg| {
                        msg.contains(&format!("{} is unavailable.", self.primary))
                    }) =>
            {
                self.primary_ack = true;
            }
            _ if id.is_none() || self.id.as_deref() != id => return Ok(None),
            "assistant.fusion_phase_started" => {
                let role = v["phaseKind"].as_str().unwrap_or_default();
                let model = model_id(&v["model"]).context("Fusion 阶段缺少模型")?;
                let phase = v["phaseId"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .context("缺少 Fusion 阶段标识")?;
                ensure!(
                    self.roles.get(role).is_some_and(|r| r.contains(model)),
                    "Fusion 阶段和方案不符"
                );
                if let Some(handoff) = &self.repair_handoff {
                    ensure!(
                        role == "repair" && phase == handoff.target,
                        "Fusion 修复阶段与交接不符"
                    );
                } else {
                    match role {
                        "judge" => {
                            ensure!(self.done("primary", &self.primary), "Fusion 初稿未完成")
                        }
                        "repair" => ensure!(self.accepted == Some(false), "未确认 Fusion 要求修复"),
                        "critic" => ensure!(self.done("draft", &self.primary), "Fusion 初稿未完成"),
                        "revision" => ensure!(self.reviewed(), "Fusion 审查未完成"),
                        _ => (),
                    }
                }
                ensure!(
                    !self.active.contains_key(phase)
                        && !self.admitted.contains_key(phase)
                        && !self.done(role, model),
                    "重复的 Fusion 阶段"
                );
                self.active
                    .insert(phase.to_string(), (role.into(), model.into()));
                return Ok(Some(format!("Fusion · {} · {model}", phase_title(role))));
            }
            "assistant.fusion_phase_failed" => {
                if self.unavailable.as_deref() == Some(self.primary.as_str())
                    && self.seen.is_empty()
                    && v["model"] == self.primary
                    && v["phaseId"]
                        .as_str()
                        .and_then(|p| self.active.get(p))
                        .is_some_and(|(role, m)| {
                            matches!(role.as_str(), "primary" | "draft")
                                && m == &self.primary
                                && v["phaseKind"] == *role
                        })
                    && v["errorMessage"]
                        .as_str()
                        .is_some_and(|e| e.contains(&format!("{} is unavailable.", self.primary)))
                {
                    self.primary_ack = true;
                    anyhow::bail!("Fusion 主模型 {} 不可用", self.primary)
                }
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
                // Cascade 可把失败的起草或审查交给方案中的修复模型；不是审查通过或拒绝。
                if let Some(target) = v["degradedToPhaseId"].as_str() {
                    self.handoff(v, target)?;
                    return Ok(None);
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
                        && self.admitted.contains_key(phase),
                    "未确认 Fusion 阶段成功"
                );
                if role == "judge" {
                    #[cfg(all(test, feature = "fusion-preview"))]
                    if SessionRoute::review_canary() == Some(2) {
                        let score = v["content"]
                            .as_str()
                            .and_then(|text| serde_json::from_str::<Value>(text).ok())
                            .and_then(|j| j["score"].as_f64());
                        eprintln!(
                            "Native verdict accepted={} public score={score:?}",
                            v["verdict"] == "accept"
                        );
                    }
                    self.accepted = Some(match v["verdict"].as_str() {
                        Some("accept") => true,
                        Some("reject") => {
                            #[cfg(feature = "fusion-preview")]
                            {
                                self.review = review::Review::rejected(&model, &v["content"]);
                            }
                            false
                        }
                        _ => anyhow::bail!("Fusion 审查结论无效"),
                    });
                }
                #[cfg(feature = "fusion-preview")]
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
                if self.pattern == "single"
                    && self.seen.is_empty()
                    && self.unavailable.as_deref() == Some(self.primary.as_str())
                    && self.turn_id.is_some()
                    && self.turn_id.as_deref() == v["turnId"].as_str()
                    && v["outcome"] == "failed"
                    && v["requestCount"] == 0
                    && v["finalSourceModel"] == self.primary
                {
                    self.zero_failure = true;
                    return Ok(None);
                }
                let last = model_id(&v["finalSourceModel"]).context("Fusion 缺少最终来源模型")?;
                let confirmed = match self.pattern.as_str() {
                    "single" => self.admitted.contains_key("single") && last == self.primary,
                    "cascade" if self.repair_handoff.is_some() => self.done("repair", last),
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
                let requests = if let Some(h) = &self.repair_handoff {
                    ensure!(
                        v["outcome"] == "degraded"
                            && v["degradedReason"] == format!("{}_call_failed", h.failed)
                            && v["finalSourcePhaseId"] == h.target,
                        "Fusion 最终结果与修复交接不符"
                    );
                    self.request_count() - h.unreported
                } else {
                    ensure!(
                        v["outcome"] == "completed" && v["degradedReason"].is_null(),
                        "Fusion 未按原生方案完整完成，已拒绝降级结果"
                    );
                    self.request_count()
                };
                ensure!(
                    self.final_model.is_none()
                        && confirmed
                        && self.unavailable.is_none()
                        && v["requestCount"].as_u64() == Some(requests as u64)
                        && (v["pattern"].is_null() || v["pattern"] == self.pattern)
                        && (self.pattern == "single" || self.active.is_empty()),
                    "Fusion 未按原生方案完整完成，已拒绝降级结果"
                );
                self.final_model = Some(last.to_owned());
                return Ok(Some(format!(
                    "Fusion · {} · {last} · {} 次请求",
                    self.pattern, requests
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
    fn claim(&mut self, model: &str, invocation: &str, input: [u8; 32]) -> Result<Option<String>> {
        if let Some(err) = &self.stopped {
            anyhow::bail!("{err}")
        }
        ensure!(
            self.unavailable.is_none(),
            "已阻止不可用阶段后的普通模型回退"
        );
        ensure!(self.final_model.is_none(), "Fusion 已结束");
        let Some((phase, (role, _))) = self.active.iter().find(|(_, (_, m))| m == model) else {
            return Ok(None);
        };
        // 审查阶段可以多轮调用工具；仅改调用 ID 而没有新输入仍是重复请求。
        let scope = if matches!(role.as_str(), "judge" | "critic") {
            format!("review/{phase}")
        } else {
            format!("call/{invocation}")
        };
        ensure!(self.seen.insert((scope, input)), "已拦截重复的 Fusion 推理");
        *self.admitted.entry(phase.clone()).or_default() += 1;
        Ok(Some(role.clone()))
    }
}

#[cfg(feature = "fusion-preview")]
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
