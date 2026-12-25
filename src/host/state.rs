use super::worker::Job;
use super::*;
use crate::permission::display;
use ahp::{
    ahp_types::actions::StateAction,
    reducers::{ReduceOutcome, apply_action_to_chat},
};
use anyhow::bail;
use std::time::Instant;

impl Host {
    pub(super) fn restore(&self) -> Result<()> {
        for record in self.services.records()? {
            if record.cwd != self.services.cwd || self.services.selected(&record).is_err() {
                continue;
            }
            let id = record.id.clone();
            if self.store.lock().rooms.contains_key(&id) {
                continue;
            }
            self.add_room(&id, Some(record), approvals::Approval::default(), vec![])?;
        }
        Ok(())
    }
    fn add_room(
        &self,
        id: &str,
        record: Option<Record>,
        approval: approvals::Approval,
        protected: Vec<approvals::SensitiveLocation>,
    ) -> Result<()> {
        let resource = uri("session", id);
        let chat_uri = uri("chat", id);
        let mut turns = vec![];
        let mut used = HashSet::new();
        let mut title = "新会话".to_string();
        let mut model = None;
        let mut modified = now();
        let mut meta = json!({});
        if let Some(r) = &record {
            let (source, p) = self.services.selected(r)?;
            let mut config = json!({});
            if p.effort.is_some() {
                config["thinkingLevel"] = p.selected.effort.into();
            }
            if source == Source::ChatGpt {
                config["contextSize"] = p.selected.context.into();
            }
            model = Some(json!({"id":label(source,&p.selected.model),"config":config}));
            if let Some(first) = r.history.visible.first() {
                title = short_title(&first.prompt);
            }
            if r.history.native_session.is_some()
                && let Some(info) = &r.native_usage
            {
                meta["copilot.usageInfo"] = serde_json::to_value(info)?;
            }
            for pair in &r.history.visible {
                used.insert(pair.id.clone());
                modified = jiff::Timestamp::from_second(pair.time as i64)?.to_string();
                let mut parts = vec![];
                if !pair.answer.is_empty() {
                    parts.push(json!({"kind":"markdown","id":format!("part-{}",pair.id),"content":pair.answer}));
                }
                if pair.incomplete {
                    let message = if pair.interrupted {
                        "订阅流中断，未自动重试。已保留 Copilot 会话，可发送“继续”。"
                    } else {
                        crate::metrics::EMPTY_TURN
                    };
                    parts.push(
                        json!({"kind":"error","error":{"errorType":"provider","message":message}}),
                    );
                }
                turns.push(json!({"id":pair.id,"startedAt":modified,
                    "message":{"text":pair.prompt,"origin":{"kind":"user"},"model":{"id":format!("{}:{}",pair.source,pair.model)}},
                    "responseParts":parts,"state":if pair.incomplete {"error"} else {"complete"}}));
            }
        }
        let summary = json!({"provider":PROVIDER,"title":title,"status":1,"resource":resource,"createdAt":modified,
            "modifiedAt":modified,"workingDirectories":[self.dir],"defaultChat":chat_uri,
            "chats":[{"title":title,"resource":chat_uri,"status":1}]});
        // VS Code hydrates its model picker from ChatState.draft.model,
        // including the empty session seeded by the preview launcher. Never
        // restore user input into the editor or synthesize a submitted turn.
        let draft = model
            .as_ref()
            .map(|model| json!({"text":"","origin":{"kind":"user"},"model":model}));
        let chat: ChatState =
            serde_json::from_value(json!({"resource":chat_uri,"title":title,"status":1,
            "modifiedAt":modified,"turns":turns,"draft":draft,"workingDirectories":[self.dir],
            "config":{"values":approval.values()}}))?;
        let mut store = self.store.lock();
        approval.check(store.restricted)?;
        ensure!(!store.rooms.contains_key(id), "会话已存在");
        store.rooms.insert(
            id.into(),
            Room {
                chat,
                meta,
                summary: summary.clone(),
                model,
                record,
                approval,
                protected,
                conversation: None,
                active: None,
                used,
            },
        );
        self.notify(
            "root/sessionAdded",
            json!({"channel":ROOT,"summary":summary}),
        );
        Ok(())
    }
    pub(super) fn create(&self, params: &Value) -> Result<()> {
        ensure!(params["provider"] == PROVIDER, "未知 Agent Host 提供商");
        self.verify_dir(&params["workingDirectories"])?;
        let id = id_for(
            params["channel"].as_str().context("缺少会话标识")?,
            "session",
        )?;
        self.add_room(
            id,
            None,
            approvals::Approval::requested(&params["config"])?,
            approvals::locations(&params["config"])?,
        )
    }
    pub(super) fn snapshot(&self, channel: &str) -> Result<Value> {
        if channel == ROOT {
            let mut state = self.root();
            let store = self.store.lock();
            state["activeSessions"] = store.rooms.len().into();
            return Ok(json!({"resource":channel,"fromSeq":store.seq,"state":state}));
        }
        let store = self.store.lock();
        let state = if channel.starts_with("ahp-session:") {
            let id = id_for(channel, "session")?;
            let room = store.rooms.get(id).context("找不到会话")?;
            let summary = &room.summary;
            json!({"title":summary["title"],"provider":PROVIDER,"workingDirectories":[self.dir],"_meta":room.meta,
                "status":summary["status"],"lifecycle":"ready","activeClients":[],"defaultChat":uri("chat",id),
                "chats":[{"resource":uri("chat",id),"title":summary["title"],"status":summary["status"],
                    "activity":room.chat.activity,"modifiedAt":summary["modifiedAt"]}],
                    "activity":room.chat.activity,"config":room.approval.config(store.restricted,&room.protected)})
        } else {
            let id = id_for(channel, "chat")?;
            let room = store.rooms.get(id).context("找不到会话对话")?;
            serde_json::to_value(&room.chat)?
        };
        Ok(json!({"resource":channel,"state":state,"fromSeq":store.seq}))
    }
    pub(super) fn list(&self) -> Value {
        let mut summaries: Vec<_> = self
            .store
            .lock()
            .rooms
            .values()
            .map(|r| r.summary.clone())
            .collect();
        summaries.sort_by(|a, b| b["modifiedAt"].as_str().cmp(&a["modifiedAt"].as_str()));
        json!({"items":summaries})
    }
    pub(super) fn emit_locked(
        &self,
        store: &mut Store,
        channel: &str,
        action: Value,
        origin: Option<Value>,
        reject: Option<&str>,
    ) {
        store.seq += 1;
        let mut params = json!({"channel":channel,"action":action,"serverSeq":store.seq});
        if let Some(v) = origin {
            params["origin"] = v;
        }
        if let Some(reason) = reject {
            params["rejectionReason"] = reason.into();
        }
        self.notify("action", params);
    }
    pub(super) fn chat_locked(
        &self,
        store: &mut Store,
        id: &str,
        action: Value,
        origin: Option<Value>,
    ) -> Result<()> {
        let room = store.rooms.get_mut(id).context("未知会话")?;
        let decoded: StateAction =
            serde_json::from_value(action.clone()).context("AHP 操作格式不正确")?;
        match apply_action_to_chat(&mut room.chat, &decoded) {
            ReduceOutcome::Invalid(_) | ReduceOutcome::OutOfScope => bail!("无效的对话操作"),
            _ => {}
        }
        self.emit_locked(store, &uri("chat", id), action, origin, None);
        Ok(())
    }
    pub(super) fn action(&self, id: &str, action: Value) -> Result<()> {
        let mut store = self.store.lock();
        if let Some(turn) = action["turnId"].as_str() {
            ensure!(
                store
                    .rooms
                    .get(id)
                    .and_then(|r| r.active.as_ref())
                    .is_some_and(|r| r.id == turn),
                "本轮已结束"
            );
        }
        self.chat_locked(&mut store, id, action, None)
    }
    /// VS Code observes session metadata both live and on reconnect. AHP
    /// replaces the complete metadata object, so preserve unrelated keys.
    pub(super) fn context(
        &self,
        id: &str,
        turn: &str,
        info: Option<copilot_sdk::session_events::SessionUsageInfoData>,
    ) -> Result<()> {
        let mut store = self.store.lock();
        let room = store.rooms.get_mut(id).context("未知会话")?;
        if !room
            .active
            .as_ref()
            .is_some_and(|a| a.id == turn && !a.cancel.is_cancelled())
        {
            return Ok(());
        }
        let key = "copilot.usageInfo";
        let mut meta = room.meta.clone();
        if let Some(info) = info {
            meta[key] = serde_json::to_value(info)?;
        } else if let Some(map) = meta.as_object_mut() {
            map.remove(key);
        }
        if meta != room.meta {
            room.meta = meta.clone();
            self.emit_locked(
                &mut store,
                &uri("session", id),
                json!({"type":"session/metaChanged","_meta":meta}),
                None,
                None,
            );
        }
        Ok(())
    }
    pub(super) fn status(&self, id: &str, status: u32) {
        let mut store = self.store.lock();
        let Some(room) = store.rooms.get_mut(id) else {
            return;
        };
        let modified = now();
        room.chat.status = status;
        room.chat.modified_at = modified.clone();
        room.summary["modifiedAt"] = modified.clone().into();
        room.summary["status"] = status.into();
        room.summary["chats"][0]["status"] = status.into();
        let changes = json!({"status":status,"modifiedAt":modified});
        self.emit_locked(
            &mut store,
            &uri("session", id),
            json!({"type":"session/chatUpdated","chat":uri("chat",id),"changes":changes}),
            None,
            None,
        );
        self.notify(
            "root/sessionSummaryChanged",
            json!({"channel":ROOT,"session":uri("session",id),"changes":changes}),
        );
    }
    pub(super) fn activity(&self, id: &str, turn: &str, text: Option<&str>) -> Result<()> {
        let mut store = self.store.lock();
        let room = store.rooms.get_mut(id).context("未知会话")?;
        if room.active.as_ref().is_none_or(|a| a.id != turn)
            || room.chat.activity.as_deref() == text
        {
            return Ok(());
        }
        room.summary["activity"] = json!(text);
        room.summary["chats"][0]["activity"] = json!(text);
        self.chat_locked(
            &mut store,
            id,
            json!({"type":"chat/activityChanged","activity":text}),
            None,
        )?;
        self.emit_locked(
            &mut store,
            &uri("session", id),
            json!({"type":"session/activityChanged","activity":text}),
            None,
            None,
        );
        self.emit_locked(
            &mut store,
            &uri("session", id),
            json!({"type":"session/chatUpdated","chat":uri("chat",id),"changes":{"activity":text}}),
            None,
            None,
        );
        self.notify(
            "root/sessionSummaryChanged",
            json!({"channel":ROOT,"session":uri("session",id),"changes":{"activity":text}}),
        );
        Ok(())
    }
    pub(super) fn dispatch(
        self: &Arc<Self>,
        client: &str,
        params: Value,
        blocked: bool,
    ) -> Result<()> {
        let channel = params["channel"].as_str().context("缺少目标通道")?;
        let seq = params["clientSeq"].as_i64().context("缺少客户端序号")?;
        let origin = json!({"clientId":client,"clientSeq":seq});
        let action = &params["action"];
        if channel == ROOT {
            // On connect VS Code mirrors local settings to every host. This
            // host declares no mutable root settings. Echo only enforced
            // values, never relay paths, MCP definitions or account data.
            ensure!(
                action["type"] == "root/configChanged",
                "不支持此宿主配置操作"
            );
            let patch = action["config"].as_object().context("宿主配置格式无效")?;
            if patch
                .get("autoApprovePolicyRestricted")
                .is_some_and(|v| v != false)
            {
                self.reset_approvals(true);
            }
            let restricted = self.store.lock().restricted;
            let mut effective = json!({});
            for (name, value) in [
                ("telemetryLevel", json!("off")),
                ("disableRepoInfoTelemetry", json!(true)),
                ("terminalAutoApproveEnabled", json!(false)),
                ("autoApprovePolicyRestricted", json!(restricted)),
            ] {
                if patch.contains_key(name) {
                    effective[name] = value;
                }
            }
            self.emit_locked(
                &mut self.store.lock(),
                channel,
                json!({"type":"root/configChanged","config":effective}),
                Some(origin),
                None,
            );
            return Ok(());
        }
        let result = if blocked && !matches!(action["type"].as_str(), Some("chat/turnCancelled")) {
            Err(anyhow::anyhow!(
                "此客户端要求宿主不支持的托管权限，已停用发送和授权"
            ))
        } else {
            self.handle(channel, action.clone(), &origin)
        };
        if let Err(e) = &result {
            self.emit_locked(
                &mut self.store.lock(),
                channel,
                action.clone(),
                Some(origin),
                Some(&e.to_string()),
            );
        }
        result
    }
    fn handle(self: &Arc<Self>, channel: &str, mut a: Value, origin: &Value) -> Result<()> {
        let name = a["type"].as_str().context("缺少操作类型")?.to_string();
        let chat = channel.starts_with("ahp-chat:");
        let id = id_for(channel, if chat { "chat" } else { "session" })?;
        let mut store = self.store.lock();
        if matches!(
            (chat, name.as_str()),
            (true, "chat/configChanged") | (false, "session/configChanged")
        ) {
            return self.set_approval(&mut store, id, chat, &a, Some(origin));
        }
        let room = store.rooms.get_mut(id).context("会话不存在")?;
        match (chat, name.as_str()) {
            (true, "chat/turnStarted") => {
                ensure!(room.active.is_none(), "上一轮仍在执行");
                let turn = a["turnId"]
                    .as_str()
                    .filter(|v| !v.is_empty() && v.len() <= 256)
                    .context("无效的轮次标识")?
                    .to_owned();
                ensure!(!room.used.contains(&turn), "已处理本轮，未重复提交");
                let message = a["message"].clone();
                ensure!(
                    message["origin"]["kind"] == "user",
                    "仅接受用户主动发送的消息"
                );
                let prompt = message["text"].as_str().context("缺少消息")?;
                ensure!(!prompt.trim().is_empty(), "请输入任务");
                let model = message
                    .get("model")
                    .filter(|m| !m.is_null())
                    .cloned()
                    .or_else(|| room.model.clone());
                if a["startedAt"].is_null() {
                    a["startedAt"] = now().into();
                }
                let cancel = self.stop.child_token();
                let first = room.used.is_empty();
                self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
                let room = store.rooms.get_mut(id).unwrap();
                room.used.insert(turn.clone());
                room.active = Some(Active {
                    id: turn.clone(),
                    cancel: cancel.clone(),
                    approvals: HashMap::new(),
                    inputs: HashMap::new(),
                });
                let job = Job {
                    host: self.clone(),
                    id: id.into(),
                    turn,
                    cancel,
                    message: message.clone(),
                    model,
                    previous: room.conversation.take(),
                    record: room.record.take(),
                    started: Instant::now(),
                };
                if first {
                    let title = short_title(prompt);
                    room.summary["title"] = title.clone().into();
                    room.summary["chats"][0]["title"] = title.clone().into();
                    room.chat.title = title.clone();
                    self.emit_locked(
                        &mut store,
                        &uri("session", id),
                        json!({"type":"session/titleChanged","title":title}),
                        None,
                        None,
                    );
                    self.notify("root/sessionSummaryChanged",json!({"channel":ROOT,"session":uri("session",id),"changes":{"title":title}}));
                }
                drop(store);
                self.status(id, 8);
                tokio::spawn(job.run());
                return Ok(());
            }
            (true, "chat/turnCancelled") => {
                let active = room.active.as_mut().context("当前没有执行中的任务")?;
                ensure!(a["turnId"] == active.id, "轮次不符");
                if a["duration"].is_null() {
                    a["duration"] = 0.into();
                }
                self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
                if let Some(active) = store.rooms.get(id).and_then(|r| r.active.as_ref()) {
                    active.cancel.cancel();
                }
                return Ok(());
            }
            (true, "chat/toolCallConfirmed") => {
                let active = room.active.as_mut().context("当前没有待批准操作")?;
                ensure!(a["turnId"] == active.id, "轮次不符");
                let key = a["toolCallId"]
                    .as_str()
                    .context("缺少工具调用 ID")?
                    .to_owned();
                ensure!(
                    a["editedToolInput"].is_null(),
                    "无法批准修改后的工具参数，请拒绝并重新请求"
                );
                let approve = a["approved"].as_bool().context("缺少明确审批结果")?;
                ensure!(
                    !active.cancel.is_cancelled() && active.approvals.contains_key(&key),
                    "审批已失效"
                );
                self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
                let tx = store
                    .rooms
                    .get_mut(id)
                    .and_then(|r| r.active.as_mut())
                    .and_then(|a| a.approvals.remove(&key))
                    .context("审批已失效")?;
                let _ = tx.send(approve);
                return Ok(());
            }
            (true, "chat/inputCompleted") => {
                let active = room.active.as_mut().context("响应已失效")?;
                let key = a["requestId"].as_str().context("缺少问题标识")?.to_owned();
                let answer = if a["response"] == "accept" {
                    a["answers"]["answer"]["value"]["value"]
                        .as_str()
                        .map(str::to_owned)
                } else {
                    None
                };
                ensure!(
                    !active.cancel.is_cancelled() && active.inputs.contains_key(&key),
                    "问题已结束"
                );
                self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
                let _ = store
                    .rooms
                    .get_mut(id)
                    .and_then(|r| r.active.as_mut())
                    .and_then(|a| a.inputs.remove(&key))
                    .context("问题已结束")?
                    .send(answer);
                return Ok(());
            }
            (true, "chat/inputAnswerChanged" | "chat/isReadChanged" | "chat/draftChanged") => {}
            (false, "session/titleChanged") => {
                let title = short_title(a["title"].as_str().context("缺少标题")?);
                room.summary["title"] = title.clone().into();
                room.chat.title = title;
            }
            (
                false,
                "session/isReadChanged" | "session/activeClientSet" | "session/activeClientRemoved",
            ) => {}
            _ => bail!("当前宿主不支持此操作"),
        }
        if chat {
            self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
        } else {
            self.emit_locked(&mut store, channel, a, Some(origin.clone()), None);
        }
        Ok(())
    }
}
fn short_title(text: &str) -> String {
    display(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(60)
        .collect()
}

#[cfg(all(test, feature = "fusion-preview"))]
#[test]
fn restored_rooms_have_separate_model_selections_and_empty_input() -> Result<()> {
    use crate::support::{Fake, models};
    let cwd = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let mut entries = models()?;
    entries.retain(|m| m.slug == "gpt-6.3-astra");
    crate::fusion::advertise(
        &mut entries,
        &json!({"tiers":[{"fusionTier":"high","status":{"enabled":true}}]}),
    );
    let fake = Arc::new(Fake::default());
    let service = Arc::new(Services::offline(
        state.path(),
        cwd.path(),
        entries,
        fake.clone(),
        1,
    ));
    let catalog = service.ready(Source::ChatGpt).unwrap();
    let mut sessions = Vec::new();
    for (name, window, effort) in [
        ("@fusion-high", "272000", "auto"),
        ("gpt-6.3-astra", "872000", "low"),
    ] {
        let p = catalog.choose(Some(name), Some(window), Some(effort))?;
        let record = service.new_record(Source::ChatGpt, &p)?;
        record.save(state.path())?;
        sessions.push((record.id, name, p));
    }
    let host = Host::new(service, Default::default())?;
    for (id, name, p) in sessions {
        let chat = host.snapshot(&uri("chat", &id))?;
        let state = &chat["state"];
        let _: ChatState = serde_json::from_value(state.clone())?;
        ensure!(state["turns"] == json!([]) && state["draft"]["text"] == "");
        let selected = &state["draft"]["model"];
        ensure!(selected["id"] == format!("chatgpt:{name}"));
        ensure!(selected["config"]["contextSize"] == p.selected.context);
        ensure!(selected["config"]["thinkingLevel"].as_str() == p.effort.as_deref());
    }
    ensure!(fake.log.lock().is_empty());
    Ok(())
}
