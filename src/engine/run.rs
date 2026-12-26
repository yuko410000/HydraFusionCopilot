use super::{Services, Source, github_identity};
use crate::{
    agent::{Controls, Mode},
    catalog::Profile,
    events::{Event, Events},
    history::Exchange,
    metrics::{Report, Tokens},
    router::{Branch, Turn},
    storage::{self, Record},
};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{Attachment, MessageOptions, session::Session};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug)]
struct NoReply;
impl std::fmt::Display for NoReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::metrics::EMPTY_TURN)
    }
}
impl std::error::Error for NoReply {}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct BeforeDispatchRejected(anyhow::Error);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Text,
    Compact,
    #[cfg(feature = "fusion-preview")]
    Escalate,
}

#[derive(Clone, Copy)]
pub(crate) struct TurnInput<'a> {
    visible: &'a str,
    prompt: &'a str,
    action: Action,
}

impl<'a> TurnInput<'a> {
    fn literal(text: &'a str) -> Self {
        Self {
            visible: text,
            prompt: text,
            action: Action::Text,
        }
    }
    pub(crate) fn terminal_text(line: &'a str) -> Option<Self> {
        match line.strip_prefix('/') {
            Some(text) if text.starts_with('/') => Some(Self::literal(text)),
            Some(_) => None,
            None => Some(Self::literal(line)),
        }
    }
    pub(crate) fn parse(visible: &'a str, prompt: &'a str) -> Result<Self> {
        let action = match visible.trim() {
            "/compact" => Action::Compact,
            #[cfg(feature = "fusion-preview")]
            s if s.split_whitespace().next() == Some("/escalate") => {
                ensure!(s == "/escalate", "/escalate 只复审上一条回答，不接受参数");
                Action::Escalate
            }
            _ => Action::Text,
        };
        ensure!(
            action == Action::Compact || prompt.trim() != "/compact",
            "只有直接输入 /compact 才能压缩会话"
        );
        Ok(Self {
            visible,
            prompt,
            action,
        })
    }
}

pub struct Conversation {
    pub services: Arc<Services>,
    pub record: Record,
    controls: Controls,
    permissions: Arc<crate::permission::Measured>,
    native: Option<(String, Session)>,
    lease: Option<crate::adapter::Lease>,
    dispatch_started: bool,
    completed_tool: bool,
    delivered_text: bool,
    #[cfg(feature = "fusion-preview")]
    retracted_before_switch: bool,
    #[cfg(feature = "fusion-preview")]
    review_offer: Option<crate::fusion::ReviewOffer>,
    #[cfg(all(test, feature = "fusion-preview"))]
    pub(crate) deny_once: Option<String>,
    branch: Branch,
    _lock: std::fs::File,
}
impl Conversation {
    pub fn controls(&self) -> Controls {
        Controls {
            permissions: self.permissions.inner.clone(),
            ..self.controls.clone()
        }
    }
    pub fn open(services: Arc<Services>, mut record: Record, controls: Controls) -> Result<Self> {
        let id = Uuid::parse_str(&record.id)?;
        ensure!(id.to_string() == record.id, "无效会话标识");
        let lock = storage::lock(&services.root.join("sessions").join(format!("{id}.lock")))?;
        let path = services.root.join("sessions").join(format!("{id}.bin"));
        let existing = path.try_exists()?;
        if existing {
            record = Record::load(&services.root, &record.id, &record.account)?;
        }
        ensure!(
            record.cwd.canonicalize()? == services.cwd.canonicalize()?,
            "请在原工作目录中打开此会话"
        );
        services.owner(&record)?;
        if !existing {
            record.save(&services.root)?;
        }
        let prefix = record.last_prefix.clone();
        let permissions = Arc::new(crate::permission::Measured::new(
            controls.permissions.clone(),
        ));
        Ok(Self {
            services,
            record,
            controls: Controls {
                permissions: permissions.clone(),
                ..controls
            },
            permissions,
            native: None,
            lease: None,
            dispatch_started: false,
            completed_tool: false,
            delivered_text: false,
            #[cfg(feature = "fusion-preview")]
            retracted_before_switch: false,
            #[cfg(feature = "fusion-preview")]
            review_offer: None,
            #[cfg(all(test, feature = "fusion-preview"))]
            deny_once: None,
            branch: Branch {
                name: "main".into(),
                prefix,
            },
            _lock: lock,
        })
    }
    pub fn select(&mut self, provider: Source, p: &Profile) -> Result<()> {
        self.select_if_changed(provider, p).map(|_| ())
    }
    pub(crate) fn select_if_changed(&mut self, provider: Source, p: &Profile) -> Result<bool> {
        self.services.owner(&self.record)?;
        if self
            .selected()
            .is_ok_and(|(source, current)| source == provider && current == *p)
        {
            return Ok(false);
        }
        let mut next = self.record.clone();
        self.services.select(&mut next, provider, p)?;
        next.save(&self.services.root)?;
        self.record = next;
        #[cfg(feature = "fusion-preview")]
        {
            self.review_offer = None;
        }
        Ok(true)
    }
    pub fn selected(&self) -> Result<(Source, Profile)> {
        self.services.selected(&self.record)
    }
    pub async fn close(&mut self) {
        #[cfg(feature = "fusion-preview")]
        {
            self.review_offer = None;
        }
        if let Some((_, s)) = self.native.take() {
            let _ = s.disconnect().await;
        }
    }
    pub async fn send(
        &mut self,
        prompt: &str,
        attachments: Vec<Attachment>,
        events: Events,
        cancel: CancellationToken,
    ) -> Result<Turn> {
        self.send_visible(
            Uuid::new_v4().to_string(),
            TurnInput::parse(prompt, prompt)?,
            attachments,
            events,
            cancel,
        )
        .await
    }
    /// Preserve user-visible text separately from the one-provider expansion
    /// of attachments, tool context, and editor-only model representations.
    pub(crate) async fn send_visible(
        &mut self,
        turn_id: String,
        input: TurnInput<'_>,
        attachments: Vec<Attachment>,
        events: Events,
        cancel: CancellationToken,
    ) -> Result<Turn> {
        let TurnInput {
            visible,
            prompt,
            action,
        } = input;
        ensure!(!prompt.trim().is_empty(), "消息为空");
        ensure!(
            !self.record.history.visible.iter().any(|e| e.id == turn_id),
            "已处理本轮，未重复提交"
        );
        let start = Instant::now();
        let approval_start = self.permissions.elapsed();
        let (source, p) = self.selected()?;
        let compact = action == Action::Compact;
        #[cfg(feature = "fusion-preview")]
        let fusion = source == Source::ChatGpt && crate::fusion::tier(&p.selected.model).is_some();
        #[cfg(feature = "fusion-preview")]
        if fusion {
            ensure!(
                visible == prompt && attachments.is_empty(),
                "Fusion 预览仅路由当前可见的纯文字问题，请去掉附件或选择普通模型"
            );
        }
        if compact {
            ensure!(
                prompt.trim() == "/compact" && attachments.is_empty(),
                "压缩命令不接受参数或附件"
            );
            ensure!(
                self.record.history.native_session.is_some()
                    && self.record.history.branch.as_deref()
                        == Some(&format!("{}/{}", source.id(), p.selected.model)),
                "当前模型没有可压缩的原生会话，请先在本模型完成一轮对话"
            );
        }
        if cancel.is_cancelled() {
            return Err(crate::chat::Interrupted.into());
        }
        if source == Source::ChatGpt {
            self.services
                .router()
                .context("请登录 ChatGPT")?
                .available()?;
        }
        #[cfg(feature = "fusion-preview")]
        let dispatch = if action == Action::Escalate {
            ensure!(fusion, "请在原 Fusion 会话中使用 /escalate，未发起推理");
            let session = self
                .native
                .as_ref()
                .context("当前会话没有可用的 Fusion 多模型复审方案")?;
            let review = self
                .review_offer
                .as_ref()
                .context("上一轮未提供可用的 Fusion 多模型复审方案，未发起推理")?
                .redeem(session.1.id().as_str(), &self.record.history)?;
            let _ = events.send(Event::Activity(review.activity()));
            Some(review)
        } else {
            None
        };
        // Escalate dispatches the existing task. The slash command is
        // local and is never sent as the task or as a second SDK turn.
        #[cfg(feature = "fusion-preview")]
        let review_prompt = dispatch.as_ref().map(|r| r.notice.clone());
        #[cfg(feature = "fusion-preview")]
        let prompt = review_prompt.as_deref().unwrap_or(prompt);
        let previous_usage = self.record.native_usage.clone();
        self.dispatch_started = false;
        self.completed_tool = false;
        self.delivered_text = false;
        #[cfg(feature = "fusion-preview")]
        {
            self.retracted_before_switch = false;
        }
        let mut turn = Turn::default();
        let mut rejected = None;
        #[cfg(feature = "fusion-preview")]
        let mut rejected_notice = None;
        let result = tokio::select! {
            biased;
            _=cancel.cancelled()=>Err(crate::chat::Interrupted.into()),
            result=async{
                let first=self.native_turn((source,&p),TurnInput { prompt, ..input },attachments,&events,&mut turn,
                    #[cfg(feature="fusion-preview")] dispatch).await;
                #[cfg(feature="fusion-preview")]
                let mut first=first;
                #[cfg(feature="fusion-preview")]
                while fusion && first.is_err() && !cancel.is_cancelled()
                    && let Some(recovery)=self.lease.as_ref().and_then(|lease|lease.recovery(prompt))
                {
                    // Only a confirmed local denial can start a successor.
                    // Keep the same native session, but bind a new SDK turn.
                    let admission=self.services.router().context("请登录 ChatGPT")?.available();
                    if let Some(lease)=self.lease.take(){
                        // 严格换档通过预检后由 configure 撤回原题，不得重复撤回。
                        if !recovery.changes_tier() || admission.is_err() {
                            let code=if recovery.changes_tier() {"request_stopped"} else {"local_model_unavailable"};
                            rejected=Some((lease.client_turn_id.clone(),Some(code)));
                        }
                        let _=lease.finish(&mut turn,&mut self.branch);
                    }
                    admission?;
                    let _=events.send(Event::Activity(recovery.activity()));
                    let notice=recovery.notice.clone();
                    turn.answer.clear();
                    first=self.native_turn((source,&p),TurnInput::literal(&notice),Vec::new(),&events,&mut turn,Some(recovery)).await;
                    if rejected.is_some() && let Some(lease)=&self.lease {
                        use crate::history::RejectedFollowup;
                        rejected_notice=Some(match lease.fusion().and_then(|f|f.escalation_receipt()) {
                            Some((message,fusion))=>RejectedFollowup::Escalation {message,fusion},
                            None=>RejectedFollowup::Notice {tag:lease.client_turn_id.clone(),hash:crate::wire::digest(&notice)},
                        });
                    }
                }
                first
            }=>result
        };
        let mut result = match result {
            Err(e) if e.is::<crate::chat::Interrupted>() && !self.dispatch_started => {
                return Err(e);
            }
            #[cfg(feature = "fusion-preview")]
            Err(e)
                if (e.is::<crate::fusion::TierRejectedAfterRetraction>()
                    || (self.retracted_before_switch && e.is::<crate::chat::Interrupted>()))
                    && turn.submitted == 0
                    && self.lease.is_none()
                    && self.native.as_ref().is_some_and(|(_, s)| {
                        self.record.history.native_session.as_deref() == Some(s.id().as_str())
                    }) =>
            {
                self.record.native_usage = previous_usage;
                self.close().await;
                return Err(e);
            }
            // 仅首次派发前的已确认拒绝可直接返回；重排前已有原题。
            Err(e) if e.is::<BeforeDispatchRejected>() => {
                let BeforeDispatchRejected(error) = e.downcast()?;
                if turn.submitted == 0 && rejected.is_none() {
                    return Err(error);
                }
                Err(error)
            }
            result => result,
        };
        let mut incomplete = false;
        #[cfg(feature = "fusion-preview")]
        let review_offer = result
            .as_ref()
            .ok()
            .filter(|_| review_prompt.is_none())
            .and_then(|session| {
                self.lease
                    .as_ref()?
                    .fusion()?
                    .review_offer(session, &turn_id, &turn.answer)
            });
        #[cfg(feature = "fusion-preview")]
        let successor = self
            .lease
            .as_ref()
            .and_then(|l| l.fusion())
            .and_then(|f| f.successor());
        #[cfg(feature = "fusion-preview")]
        let notice = self
            .lease
            .as_ref()
            .and_then(|lease| lease.fusion())
            .and_then(|f| f.notice_digest());
        if let Some(lease) = self.lease.take() {
            #[cfg(feature = "fusion-preview")]
            if review_prompt.is_some() && rejected.is_none() {
                rejected_notice = lease.fusion().and_then(|f| f.rejected_review());
            }
            #[cfg(feature = "fusion-preview")]
            let single_error = lease.fusion().map(|_| "request_stopped");
            #[cfg(not(feature = "fusion-preview"))]
            let single_error = None;
            rejected.get_or_insert_with(|| (lease.client_turn_id.clone(), single_error));
            match lease.finish(&mut turn, &mut self.branch) {
                Err(e) if !cancel.is_cancelled() => result = Err(e),
                Ok(Some(false))
                    if !compact
                        && !cancel.is_cancelled()
                        && (result.is_ok()
                            || result.as_ref().is_err_and(|e| e.is::<NoReply>())) =>
                {
                    // The SDK is idle and the upstream completed. Keep the
                    // workspace and tool history for the user's next turn.
                    if let Some((_, session)) = &self.native {
                        result = Ok(session.id().to_string());
                        incomplete = true;
                        #[cfg(feature = "fusion-preview")]
                        if fusion {
                            turn.answer.clear();
                        }
                    }
                }
                Ok(None) if result.is_ok() && !compact => {
                    result = Err(anyhow::anyhow!("Copilot 未收到完整的套餐响应"))
                }
                _ => (),
            }
        }
        if !compact
            && !cancel.is_cancelled()
            && turn.submitted == 0
            && let Some((tag, single_error)) = rejected
            && result.as_ref().is_err_and(|e| {
                e.is::<crate::router::QuotaPaused>() || e.is::<crate::router::BudgetExhausted>()
            })
            && let Some((_, session)) = self.native.as_ref()
            && self.record.history.native_session.as_deref() == Some(session.id().as_str())
            && let Err(e) = result
        {
            match crate::history::retract_rejected(
                session,
                &tag,
                &crate::wire::digest(prompt),
                single_error,
                #[cfg(feature = "fusion-preview")]
                rejected_notice,
            )
            .await
            {
                Ok(()) => {
                    self.record.native_usage = previous_usage;
                    self.close().await;
                    return Err(e);
                }
                Err(reason) => {
                    let detail = format!("{e}；{reason}；下次将仅恢复可见问答");
                    result = Err(e.context(detail));
                }
            }
        }
        // A transport break ends this generation, not the user's Copilot
        // history. Disconnect before restoring the same SDK session on a
        // later, explicit user message. Never re-submit a partial call.
        let continuing_tools = turn.submitted == 1
            && self.record.history.visible.last().is_some_and(|last| {
                last.interrupted
                    && last.incomplete
                    && last.source == source.id()
                    && last.model == p.selected.model
            })
            && self.record.history.branch.as_deref()
                == Some(&format!("{}/{}", source.id(), p.selected.model))
            && self.native.as_ref().is_some_and(|(_, s)| {
                self.record.history.native_session.as_deref() == Some(s.id().as_str())
            })
            && self.record.history.interrupted_tool_session.is_some()
            && self.record.history.interrupted_tool_session == self.record.history.native_session;
        let after_tool = self.completed_tool
            && turn
                .reports
                .iter()
                .any(|r| !r.incomplete && r.first_tool_ms.is_some());
        let tool_budget = after_tool
            && turn.submitted == turn.reports.len()
            && result
                .as_ref()
                .is_err_and(|e| e.is::<crate::router::BudgetExhausted>());
        let isolated_conflict = result.as_ref().is_err_and(|e| {
            e.downcast_ref::<crate::wire::ResponseIdConflict>()
                .is_some_and(|conflict| conflict.isolated)
        });
        let empty_break = turn.reports.is_empty()
            && turn.answer.is_empty()
            && result.as_ref().is_err_and(|e| {
                e.downcast_ref::<crate::router::StreamInterrupted>()
                    .is_some_and(|s| s.only_created)
            });
        let interrupted_session = if !compact
            && !cancel.is_cancelled()
            && result.as_ref().is_err_and(|e| {
                e.is::<crate::router::StreamInterrupted>()
                    || tool_budget
                    || (after_tool && e.is::<crate::router::UploadInterrupted>())
                    || (self.delivered_text
                        && !turn.answer.trim().is_empty()
                        && e.is::<crate::adapter::IncompleteSummary>())
                    || ((!turn.reports.is_empty() || continuing_tools) && isolated_conflict)
            }) {
            self.native.as_ref().map(|(_, s)| s.id().to_string())
        } else {
            None
        };
        if result.is_err() {
            if let Some((_, s)) = self.native.take() {
                let _ = tokio::time::timeout(Duration::from_secs(4), s.abort()).await;
                let _ = s.disconnect().await;
            }
            let same_branch = self.record.history.branch.as_deref()
                == Some(&format!("{}/{}", source.id(), p.selected.model));
            if !compact && interrupted_session.is_none() && (same_branch || self.dispatch_started) {
                if same_branch {
                    self.record.history.native_session = None;
                    self.record.history.interrupted_tool_session = None;
                } else {
                    // 新分支未落入历史，不能把它上报的预算附到旧会话。
                    self.record.confirmed_budget = None;
                }
                self.record.native_usage = None;
                self.record.native_context = None;
            }
        }
        let now = storage::now();
        self.record.updated = now;
        self.record.last_turn_ms = start.elapsed().as_millis() as u64;
        self.record.last_tool_ms = turn.tool_ms;
        self.record.last_approval_ms = self
            .permissions
            .elapsed()
            .saturating_sub(approval_start)
            .as_millis() as u64;
        self.record.last_model_ms =
            (source == Source::ChatGpt && !turn.reports.is_empty()).then(|| {
                turn.reports
                    .iter()
                    .map(|r| r.total_ms.saturating_sub(r.prepare_ms))
                    .sum()
            });
        self.record.last_model_count = turn.reports.len();
        self.record.last_reports = turn.reports[turn.reports.len().saturating_sub(8)..].to_vec();
        if source == Source::ChatGpt {
            self.record.record(turn.submitted, &turn.reports);
            self.record.last_prefix.clone_from(&self.branch.prefix);
        } else {
            self.record.github_turns += turn.submitted;
            for report in &turn.reports {
                self.record.github_total = Some(
                    self.record
                        .github_total
                        .take()
                        .map_or_else(|| report.tokens.clone(), |t| t.merge(&report.tokens)),
                );
                self.record.github_last = Some(report.clone());
            }
        }
        if let Some(native_id) = result.as_ref().ok().or(interrupted_session.as_ref())
            && !compact
        {
            // Fusion 要到本轮成功后才交付文字；后台压缩断流时不能把缓冲稿导入可见历史。
            #[cfg(feature = "fusion-preview")]
            if fusion && interrupted_session.is_some() {
                turn.answer.clear();
            }
            self.record.history.push(
                Exchange {
                    id: turn_id,
                    prompt: visible.into(),
                    answer: crate::permission::display(&turn.answer),
                    source: source.id().into(),
                    model: p.selected.model,
                    time: now,
                    incomplete: incomplete || interrupted_session.is_some(),
                    interrupted: interrupted_session.is_some() && !tool_budget,
                },
                native_id.clone(),
            );
            if interrupted_session.is_some()
                && !tool_budget
                && (after_tool || (continuing_tools && (isolated_conflict || empty_break)))
            {
                self.record.history.interrupted_tool_session = Some(native_id.clone());
            }
            #[cfg(feature = "fusion-preview")]
            if let Some(notice) = notice
                && !self.record.history.fusion_notices.contains(&notice)
            {
                self.record.history.fusion_notices.push(notice);
            }
        }
        self.record.save(&self.services.root)?;
        result.map_err(|error| {
            if tool_budget && interrupted_session.is_some() {
                let detail = format!(
                    "{error}。已保留工具历史，请在新进程中用 --resume {} 打开会话后自行继续。",
                    self.record.id
                );
                error.context(detail)
            } else if interrupted_session.is_some() {
                let detail = format!("{error}。已保留 Copilot 会话，可在本会话发送“继续”。");
                error.context(detail)
            } else {
                error
            }
        })?;
        ensure!(
            !incomplete,
            "{} 已保留本次 Copilot 会话，未自动重试。",
            crate::metrics::EMPTY_TURN
        );
        // Do not publish a Fusion draft or announce a successful reroute
        // until SDK completion, subscription usage and persistence all agree.
        #[cfg(feature = "fusion-preview")]
        if fusion && !compact {
            if let Some(caption) = successor {
                let _ = events.send(Event::Text(caption));
            }
            if let Some(offer) = review_offer {
                let _ = events.send(Event::Text(offer.hint()));
                self.review_offer = Some(offer);
            }
            let _ = events.send(Event::Text(turn.answer.clone()));
        }
        Ok(turn)
    }
    async fn native_turn(
        &mut self,
        selection: (Source, &Profile),
        input: TurnInput<'_>,
        attachments: Vec<Attachment>,
        events: &Events,
        turn: &mut Turn,
        #[cfg(feature = "fusion-preview")] recovery: Option<crate::fusion::Recovery>,
    ) -> Result<String> {
        let (source, p) = selection;
        let prompt = input.prompt;
        let compact = input.action == Action::Compact;
        let services = self.services.clone();
        let (catalog, client, adapter, mode) = match source {
            Source::ChatGpt => {
                let agent = services.agent(&p.selected.model).await?;
                (
                    &agent.catalog,
                    &agent.client,
                    Some(&agent.adapter),
                    Mode::Plan,
                )
            }
            Source::Copilot => {
                let (catalog, client) = services.github.get().context("请先登录 GitHub Copilot")?;
                (catalog, client, None, Mode::Copilot)
            }
        };
        ensure!(
            github_identity(client).await? == catalog.account,
            "GitHub 登录已变化，请重开会话"
        );
        let model = &p.selected.model;
        let branch = format!("{}/{model}", source.id());
        let key = format!("{branch}/{}/{}", p.selected.effort, p.selected.context);
        #[cfg(feature = "fusion-preview")]
        let follow_up = recovery.is_some();
        #[cfg(feature = "fusion-preview")]
        if follow_up {
            ensure!(
                self.native.as_ref().is_some_and(|(k, _)| *k == key),
                "原 Fusion 会话已改变，已停止重排"
            );
        }
        #[cfg(not(feature = "fusion-preview"))]
        let follow_up = false;
        let warm = self.native.as_ref().is_some_and(|(k, s)| {
            *k == key && self.record.history.native_session.as_deref() == Some(s.id().as_str())
        });
        if !follow_up && !warm {
            if let Some((_, s)) = self.native.take() {
                let _ = s.disconnect().await;
            }
            let history = &self.record.history;
            let resume =
                history.branch.as_ref() == Some(&branch) && history.native_session.is_some();
            if resume {
                ensure!(
                    history
                        .agent_owner
                        .as_ref()
                        .is_none_or(|o| o == &catalog.account),
                    "原生 Agent 登录已改变，停止恢复"
                );
            }
            let id = if resume {
                history.native_session.clone().unwrap_or_default()
            } else {
                Uuid::new_v4().to_string()
            };
            let session = self
                .controls
                .open(client, &self.record.cwd, &id, p, mode, resume)
                .await?;
            if !resume && !history.visible.is_empty() {
                session
                    .rpc()
                    .history()
                    .import_conversation(serde_json::from_value(history.import())?)
                    .await
                    .context("无法导入可见历史，未发送新消息")?;
            }
            self.native = Some((key, session));
        }
        let (_, session) = self.native.as_ref().context("Copilot 尚未就绪")?;
        #[cfg(feature = "fusion-preview")]
        let route = if adapter.is_some() && crate::fusion::tier(model).is_some() {
            let models = &services.plans.get().context("ChatGPT 目录不可用")?.0.models;
            let mut f = crate::fusion::SessionRoute::new(
                p,
                models,
                prompt,
                compact,
                &self.record.history,
                events.clone(),
                recovery,
            )?;
            if let Err(error) = f
                .configure(session, &mut self.retracted_before_switch)
                .await
            {
                if warm
                    && !follow_up
                    && !self.dispatch_started
                    && error.is::<crate::fusion::ModelReadRejected>()
                {
                    return Err(BeforeDispatchRejected(error).into());
                }
                return Err(error);
            }
            Some(Arc::new(f))
        } else {
            None
        };
        #[cfg(feature = "fusion-preview")]
        let buffered = route.is_some();
        #[cfg(all(test, feature = "fusion-preview"))]
        if let Some(f) = &route {
            *f.deny_once.lock() = self.deny_once.take();
        }
        #[cfg(not(feature = "fusion-preview"))]
        let buffered = false;
        if let Some(adapter) = adapter {
            let router = services.plans.get().context("请先连接 ChatGPT")?.1.clone();
            self.lease = Some(
                adapter
                    .bind(
                        session.id().as_str(),
                        crate::adapter::Binding {
                            conversation: &self.record.id,
                            profile: p,
                            router,
                            events: events.clone(),
                            previous: self.branch.prefix.clone(),
                            #[cfg(feature = "fusion-preview")]
                            fusion: route.clone(),
                        },
                    )
                    .map_err(BeforeDispatchRejected)?,
            );
        }
        // 在首次派发前取消没有写入 SDK 消息；重排时不能重置这一标记。
        self.dispatch_started = true;
        #[cfg(feature = "fusion-preview")]
        {
            self.review_offer = None;
        }
        self.record.history.agent_owner = Some(catalog.account.clone());
        let mut rx = session.subscribe();
        if compact {
            let _ = events.send(Event::Activity("Copilot 正在压缩上下文".into()));
            self.record.native_usage = None;
            let compact = async { session.rpc().history().compact().await };
            tokio::pin!(compact);
            let mut live = true;
            let result = loop {
                tokio::select! {
                    biased;
                    event = rx.recv(), if live => match event {
                        Ok(e) if e.event_type == "session.usage_info" && e.agent_id.as_deref().is_none_or(str::is_empty) => {
                            observe_usage(e.data, &mut self.record, events);
                        }
                        Ok(_) => (),
                        Err(_) => live = false,
                    },
                    result = &mut compact => break result,
                }
            }.map_err(|_| anyhow::anyhow!("Copilot 无法生成压缩摘要"))?;
            if source == Source::Copilot {
                turn.submitted += 1;
            }
            turn.answer = if result.success {
                format!(
                    "Copilot 已压缩上下文，减少 {} 条消息、{} 个令牌。",
                    result.messages_removed, result.tokens_removed
                )
            } else {
                "Copilot 本次未压缩上下文。".to_owned()
            };
            let _ = events.send(Event::Text(turn.answer.clone()));
            update_context(session, &mut self.record).await;
            return Ok(session.id().to_string());
        }
        let start = Instant::now();
        let mut last_message = String::new();
        let mut calls = HashMap::new();
        let mut completed_calls = std::collections::HashSet::new();
        // Consume the SDK's existing stream. Never collect the arguments
        // here: patches and command lines can be large and sensitive.
        let mut inputs = HashMap::new();
        let mut thinking = false;
        // Keep Copilot's own correlated completion (including tools and
        // background work). A long productive turn has no wall-clock cap.
        // User cancellation and the transport idle timeout remain independent.
        let mut message = MessageOptions::new(prompt)
            .with_wait_timeout(Duration::MAX)
            .with_attachments(attachments);
        #[cfg(feature = "fusion-preview")]
        if let Some(fusion) = &route {
            message = fusion.prepare_message(message);
        }
        if let Some(lease) = &mut self.lease {
            if let Some(tag) = &message.client_turn_id {
                lease.client_turn_id.clone_from(tag);
            } else {
                message = message.with_client_turn_id(&lease.client_turn_id);
            }
        }
        let request = async {
            #[cfg(feature = "fusion-preview")]
            if let Some(f) = &route {
                return f.dispatch(session, message, prompt).await;
            }
            session.send_and_wait(message).await
        };
        tokio::pin!(request);
        if source == Source::Copilot {
            turn.submitted += 1;
        }
        let mut live = true;
        // send_and_wait can settle before the background summary. Keep the
        // same subscription binding alive until the SDK has its checkpoint.
        let mut summarizing = false;
        let mut empty_turn = false;
        let mut response = None;
        let result = loop {
            tokio::select! {
                biased;
                event=rx.recv(),if live=>{
                    let Ok(e)=event else{live=false; summarizing=false; if let Some(r)=response.take(){break r;} continue;};
                    let data=e.data;
                    #[cfg(feature="fusion-preview")]
                    if let Some(fusion)=&route {
                        fusion.observe(&e.event_type,&data);
                    }
                    let root = e.agent_id.as_deref().is_none_or(str::is_empty);
                    let id=data["toolCallId"].as_str().unwrap_or_default().to_string();
                    // Runtime can replay the draft's tool events while
                    // reconciling a failed repair. Do not replay them in AHP.
                    if buffered && completed_calls.contains(&id)
                        && matches!(e.event_type.as_str(),"assistant.tool_call_delta"|"tool.execution_start"|"tool.execution_complete"){
                        continue;
                    }
                    let elapsed=start.elapsed().as_millis() as u64;
                    match e.event_type.as_str(){
                        "session.compaction_start"=>{
                            summarizing=true;
                            let _=events.send(Event::Activity("Copilot 正在自动压缩上下文".into()));
                        }
                        "session.compaction_summarized"|"session.compaction_complete"=>{
                            summarizing=false;
                            let message=if data["success"]==false {"Copilot 本次未完成压缩"}
                                else if e.event_type=="session.compaction_summarized" {"Copilot 已生成上下文摘要"}
                                else {"Copilot 已完成上下文压缩"};
                            let _=events.send(Event::Activity(message.into()));
                        }
                        "session.usage_info" if root=>observe_usage(data, &mut self.record, events),
                        "session.error" if root && data["errorCode"]=="empty_turn"=>empty_turn=true,
                        "assistant.message_delta" if root && !buffered=>{
                            if let Some(text)=data["deltaContent"].as_str().filter(|s|!s.is_empty()){
                                turn.answer.push_str(text);
                                self.delivered_text=events.send(Event::Text(text.to_owned())).is_ok();
                            }
                        }
                        "assistant.message" if root=>last_message=data["content"].as_str().unwrap_or_default().to_string(),
                        "assistant.reasoning_delta" if source==Source::Copilot && root && !thinking=>{
                            // Copilot owns the model. Display its activity,
                            // without guessing a vendor's raw reasoning format.
                            thinking=true;
                            let _=events.send(Event::Thinking);
                        }
                        "assistant.reasoning" if source==Source::Copilot && root && thinking=>{
                            thinking=false;
                            let _=events.send(Event::ThinkingDone);
                        }
                        "assistant.tool_call_delta" if !id.is_empty() && !calls.contains_key(&id)=>{
                            let (start, last, bytes, name) = inputs.entry(id.clone()).or_insert((elapsed, None, 0usize, "Copilot".to_string()));
                            if let Some(n) = data["toolName"].as_str().filter(|s|!s.is_empty() && *s!=name) {
                                *name=n.into();
                            }
                            *bytes+=data["inputDelta"].as_str().map_or(0,str::len);
                            if last.is_none_or(|t|elapsed-t>=1000){
                                let _=events.send(Event::ToolInput{id,name:name.clone(),bytes:*bytes,ms:elapsed-*start});
                                *last=Some(elapsed);
                            }
                        }
                        "tool.execution_start"=>{
                            inputs.remove(&id);
                            calls.insert(id.clone(),(Instant::now(),root));
                            let _=events.send(Event::ToolStart{id,name:data["toolName"].as_str().unwrap_or("Copilot").into()});
                        }
                        "tool.execution_complete"=>{
                            if buffered && !id.is_empty(){completed_calls.insert(id.clone());}
                            let started=calls.remove(&id);
                            self.completed_tool|=root && !id.is_empty() && data["success"]==true && matches!(started,Some((_,true)));
                            let ms=started.map(|(s,_)|s.elapsed().as_millis() as u64).unwrap_or(0);
                            turn.tool_ms+=ms;
                            let _=events.send(Event::ToolEnd{id,ok:data["success"]==true,ms});
                        }
                        "assistant.usage" if root=>{
                            if let Some(n)=data["maxPromptTokens"].as_u64(){
                                self.record.confirmed_budget=Some(n);
                                let _=events.send(Event::Budget(n));
                            }
                            if source==Source::ChatGpt{continue}
                            let tokens=Tokens{input:data["inputTokens"].as_u64(),output:data["outputTokens"].as_u64(),
                                cached:data["cacheReadTokens"].as_u64(),written:data["cacheWriteTokens"].as_u64(),
                                reasoning:data["reasoningTokens"].as_u64()};
                            let ms=|key:&str|data[key].as_f64().filter(|v|v.is_finite() && *v>=0.).map(|v|v.round() as u64);
                            let report=Report{tokens,total_ms:ms("duration").unwrap_or_default(),first_text_ms:ms("outputTtftMs"),
                                first_delta_ms:ms("timeToFirstTokenMs"),prefix:"GitHub Copilot · SDK 上报".into(),..Default::default()};
                            let _=events.send(Event::Usage{session:session.id().to_string(),main:true,report:Box::new(report.clone())});
                            turn.reports.push(report);
                        }
                        _=>{}
                    }
                }
                result=&mut request,if response.is_none()=>{
                    if result.is_err(){break result;}
                    response=Some(result);
                },
            }
            if !summarizing && let Some(r) = response.take() {
                break r;
            }
        };
        #[cfg(feature = "fusion-preview")]
        if let Some(fusion) = &route {
            while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                fusion.observe(&e.event_type, &e.data);
            }
            if result.is_ok() {
                fusion.verify_result()?
            }
        }
        let reply = result.map_err(|e| {
            if !e.is_transport_failure()
                && (empty_turn
                    || e.to_string()
                        .to_lowercase()
                        .contains("no response was returned"))
            {
                return anyhow::Error::new(NoReply);
            }
            let reason = if e.is_transport_failure() {
                "Copilot Runtime 连接中断，已停止"
            } else if matches!(
                e.kind(),
                copilot_sdk::ErrorKind::Session(copilot_sdk::SessionErrorKind::Timeout(_))
            ) {
                "Copilot 等待最终回答超时"
            } else {
                "Copilot Agent 提前结束，未完成回答"
            };
            anyhow::anyhow!("{} · {reason} · 未切换订阅", source.title())
        })?;
        if turn.answer.is_empty() {
            turn.answer = reply
                .as_ref()
                .and_then(|v| v.data["content"].as_str())
                .unwrap_or(&last_message)
                .to_string();
            if turn.answer.trim().is_empty() {
                return Err(NoReply.into());
            }
            if !buffered {
                self.delivered_text = events.send(Event::Text(turn.answer.clone())).is_ok();
            }
        }
        update_context(session, &mut self.record).await;
        Ok(session.id().to_string())
    }
}

fn observe_usage(data: serde_json::Value, record: &mut Record, events: &Events) {
    if let Ok(info) =
        serde_json::from_value::<copilot_sdk::session_events::SessionUsageInfoData>(data)
        && info.token_limit > 0
        && info.current_tokens >= 0
        && info.messages_length >= 0
    {
        record.native_usage = Some(info.clone());
        let _ = events.send(Event::Context(info));
    }
}

async fn update_context(session: &Session, record: &mut Record) {
    // Keep numbers only. The detailed attribution can contain filenames,
    // prompt data, agent names and other private metadata.
    record.native_context = None;
    if let Ok(Ok(result)) = tokio::time::timeout(
        Duration::from_secs(2),
        session.rpc().metadata().get_context_attribution(),
    )
    .await
        && let Some(c) = result.context_attribution
    {
        record.native_context = Some(storage::NativeContext {
            used: c.total_tokens,
            limit: c.prompt_token_limit,
            threshold: c.compaction_threshold,
            compactions: c.compactions.count,
        });
    }
}
