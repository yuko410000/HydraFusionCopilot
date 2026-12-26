use super::worker::Job;
use super::*;
use crate::permission::display;
use ahp::{
    ahp_types::actions::StateAction,
    ahp_types::state::{ResponsePart, SessionStatus},
    reducers::{ReduceOutcome, apply_action_to_chat},
};
use anyhow::bail;
use std::time::Instant;

fn own_client(value: &Value, client: &str) -> Result<SessionActiveClient> {
    let entry: SessionActiveClient =
        serde_json::from_value(value.clone()).context("活动客户端格式无效")?;
    ensure!(entry.client_id == client, "只能更新当前客户端的成员信息");
    Ok(entry)
}

impl Host {
    pub(super) fn restore(&self) -> Result<()> {
        for record in self.services.records()? {
            if record.cwd != self.services.cwd || self.services.owner(&record).is_err() {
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
        self.add_room_with_member(id, record, approval, protected, None)
    }
    fn add_room_with_member(
        &self,
        id: &str,
        record: Option<Record>,
        approval: approvals::Approval,
        protected: Vec<approvals::SensitiveLocation>,
        member: Option<SessionActiveClient>,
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
            self.services.owner(r)?;
            if let Ok((source, p)) = self.services.selected(r) {
                let mut config = json!({});
                if p.effort.is_some() {
                    config["thinkingLevel"] = p.selected.effort.into();
                }
                if source == Source::ChatGpt {
                    config["contextSize"] = p.selected.context.into();
                }
                model = Some(json!({"id":label(source,&p.selected.model),"config":config}));
            } else {
                eprintln!("原模型或档位已不可用，已恢复会话历史，请重新选择模型");
            }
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
        let status = if turns.last().is_some_and(|t| t["state"] == "error") {
            SessionStatus::Error
        } else {
            SessionStatus::Idle
        };
        let summary = json!({"provider":PROVIDER,"title":title,"status":status,"resource":resource,"createdAt":modified,
            "modifiedAt":modified,"workingDirectories":[self.dir],"defaultChat":chat_uri,
            "chats":[{"title":title,"resource":chat_uri,"status":status}]});
        // VS Code hydrates its model picker from ChatState.draft.model,
        // including the empty session seeded by the preview launcher. Never
        // restore user input into the editor or synthesize a submitted turn.
        let draft = model
            .as_ref()
            .map(|model| json!({"text":"","origin":{"kind":"user"},"model":model}));
        let chat: ChatState =
            serde_json::from_value(json!({"resource":chat_uri,"title":title,"status":status,
            "modifiedAt":modified,"turns":turns,"draft":draft,"workingDirectories":[self.dir],
            "config":{"values":approval.values()}}))?;
        let mut store = self.store.lock();
        if record.is_some() && store.rooms.contains_key(id) {
            return Ok(());
        }
        approval.check(store.restricted)?;
        ensure!(!store.rooms.contains_key(id), "会话已存在");
        let initial = member
            .as_ref()
            .map(|m| json!({"type":"session/activeClientSet","activeClient":m}));
        store.rooms.insert(
            id.into(),
            Room {
                chat,
                active_clients: member.into_iter().collect(),
                subscribers: HashMap::new(),
                independent_title: false,
                seeded_draft: draft.is_some(),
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
        if let Some(action) = initial {
            self.emit_locked(&mut store, &uri("session", id), action, None, None);
        }
        Ok(())
    }
    pub(super) fn create(&self, params: &Value, client: &str) -> Result<()> {
        ensure!(params["provider"] == PROVIDER, "未知 Agent Host 提供商");
        self.verify_dir(&params["workingDirectories"])?;
        let id = id_for(
            params["channel"].as_str().context("缺少会话标识")?,
            "session",
        )?;
        let member = params
            .get("activeClient")
            .filter(|v| !v.is_null())
            .map(|v| own_client(v, client))
            .transpose()?;
        self.add_room_with_member(
            id,
            None,
            approvals::Approval::requested(&params["config"])?,
            approvals::locations(&params["config"])?,
            member,
        )
    }

    pub(super) fn leave_sessions(
        &self,
        store: &mut Store,
        client: &str,
        leave: impl Fn(&str) -> bool,
    ) {
        let mut removed = vec![];
        for (id, room) in &mut store.rooms {
            if leave(id)
                && !room.subscribers.contains_key(client)
                && let Some(index) = room
                    .active_clients
                    .iter()
                    .position(|m| m.client_id == client)
            {
                room.active_clients.remove(index);
                removed.push(id.clone());
            }
        }
        for id in removed {
            self.emit_locked(
                store,
                &uri("session", &id),
                json!({"type":"session/activeClientRemoved","clientId":client}),
                None,
                None,
            );
        }
    }
    pub(super) fn snapshot(&self, channel: &str) -> Result<Value> {
        if channel == ROOT {
            return Ok(self.root_snapshot(|| self.agents()));
        }
        let store = self.store.lock();
        let state = if channel.starts_with("ahp-session:") {
            let id = id_for(channel, "session")?;
            let room = store.rooms.get(id).context("找不到会话")?;
            let summary = &room.summary;
            json!({"title":summary["title"],"provider":PROVIDER,"workingDirectories":[self.dir],"_meta":room.meta,
                "status":summary["status"],"lifecycle":"ready","activeClients":room.active_clients,"defaultChat":uri("chat",id),
                "chats":[chat_summary(room,id)],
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
        if origin.is_some() && matches!(decoded, StateAction::ChatDraftChanged(_)) {
            room.seeded_draft = false;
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
        self.context_locked(&mut store, id, info)
    }
    pub(super) fn context_locked(
        &self,
        store: &mut Store,
        id: &str,
        info: Option<copilot_sdk::session_events::SessionUsageInfoData>,
    ) -> Result<()> {
        let room = store.rooms.get_mut(id).context("未知会话")?;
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
                store,
                &uri("session", id),
                json!({"type":"session/metaChanged","_meta":meta}),
                None,
                None,
            );
        }
        Ok(())
    }
    fn notify_summary(&self, room: &Room, mut changes: Value) {
        changes["chats"] = room.summary["chats"].clone();
        changes["defaultChat"] = room.summary["defaultChat"].clone();
        self.notify(
            "root/sessionSummaryChanged",
            json!({"channel":ROOT,"session":room.summary["resource"],"changes":changes}),
        );
    }
    pub(super) fn status(&self, id: &str, turn: &str, status: u32) {
        let mut store = self.store.lock();
        let Some(active) = store.rooms.get(id).and_then(|r| r.active.as_ref()) else {
            return;
        };
        if active.id != turn
            || active.cancel.is_cancelled()
            || (status == SessionStatus::InProgress.bits()
                && (!active.inputs.is_empty() || !active.approvals.is_empty()))
        {
            return;
        }
        self.status_locked(
            &mut store,
            id,
            status,
            status == SessionStatus::InputNeeded.bits(),
        );
    }
    pub(super) fn status_locked(&self, store: &mut Store, id: &str, status: u32, clear_read: bool) {
        let Some(room) = store.rooms.get_mut(id) else {
            return;
        };
        // AHP 的低五位是活动状态，高位是会话与聊天各自的标志。
        let read = SessionStatus::IsRead.bits();
        let mask = 0x1f | if clear_read { read } else { 0 };
        let previous = room.summary["status"].as_u64().expect("会话状态为位集");
        let clear_chat_read = clear_read && room.chat.status & read != 0;
        let session = (previous & !u64::from(mask)) | u64::from(status);
        let modified = now();
        room.chat.status = (room.chat.status & !mask) | status;
        room.chat.modified_at = modified.clone();
        room.summary["modifiedAt"] = modified.clone().into();
        room.summary["status"] = session.into();
        room.summary["chats"][0]["status"] = room.chat.status.into();
        let changes = json!({"status":room.chat.status,"modifiedAt":modified});
        if clear_chat_read {
            self.emit_locked(
                store,
                &uri("chat", id),
                json!({"type":"chat/isReadChanged","isRead":false}),
                None,
                None,
            );
        }
        if clear_read && previous & u64::from(read) != 0 {
            self.emit_locked(
                store,
                &uri("session", id),
                json!({"type":"session/isReadChanged","isRead":false}),
                None,
                None,
            );
        }
        self.emit_locked(
            store,
            &uri("session", id),
            json!({"type":"session/chatUpdated","chat":uri("chat",id),"changes":changes}),
            None,
            None,
        );
        self.notify_summary(
            &store.rooms[id],
            json!({"status":session,"modifiedAt":modified}),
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
        let action = if let Some(text) = text {
            json!({"type":"session/chatUpdated","chat":uri("chat",id),"changes":{"activity":text}})
        } else {
            // AHP 1.1 的 chatUpdated 忽略 null；chatAdded 按同一 URI 替换完整摘要。
            json!({"type":"session/chatAdded","summary":chat_summary(&store.rooms[id], id)})
        };
        self.emit_locked(&mut store, &uri("session", id), action, None, None);
        self.notify_summary(&store.rooms[id], json!({"activity":text}));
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
                    cancellation: None,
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
                    self.rename_locked(&mut store, id, prompt, false, None);
                }
                self.status_locked(&mut store, id, SessionStatus::InProgress.bits(), true);
                drop(store);
                tokio::spawn(job.run());
                return Ok(());
            }
            (true, "chat/turnCancelled") => {
                let active = room.active.as_mut().context("当前没有执行中的任务")?;
                ensure!(a["turnId"] == active.id, "轮次不符");
                if a["duration"].is_null() {
                    a["duration"] = 0.into();
                }
                let _: StateAction =
                    serde_json::from_value(a.clone()).context("AHP 操作格式不正确")?;
                ensure!(active.cancellation.is_none(), "本轮正在取消");
                // 先通知任务停止，归还会话时才向订阅者发布终态。
                active.cancellation = Some((a, origin.clone()));
                active.cancel.cancel();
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
                ensure!(!active.cancel.is_cancelled(), "问题已结束");
                let input = active.inputs.get(&key).context("问题已结束")?;
                let request = room
                    .chat
                    .active_turn
                    .as_ref()
                    .filter(|turn| turn.id == active.id)
                    .and_then(|turn| {
                        turn.response_parts.iter().find_map(|part| match part {
                            ResponsePart::InputRequest(part)
                                if part.response.is_none() && part.request.id == key =>
                            {
                                Some(&part.request)
                            }
                            _ => None,
                        })
                    })
                    .context("问题已结束")?;
                if a["response"] == "accept"
                    && (a["answers"].is_null() || a["answers"].is_object())
                    && a["answers"].get("answer").is_none()
                    && let Some(synced) = request
                        .answers
                        .as_ref()
                        .and_then(|answers| answers.get("answer"))
                {
                    a["answers"]["answer"] = serde_json::to_value(synced)?;
                }
                let answer = match input.answer(&a) {
                    Ok(answer) => answer,
                    Err(error) if !input.tx.is_closed() && a["response"] == "accept" => {
                        // 客户端提交后卡片即完成。沿用同一个 SDK 等待者和截止时间，换新卡片再答。
                        let mut retry = request.clone();
                        retry.id = Uuid::new_v4().to_string();
                        retry.message = Some(error.to_string());
                        retry.answers = None;
                        let pending = active.inputs.remove(&key).context("问题已结束")?;
                        active.inputs.insert(retry.id.clone(), pending);
                        self.chat_locked(&mut store,id,json!({"type":"chat/inputCompleted","requestId":key,"response":"cancel"}),None)?;
                        self.chat_locked(
                            &mut store,
                            id,
                            json!({"type":"chat/inputRequested","request":retry}),
                            None,
                        )?;
                        self.status_locked(&mut store, id, SessionStatus::InputNeeded.bits(), true);
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                };
                self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
                let _ = store
                    .rooms
                    .get_mut(id)
                    .and_then(|r| r.active.as_mut())
                    .and_then(|a| a.inputs.remove(&key))
                    .context("问题已结束")?
                    .tx
                    .send(answer);
                return Ok(());
            }
            (true, "chat/isReadChanged") => {
                self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
                let room = store.rooms.get_mut(id).unwrap();
                let status = room.chat.status;
                room.summary["chats"][0]["status"] = status.into();
                self.emit_locked(
                    &mut store,
                    &uri("session", id),
                    json!({"type":"session/chatUpdated",
                    "chat":uri("chat",id),"changes":{"status":status}}),
                    None,
                    None,
                );
                self.notify_summary(&store.rooms[id], json!({}));
                return Ok(());
            }
            (false, "session/isReadChanged") => {
                let is_read = a["isRead"].as_bool().context("缺少会话已读状态")?;
                let read = u64::from(SessionStatus::IsRead.bits());
                let old = room.summary["status"].as_u64().context("会话状态无效")?;
                let status = if is_read { old | read } else { old & !read };
                room.summary["status"] = status.into();
                self.emit_locked(&mut store, channel, a, Some(origin.clone()), None);
                self.notify_summary(&store.rooms[id], json!({"status":status}));
                return Ok(());
            }
            (true, "chat/inputAnswerChanged" | "chat/draftChanged") => {}
            (_, "session/titleChanged") => {
                let title = a["title"].as_str().context("缺少标题")?;
                self.rename_locked(&mut store, id, title, chat, Some(origin.clone()));
                return Ok(());
            }
            (false, "session/activeClientSet") => {
                let member = own_client(
                    &a["activeClient"],
                    origin["clientId"].as_str().context("缺少客户端标识")?,
                )?;
                if let Some(existing) = room
                    .active_clients
                    .iter_mut()
                    .find(|m| m.client_id == member.client_id)
                {
                    *existing = member;
                } else {
                    room.active_clients.push(member);
                }
            }
            (false, "session/activeClientRemoved") => {
                let client = origin["clientId"].as_str().context("缺少客户端标识")?;
                ensure!(a["clientId"] == client, "只能移除当前客户端的成员信息");
                room.active_clients.retain(|m| m.client_id != client);
            }
            _ => bail!("当前宿主不支持此操作"),
        }
        if chat {
            self.chat_locked(&mut store, id, a, Some(origin.clone()))?;
        } else {
            self.emit_locked(&mut store, channel, a, Some(origin.clone()), None);
        }
        Ok(())
    }
    fn rename_locked(
        &self,
        store: &mut Store,
        id: &str,
        text: &str,
        chat: bool,
        mut origin: Option<Value>,
    ) {
        let room = store.rooms.get_mut(id).expect("已确认会话存在");
        let title = short_title(text);
        let rename_chat = chat || !room.independent_title;
        if rename_chat {
            room.independent_title = chat;
            room.summary["chats"][0]["title"] = title.clone().into();
            room.chat.title = title.clone();
        }
        let mut changes = json!({});
        if !chat {
            room.summary["title"] = title.clone().into();
            changes["title"] = title.clone().into();
            self.emit_locked(
                store,
                &uri("session", id),
                json!({"type":"session/titleChanged","title":title}),
                origin.take(),
                None,
            );
        }
        if rename_chat {
            self.emit_locked(store,&uri("session",id),
                json!({"type":"session/chatUpdated","chat":uri("chat",id),"changes":{"title":title}}),origin,None);
        }
        self.notify_summary(&store.rooms[id], changes);
    }
}
fn chat_summary(room: &Room, id: &str) -> Value {
    json!({"resource":uri("chat",id),"title":room.chat.title,"status":room.chat.status,
        "activity":room.chat.activity,"modifiedAt":room.summary["modifiedAt"]})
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

#[cfg(all(test, windows))]
pub(super) fn fake_login_command(dir: &std::path::Path) -> Result<std::process::Command> {
    let mut fake = std::process::Command::new(std::env::current_exe()?);
    fake.args(["--exact", "host::state::fake_login_child", "--ignored"])
        .env_clear()
        .env("HYDRA_FAKE_LOGIN_DIR", dir)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    Ok(fake)
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "仅由隔离登录取消测试作为假子进程启动"]
fn fake_login_child() -> Result<()> {
    let root = std::path::PathBuf::from(
        std::env::var_os("HYDRA_FAKE_LOGIN_DIR").context("需要临时测试目录")?,
    );
    ensure!(root == std::env::current_dir()?);
    let _guard = crate::storage::lock(&root.join("child.lock"))?;
    std::fs::write(root.join("ready"), b"ready")?;
    std::thread::sleep(std::time::Duration::from_secs(6));
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn cancelled_native_login_reaps_only_the_launched_child_before_terminal() -> Result<()> {
    use tokio::time::{Duration, timeout};
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    host.login_fixture.set(dir.path().into()).unwrap();
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let chat = uri("chat", &id);
    let origin = json!({"clientId":"sender","clientSeq":1});
    let stop = json!({"clientId":"canceller","clientSeq":2});
    let mut events = host.channel.subscribe();
    let start = |turn: &str, text: &str| {
        host.handle(
            &chat,
            json!({"type":"chat/turnStarted","turnId":turn,
        "message":{"text":text,"origin":{"kind":"user"}}}),
            &origin,
        )
    };
    start("login", "/login copilot")?;
    timeout(Duration::from_secs(4), async {
        while !dir.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("假登录未启动")?;
    let lock = dir.path().join("child.lock");
    assert!(crate::storage::lock(&lock).is_err());
    host.handle(
        &chat,
        json!({"type":"chat/turnCancelled","turnId":"login"}),
        &stop,
    )?;
    timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await?;
            let params = &event["params"];
            if params["action"]["type"] == "chat/turnCancelled" {
                assert_eq!(params["origin"], stop);
                let _released = crate::storage::lock(&lock).context("登录进程未回收")?;
                let state = host.snapshot(&chat)?;
                assert_eq!(state["state"]["turns"][0]["state"], "cancelled");
                assert_eq!(host.list()["items"][0]["status"], 1);
                start("next", "/reconnect")?;
            }
            if params["action"]["type"] == "chat/turnComplete"
                && params["action"]["turnId"] == "next"
            {
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("取消后房间仍被假登录占用")??;
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn cancel_pending_login_releases_room_and_account_lock() -> Result<()> {
    use std::time::Duration;
    use tokio::time::timeout;
    let cwd = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    // 在本机拦住登录前的发现请求，不打开浏览器，也不连接外部授权服务。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    codex_utils_rustls_provider::ensure_rustls_crypto_provider();
    let net = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!(
            "http://{}",
            listener.local_addr()?
        ))?)
        .build()?;
    let auth = crate::auth::Auth::new(state.path(), "cancel-test", net)?;
    let service = Arc::new(Services::new(
        state.path(),
        cwd.path(),
        Some(auth.clone()),
        None,
    ));
    let host = Host::new(service, Default::default())?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let chat = uri("chat", &id);
    let origin = json!({"clientId":"test","clientSeq":1});
    host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"login","message":{"text":"/login chatgpt","origin":{"kind":"user"}}}),&origin)?;
    let _pending = timeout(Duration::from_secs(5), listener.accept()).await??;
    let lock = state
        .path()
        .join("accounts")
        .join("account-cancel-test.lock");
    assert!(crate::storage::lock(&lock).is_err());
    host.handle(
        &chat,
        json!({"type":"chat/turnCancelled","turnId":"login"}),
        &origin,
    )?;
    timeout(Duration::from_secs(2), async {
        while host.store.lock().rooms[&id].active.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let _released = crate::storage::lock(&lock)?;
    assert!(!auth.signed_in()?);
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn cancel_login_while_catalog_is_pending_releases_room() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let auth = crate::auth::Auth::signed_in_fixture(state.path())?;
    let service = Arc::new(Services::new(state.path(), cwd.path(), Some(auth), None));
    let held = service.plan_slot().get_or_init(std::future::pending);
    tokio::pin!(held);
    assert!(futures::poll!(&mut held).is_pending());
    let host = Host::new(service.clone(), Default::default())?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let chat = uri("chat", &id);
    let origin = json!({"clientId":"test","clientSeq":1});
    let mut events = host.channel.subscribe();
    let start = |turn: &str, text: &str| {
        host.handle(&chat,
        json!({"type":"chat/turnStarted","turnId":turn,"message":{"text":text,"origin":{"kind":"user"}}}),&origin)
    };
    start("login", "/login chatgpt")?;
    tokio::task::yield_now().await;
    assert!(host.store.lock().rooms[&id].active.is_some());
    host.handle(
        &chat,
        json!({"type":"chat/turnCancelled","turnId":"login"}),
        &origin,
    )?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while host.store.lock().rooms[&id].active.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("取消后仍被目录加载占用")?;
    start("next", "/reconnect")?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = events.recv().await?;
            let action = &event["params"]["action"];
            assert!(
                !action["part"]["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("连接成功"))
            );
            if action["type"] == "chat/turnComplete" && action["turnId"] == "next" {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn cancelling_secondary_catalog_releases_room_and_republishes_on_login() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let auth = crate::auth::Auth::signed_in_fixture(dir.path())?;
    let mut service = Services::new(dir.path(), dir.path(), Some(auth), None);
    let peer = service.add_github_fixture().await?;
    let profile = service
        .ready(Source::Copilot)
        .unwrap()
        .choose(None, None, None)?;
    let record = service.new_record(Source::Copilot, &profile)?;
    record.save(dir.path())?;
    let github = service.take_github_fixture();
    let service = Arc::new(service);
    let host = Host::new(service.clone(), Default::default())?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let chat = uri("chat", &id);
    let origin = json!({"clientId":"test","clientSeq":1});
    let login = |turn: &str| {
        host.handle(
            &chat,
            json!({"type":"chat/turnStarted","turnId":turn,
        "message":{"text":"/login copilot","origin":{"kind":"user"}}}),
            &origin,
        )
    };
    let mut events = host.channel.subscribe();
    let (send, recv) = oneshot::channel();
    let init = service
        .github_slot()
        .get_or_init(|| async { recv.await.unwrap() });
    tokio::pin!(init);
    assert!(futures::poll!(&mut init).is_pending());
    {
        let held = service.plan_slot().get_or_init(std::future::pending);
        tokio::pin!(held);
        assert!(futures::poll!(&mut held).is_pending());
        login("connecting")?;
        tokio::task::yield_now().await;
        assert!(send.send(github).is_ok());
        init.await;
        tokio::task::yield_now().await;
        assert!(host.store.lock().rooms[&id].active.is_some());
        host.handle(
            &chat,
            json!({"type":"chat/turnCancelled","turnId":"connecting"}),
            &origin,
        )?;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while host.store.lock().rooms[&id].active.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("附加目录阻塞了取消")?;
    }
    let catalog = crate::engine::Catalog {
        account: "offline".into(),
        models: crate::support::models()?,
    };
    let router = Arc::new(crate::router::Router::new(
        "offline",
        Some(Arc::new(crate::support::Fake::default())),
        1,
    ));
    assert!(service.plan_slot().set((catalog, router)).is_ok());
    login("again")?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut published = false;
        loop {
            let e = events.recv().await?;
            let a = &e["params"]["action"];
            if a["type"] == "root/agentsChanged" && a["agents"] == host.agents() {
                published = true;
            }
            assert!(
                !(a["turnId"] == "connecting"
                    && a["part"]["content"]
                        .as_str()
                        .is_some_and(|v| v.contains("连接成功")))
            );
            if a["type"] == "chat/turnComplete" && a["turnId"] == "again" {
                assert!(published && host.store.lock().rooms.contains_key(&record.id));
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    service.shutdown().await;
    peer.abort();
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn simultaneous_restore_inserts_one_room_without_replacing_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    ));
    let host = Host::new(services.clone(), Default::default())?;
    let source = Source::ChatGpt;
    let p = services.ready(source).unwrap().choose(None, None, None)?;
    let record = services.new_record(source, &p)?;
    record.save(dir.path())?;
    let id = &record.id;
    let mut events = host.channel.subscribe();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<()> {
        let restore = || -> Result<()> {
            let record = services.records()?.remove(0);
            assert!(!host.store.lock().rooms.contains_key(id));
            barrier.wait();
            host.add_room(id, Some(record), Default::default(), vec![])
        };
        let other = scope.spawn(restore);
        let ours = restore();
        other.join().unwrap()?;
        ours
    })?;
    assert_eq!(events.try_recv()?["method"], "root/sessionAdded");
    host.store
        .lock()
        .rooms
        .get_mut(id)
        .unwrap()
        .used
        .insert("running".into());
    host.add_room(id, Some(record.clone()), Default::default(), vec![])?;
    assert!(host.store.lock().rooms[id].used.contains("running"));
    assert!(
        host.create(
            &json!({"provider":PROVIDER,"channel":uri("session",id)}),
            "test"
        )
        .is_err()
    );
    assert!(events.try_recv().is_err());
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn explicit_turn_model_updates_only_the_host_seeded_draft() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    ));
    services.router().unwrap().reserve()?;
    let source = Source::ChatGpt;
    let initial = services.ready(source).unwrap().choose(None, None, None)?;
    let host = Host::new(services.clone(), Default::default())?;
    let origin = json!({"clientId":"test","clientSeq":1});
    let target = json!({"id":"chatgpt:gpt-test"});
    for text in [Some("new user draft"), Some(""), None] {
        let record = services.new_record(source, &initial)?;
        let id = record.id.clone();
        host.add_room(&id, Some(record), Default::default(), vec![])?;
        let chat = uri("chat", &id);
        let mut draft = host.snapshot(&chat)?["state"]["draft"].clone();
        assert_ne!(draft["model"], target);
        if let Some(text) = text {
            draft["text"] = text.into();
            host.handle(
                &chat,
                json!({"type":"chat/draftChanged","draft":draft}),
                &origin,
            )?;
        } else {
            draft["model"] = target.clone();
        }
        let mut view: ChatState = serde_json::from_value(host.snapshot(&chat)?["state"].clone())?;
        let mut live = host.channel.subscribe();
        host.handle(
            &chat,
            json!({"type":"chat/turnStarted","turnId":"explicit",
            "message":{"text":"test","model":target,"origin":{"kind":"user"}}}),
            &origin,
        )?;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while host.store.lock().rooms[&id].active.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(host.store.lock().rooms[&id].model.as_ref(), Some(&target));
        assert_eq!(host.snapshot(&chat)?["state"]["draft"], draft);
        let mut updates = 0;
        while let Ok(e) = live.try_recv() {
            if e["params"]["channel"] == chat {
                let action: StateAction = serde_json::from_value(e["params"]["action"].clone())?;
                if matches!(action, StateAction::ChatDraftChanged(_)) {
                    updates += 1;
                }
                assert!(!matches!(
                    apply_action_to_chat(&mut view, &action),
                    ReduceOutcome::Invalid(_) | ReduceOutcome::OutOfScope
                ));
            }
        }
        assert_eq!(serde_json::to_value(view.draft)?, draft);
        assert_eq!(updates, usize::from(text.is_none()));
        assert_eq!(host.store.lock().rooms[&id].seeded_draft, text.is_none());
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn replay_session(
    events: &mut broadcast::Receiver<Arc<Value>>,
    channel: &str,
    state: &mut ahp::ahp_types::state::SessionState,
) -> Result<()> {
    while let Ok(e) = events.try_recv() {
        if e["params"]["channel"] == channel && e["method"] == "action" {
            let action: StateAction = serde_json::from_value(e["params"]["action"].clone())?;
            assert!(!matches!(
                ahp::reducers::apply_action_to_session(state, &action),
                ReduceOutcome::Invalid(_) | ReduceOutcome::OutOfScope
            ));
        }
    }
    Ok(())
}

#[tokio::test]
async fn activity_clears_from_the_live_child_chat_on_finish_and_cancel() -> Result<()> {
    use ahp::ahp_types::state::SessionState;
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    for cancel in [false, true] {
        let id = Uuid::new_v4().to_string();
        host.add_room(&id, None, Default::default(), vec![])?;
        let channel = uri("session", &id);
        let chat = uri("chat", &id);
        let mut state: SessionState =
            serde_json::from_value(host.snapshot(&channel)?["state"].clone())?;
        let mut events = host.channel.subscribe();
        let origin = json!({"clientId":"test","clientSeq":1});
        host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"busy","message":{"text":"/reconnect","origin":{"kind":"user"}}}),&origin)?;
        host.activity(&id, "busy", Some("tool"))?;
        replay_session(&mut events, &channel, &mut state)?;
        assert_eq!(state.chats[0].title, "/reconnect");
        assert_eq!(state.chats[0].status, 8);
        assert_eq!(state.chats[0].activity.as_deref(), Some("tool"));
        if cancel {
            host.handle(
                &chat,
                json!({"type":"chat/turnCancelled","turnId":"busy"}),
                &origin,
            )?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while host.store.lock().rooms[&id].active.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        replay_session(&mut events, &channel, &mut state)?;
        let fresh: SessionState =
            serde_json::from_value(host.snapshot(&channel)?["state"].clone())?;
        assert!(state.activity.is_none());
        assert_eq!(state.chats[0].activity, fresh.chats[0].activity);
        assert_eq!(state.chats, fresh.chats);
        assert_eq!(state.default_chat, fresh.default_chat);
        assert_eq!(state.title, fresh.title);
        let list = host.list();
        let item = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["resource"] == channel)
            .unwrap();
        assert_eq!(item["chats"][0]["title"], state.chats[0].title);
        assert_eq!(item["chats"][0]["status"], state.chats[0].status);
        assert!(item["chats"][0]["activity"].is_null());
    }
    Ok(())
}

#[test]
fn default_chat_can_be_renamed_independently_of_the_session() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let channel = uri("session", &id);
    let chat = uri("chat", &id);
    let mut state = serde_json::from_value(host.snapshot(&channel)?["state"].clone())?;
    let mut events = host.channel.subscribe();
    for (target, title) in [(&chat, "tab only"), (&channel, "new session")] {
        host.dispatch("window",json!({"clientSeq":1,"channel":target,"action":{"type":"session/titleChanged","title":title}}),false)?;
        replay_session(&mut events, &channel, &mut state)?;
        let actual = host.snapshot(&channel)?;
        let expected = if target == &chat {
            "新会话"
        } else {
            "new session"
        };
        assert_eq!(state.title, expected);
        assert_eq!(actual["state"]["title"], expected);
        assert_eq!(actual["state"]["chats"][0]["title"], "tab only");
        assert_eq!(state.chats[0].title, "tab only");
        assert_eq!(host.snapshot(&chat)?["state"]["title"], "tab only");
        assert_eq!(host.list()["items"][0]["chats"][0]["title"], "tab only");
    }
    Ok(())
}

#[tokio::test]
async fn root_only_chat_metadata_follows_title_status_and_activity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let channel = uri("session", &id);
    let chat = uri("chat", &id);
    let mut cached = host.list()["items"][0].clone();
    let mut events = host.channel.subscribe();
    let mut check = || -> Result<()> {
        while let Ok(e) = events.try_recv() {
            if e["params"]["channel"] != ROOT || e["method"] != "root/sessionSummaryChanged" {
                continue;
            }
            let p = &e["params"];
            assert_eq!(p["session"], channel);
            let _: ahp::ahp_types::SessionSummaryChangedParams = serde_json::from_value(p.clone())?;
            for (key, v) in p["changes"].as_object().unwrap() {
                cached[key] = v.clone();
            }
        }
        let fresh = host.list()["items"][0].clone();
        assert_eq!(cached["chats"], fresh["chats"]);
        assert_eq!(cached["defaultChat"], chat);
        assert_eq!(cached["chats"][0]["resource"], chat);
        assert_eq!(cached["chats"].as_array().unwrap().len(), 1);
        assert_eq!(cached["activity"], fresh["activity"]);
        Ok(())
    };
    let origin = json!({"clientId":"window","clientSeq":1});
    host.handle(
        &channel,
        json!({"type":"session/titleChanged","title":"new title"}),
        &origin,
    )?;
    check()?;
    host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"busy","message":{"text":"/reconnect","origin":{"kind":"user"}}}),&origin)?;
    check()?;
    host.activity(&id, "busy", Some("working"))?;
    check()?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while host.store.lock().rooms[&id].active.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    check()
}

#[test]
fn manual_title_change_keeps_all_live_views_in_sync() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Arc::new(Services::new(dir.path(), dir.path(), None, None));
    let host = Host::new(service, Default::default())?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let mut events = host.channel.subscribe();
    let title = format!("  hello  \n  {}  ", "新".repeat(80));
    let expected = format!("hello {}", "新".repeat(54));
    let channel = uri("session", &id);
    let mut subscriber = host.channel.subscribe();
    let mut live = serde_json::from_value(host.snapshot(&channel)?["state"].clone())?;
    host.handle(
        &channel,
        json!({"type":"session/titleChanged","title":title}),
        &json!({"clientId":"test","clientSeq":1}),
    )?;
    let list = host.list();
    assert_eq!(list["items"][0]["title"], expected);
    assert_eq!(list["items"][0]["chats"][0]["title"], expected);
    let session = host.snapshot(&channel)?;
    replay_session(&mut subscriber, &channel, &mut live)?;
    assert_eq!(live.title, expected);
    assert_eq!(live.chats[0].title, expected);
    assert_eq!(session["state"]["title"], expected);
    assert_eq!(session["state"]["chats"][0]["title"], expected);
    assert_eq!(
        host.snapshot(&uri("chat", &id))?["state"]["title"],
        expected
    );
    let mut action = false;
    let mut root = false;
    while let Ok(e) = events.try_recv() {
        if e["params"]["action"]["type"] == "session/titleChanged" {
            assert_eq!(e["params"]["action"]["title"], expected);
            action = true;
        }
        if e["method"] == "root/sessionSummaryChanged" && e["params"]["session"] == channel {
            assert_eq!(e["params"]["changes"]["title"], expected);
            root = true;
        }
    }
    assert!(root && action);
    Ok(())
}

#[tokio::test]
async fn late_input_callback_cannot_overwrite_idle_or_new_input_status() -> Result<()> {
    use copilot_sdk::{SessionId, handler::UserInputHandler};
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let dialog = super::io::Dialog {
        host: Arc::downgrade(&host),
        room: id.clone(),
    };
    let chat = uri("chat", &id);
    let origin = json!({"clientId":"reader","clientSeq":1});
    let start = |turn: &str| {
        host.handle(&chat,json!({"type":"chat/turnStarted","turnId":turn,"message":{"text":"/reconnect","origin":{"kind":"user"}}}),&origin)
    };
    let ask = || {
        dialog.handle(
            SessionId::new("test"),
            None,
            "question".into(),
            None,
            Some(true),
        )
    };
    for (turn, next) in [("old", None), ("old-2", Some("new"))] {
        start(turn)?;
        let mut pending = ask();
        assert!(futures::poll!(&mut pending).is_pending());
        let key = host.store.lock().rooms[&id]
            .active
            .as_ref()
            .unwrap()
            .inputs
            .keys()
            .next()
            .unwrap()
            .clone();
        host.handle(
            &chat,
            json!({"type":"chat/inputCompleted","requestId":key,"response":"cancel"}),
            &origin,
        )?;
        host.handle(
            &chat,
            json!({"type":"chat/turnCancelled","turnId":turn}),
            &origin,
        )?;
        while host.store.lock().rooms[&id].active.is_some() {
            tokio::task::yield_now().await;
        }
        let mut later = ask();
        if let Some(next) = next {
            start(next)?;
            assert!(futures::poll!(&mut later).is_pending());
        }
        assert!(pending.await.is_none());
        let expected = if next.is_some() { 24 } else { 1 };
        assert_eq!(host.snapshot(&chat)?["state"]["status"], expected);
        assert_eq!(
            host.snapshot(&uri("session", &id))?["state"]["status"],
            expected
        );
        assert_eq!(host.list()["items"][0]["chats"][0]["status"], expected);
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_is_terminal_only_when_next_turn_can_start() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    let chat = uri("chat", &id);
    host.add_room(&id, None, Default::default(), vec![])?;
    let mut events = host.channel.subscribe();
    let start = |turn: &str| {
        host.dispatch("sender",json!({"channel":chat,"clientSeq":1,"action":{
        "type":"chat/turnStarted","turnId":turn,"message":{"text":"/reconnect","origin":{"kind":"user"}}}}),false)
    };
    start("one")?;
    assert!(start("busy").is_err());
    // 当前线程在首次让出执行权前，工作任务还来不及归还房间。
    host.dispatch(
        "canceller",
        json!({"channel":chat,"clientSeq":2,"action":{"type":"chat/turnCancelled","turnId":"one"}}),
        false,
    )?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let e = events.recv().await?;
            let p = &e["params"];
            if p["action"]["type"] == "chat/turnCancelled" {
                assert_eq!(p["origin"]["clientId"], "canceller");
                start("two").context("收到取消终态后仍无法发送")?;
            }
            if p["action"]["type"] == "chat/turnComplete" && p["action"]["turnId"] == "two" {
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let state = host.snapshot(&chat)?;
    assert_eq!(state["state"]["turns"][0]["state"], "cancelled");
    assert_eq!(state["state"]["turns"][1]["state"], "complete");
    Ok(())
}

#[tokio::test]
async fn session_and_chat_read_bits_are_independent_and_survive_activity_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    host.add_room(&id, None, Default::default(), vec![])?;
    let (channel, chat) = (uri("session", &id), uri("chat", &id));
    let origin = json!({"clientId":"test","clientSeq":1});
    let read = |kind: &str, value: bool| {
        host.handle(
            &uri(kind, &id),
            json!({"type":format!("{kind}/isReadChanged"),"isRead":value}),
            &origin,
        )
    };
    let check = |session_status: u32, chat_status: u32| -> Result<()> {
        let list = host.list();
        let session = host.snapshot(&channel)?;
        assert_eq!(list["items"][0]["status"], session_status);
        assert_eq!(session["state"]["status"], session_status);
        assert_eq!(session["state"]["chats"][0]["status"], chat_status);
        assert_eq!(list["items"][0]["chats"][0]["status"], chat_status);
        assert_eq!(host.snapshot(&chat)?["state"]["status"], chat_status);
        Ok(())
    };
    read("session", true)?;
    check(33, 1)?;
    read("chat", true)?;
    read("session", false)?;
    check(1, 33)?;
    read("chat", false)?;
    check(1, 1)?;
    read("chat", true)?;
    read("session", true)?;
    host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"turn","message":{"text":"/reconnect","origin":{"kind":"user"}}}),&origin)?;
    check(8, 8)?;
    read("chat", true)?;
    read("session", true)?;
    check(40, 40)?;
    host.status(&id, "turn", 24);
    check(24, 24)?;
    host.status(&id, "turn", 8);
    read("session", true)?;
    read("chat", true)?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while host.store.lock().rooms[&id].active.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    check(33, 33)?;
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn cancelling_an_imported_branch_discards_only_its_context() -> Result<()> {
    use crate::{
        history::Exchange,
        support::{Fake, models},
    };
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        models()?,
        Arc::new(Fake::default()),
        1,
    ));
    let log = Arc::new(Mutex::new(Vec::new()));
    let peer = services.github_fixture(log.clone(), false).await?;
    let p = services
        .ready(Source::ChatGpt)
        .unwrap()
        .choose(None, None, None)?;
    let mut record = services.new_record(Source::ChatGpt, &p)?;
    let old = Uuid::new_v4().to_string();
    record.history.push(
        Exchange {
            id: "old".into(),
            prompt: "prior".into(),
            answer: "done".into(),
            source: "chatgpt".into(),
            model: p.selected.model.clone(),
            time: 1,
            incomplete: false,
            interrupted: false,
        },
        old.clone(),
    );
    record.save(dir.path())?;
    let host = Host::new(services.clone(), Default::default())?;
    let id = &record.id;
    let chat = uri("chat", id);
    let usage = |h: &Host| -> Result<Value> {
        Ok(h.snapshot(&uri("session", id))?["state"]["_meta"]["copilot.usageInfo"].clone())
    };
    let origin = json!({"clientId":"offline","clientSeq":1});
    host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"new","message":{"text":"cancel after usage","model":{"id":"copilot:demo-1"},"origin":{"kind":"user"}}}),&origin)?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while usage(&host)?["currentTokens"] != 9876 {
            tokio::task::yield_now().await;
        }
        host.handle(
            &chat,
            json!({"type":"chat/turnCancelled","turnId":"new"}),
            &origin,
        )?;
        while host.store.lock().rooms[id].active.is_some() {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(log.lock().iter().any(|r| r["method"] == "session.abort"));
    let mut saved = Record::load(dir.path(), id, &record.account)?;
    assert_eq!(saved.history.native_session.as_ref(), Some(&old));
    assert_eq!(saved.history.visible, record.history.visible);
    assert_eq!(saved.github_total.as_ref().unwrap().input, Some(65));
    let reopened = Host::new(services.clone(), Default::default())?;
    assert_eq!(
        (usage(&host)?, usage(&reopened)?),
        (Value::Null, Value::Null)
    );
    assert!(
        saved.native_usage.is_none()
            && saved.native_context.is_none()
            && saved.confirmed_budget.is_none()
    );
    services.select(&mut saved, Source::ChatGpt, &p)?;
    assert_eq!(saved.history.native_session, Some(old));
    services.shutdown().await;
    peer.abort();
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn returned_room_context_matches_disk_after_compact_denial_and_dispatched_cancel()
-> Result<()> {
    use crate::{
        history::Exchange,
        support::{Fake, models},
    };
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        models()?,
        Arc::new(Fake::default()),
        1,
    ));
    let log = Arc::new(Mutex::new(Vec::new()));
    let peer = services.github_fixture(log.clone(), false).await?;
    let info = json!({"currentTokens":321,"tokenLimit":128000,"messagesLength":2});
    let mut actual = vec![];
    for source in [Source::ChatGpt, Source::Copilot] {
        let p = services.ready(source).unwrap().choose(None, None, None)?;
        let mut record = services.new_record(source, &p)?;
        record.history.push(
            Exchange {
                id: "old".into(),
                prompt: "first".into(),
                answer: "done".into(),
                source: source.id().into(),
                model: p.selected.model,
                time: 1,
                incomplete: false,
                interrupted: false,
            },
            Uuid::new_v4().to_string(),
        );
        record.native_usage = Some(serde_json::from_value(info.clone())?);
        record.save(dir.path())?;
        let host = Host::new(services.clone(), Default::default())?;
        let id = &record.id;
        let chat = uri("chat", id);
        let usage = |host: &Host| -> Result<Value> {
            Ok(host.snapshot(&uri("session", id))?["state"]["_meta"]["copilot.usageInfo"].clone())
        };
        assert_eq!(usage(&host)?["currentTokens"], 321);
        let origin = json!({"clientId":"offline","clientSeq":1});
        let compact = source == Source::ChatGpt;
        let text = if compact {
            services
                .router()
                .unwrap()
                .note_failure(crate::metrics::LIMIT);
            "/compact"
        } else {
            "wait for cancellation"
        };
        host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"next","message":{"text":text,"origin":{"kind":"user"}}}),&origin)?;
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            if !compact {
                while !log
                    .lock()
                    .iter()
                    .any(|r| r["method"] == "session.sendAndWait")
                {
                    tokio::task::yield_now().await;
                }
                host.handle(
                    &chat,
                    json!({"type":"chat/turnCancelled","turnId":"next"}),
                    &origin,
                )?;
            }
            while host.store.lock().rooms[id].active.is_some() {
                tokio::task::yield_now().await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let saved = Record::load(dir.path(), id, &record.account)?;
        assert_eq!(saved.native_usage.is_some(), compact);
        let restored = Host::new(services.clone(), Default::default())?;
        assert_eq!(usage(&restored)?.is_object(), compact);
        actual.push((
            usage(&host)?["currentTokens"].clone(),
            usage(&restored)?["currentTokens"].clone(),
        ));
    }
    services.shutdown().await;
    peer.abort();
    assert_eq!(
        actual,
        vec![(json!(321), json!(321)), (Value::Null, Value::Null)]
    );
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn restored_incomplete_turn_reports_error_until_a_successful_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    ));
    let source = Source::ChatGpt;
    let profile = services.ready(source).unwrap().choose(None, None, None)?;
    let mut record = services.new_record(source, &profile)?;
    let id = record.id.clone();
    record.history.push(
        crate::history::Exchange {
            id: "one".into(),
            prompt: "old".into(),
            answer: "partial".into(),
            source: source.id().into(),
            model: profile.selected.model.clone(),
            time: 1,
            incomplete: true,
            interrupted: true,
        },
        "native".into(),
    );
    record.save(dir.path())?;
    let host = Host::new(services, Default::default())?;
    let chat = uri("chat", &id);
    let check = |expected: u32| -> Result<()> {
        let summary = host.snapshot(&uri("session", &id))?;
        let listed = host.list();
        assert_eq!(host.snapshot(&chat)?["state"]["status"], expected);
        assert_eq!(listed["items"][0]["status"], expected);
        assert_eq!(listed["items"][0]["chats"][0]["status"], expected);
        assert_eq!(summary["state"]["status"], expected);
        assert_eq!(summary["state"]["chats"][0]["status"], expected);
        Ok(())
    };
    assert_eq!(host.snapshot(&chat)?["state"]["turns"][0]["state"], "error");
    check(2)?;
    host.handle(&chat,json!({"type":"chat/turnStarted","turnId":"next","message":{"text":"/reconnect","origin":{"kind":"user"}}}),&json!({"clientId":"test","clientSeq":1}))?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while host.store.lock().rooms[&id].active.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    check(1)
}

#[cfg(all(test, windows))]
#[test]
fn unavailable_model_restores_history_without_picking_a_replacement() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = Arc::new(Services::offline(
        state.path(),
        cwd.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    ));
    let src = Source::ChatGpt;
    let p = service.ready(src).unwrap().choose(None, None, None)?;
    let mut record = service.new_record(src, &p)?;
    record.selection.model = "retired".into();
    record.history.push(
        crate::history::Exchange {
            id: "old".into(),
            prompt: "prior question".into(),
            answer: "prior answer".into(),
            source: src.id().into(),
            model: "retired".into(),
            time: 1,
            incomplete: false,
            interrupted: false,
        },
        "previous".into(),
    );
    record.save(state.path())?;
    let host = Host::new(service, Default::default())?;
    let chat = host.snapshot(&uri("chat", &record.id))?;
    assert_eq!(
        chat["state"]["turns"][0]["message"]["text"],
        "prior question"
    );
    assert!(chat["state"]["draft"]["model"].is_null());
    assert!(host.store.lock().rooms[&record.id].model.is_none());
    Ok(())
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
