//! Permission decisions are bound to the exact active turn and a fresh ID.
//! A second acknowledgement, a late message or edited arguments cannot grant access.
use super::*;
use async_trait::async_trait;
use copilot_sdk::{
    PermissionRequestData, PermissionRequestKind, RequestId, SessionId,
    handler::{PermissionHandler, PermissionResult, UserInputHandler, UserInputResponse},
};
use std::{sync::Weak, time::Duration};

pub struct Dialog {
    pub host: Weak<Host>,
    pub room: String,
}

pub(super) struct PendingInput {
    original_id: String,
    pub(super) tx: oneshot::Sender<Option<UserInputResponse>>,
    choices: Vec<String>,
    freeform: bool,
}

impl PendingInput {
    pub(super) fn answer(&self, action: &Value) -> Result<Option<UserInputResponse>> {
        ensure!(!self.tx.is_closed(), "问题已结束");
        if action["response"] != "accept" {
            return Ok(None);
        }
        let answer = &action["answers"]["answer"];
        ensure!(
            answer["state"] == "submitted" && answer["value"]["kind"] == "text",
            "请提交文字回答"
        );
        let text = answer["value"]["value"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("请填写问题的回答")?;
        crate::permission::user_answer(text, &self.choices, self.freeform)
            .map(Some)
            .context("请填写有效的选项编号或选项原文")
    }
}

impl Dialog {
    fn pending<T>(
        &self,
        key: &str,
        tx: oneshot::Sender<T>,
        insert: impl FnOnce(&mut Active, String, oneshot::Sender<T>),
    ) -> Option<(Arc<Host>, String, CancellationToken)> {
        let host = self.host.upgrade()?;
        let mut store = host.store.lock();
        let active = store.rooms.get_mut(&self.room)?.active.as_mut()?;
        if active.cancel.is_cancelled() {
            return None;
        }
        insert(active, key.to_string(), tx);
        let id = active.id.clone();
        let cancel = active.cancel.clone();
        drop(store);
        Some((host, id, cancel))
    }
    async fn confirm(&self, raw: Value) -> Result<bool> {
        let summary = serde_json::to_string_pretty(&raw)?;
        ensure!(summary.len() <= 96 * 1024, "工具参数过大，无法完整确认");
        let key = format!("permission-{}", Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        let (host, id, cancel) = self
            .pending(&key, tx, |a, k, t| {
                a.approvals.insert(k, t);
            })
            .context("操作已过期")?;
        let category = raw["kind"].as_str().unwrap_or("tool");
        host.action(
            &self.room,
            json!({"type":"chat/toolCallStart","turnId":id,"toolCallId":key,
            "toolName":"copilot_permission","displayName":"Copilot 权限"}),
        )?;
        host.action(
            &self.room,
            json!({"type":"chat/toolCallReady","turnId":id,"toolCallId":key,
            "invocationMessage":format!("Copilot 请求 {category} 权限"),"toolInput":summary,
            "confirmationTitle":"仅批准这一次操作？","editable":false}),
        )?;
        host.status(&self.room, &id, 24);
        let approved = tokio::select! {
            biased;
            _=cancel.cancelled()=>false,
            v=tokio::time::timeout(Duration::from_secs(600),rx)=>v.ok().and_then(Result::ok).unwrap_or(false)
        };
        let expired = {
            let mut store = host.store.lock();
            let active = store
                .rooms
                .get_mut(&self.room)
                .and_then(|r| r.active.as_mut())
                .filter(|a| a.id == id)
                .context("审批已失效")?;
            active.approvals.remove(&key).is_some()
        };
        host.status(&self.room, &id, 8);
        if expired {
            host.action(
                &self.room,
                json!({"type":"chat/toolCallConfirmed","turnId":id,"toolCallId":key,
                "approved":false,"reason":"denied"}),
            )?;
        } else if approved {
            host.action(
                &self.room,
                json!({"type":"chat/toolCallComplete","turnId":id,"toolCallId":key,
                "result":{"success":true,"pastTenseMessage":"用户已批准此次操作"}}),
            )?;
        }
        Ok(approved && !cancel.is_cancelled() && !expired)
    }
}
#[async_trait]
impl PermissionHandler for Dialog {
    async fn handle(
        &self,
        _: SessionId,
        _: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        if !matches!(data.kind, None | Some(PermissionRequestKind::Unknown))
            && (self
                .host
                .upgrade()
                .is_some_and(|h| h.auto_approves(&self.room, &data))
                || self.confirm(Value::from(&data)).await.unwrap_or(false))
        {
            PermissionResult::approve_once()
        } else {
            PermissionResult::reject(None)
        }
    }
}
#[async_trait]
impl UserInputHandler for Dialog {
    async fn handle(
        &self,
        _: SessionId,
        _: Option<RequestId>,
        question: String,
        choices: Option<Vec<String>>,
        allow_freeform: Option<bool>,
    ) -> Option<UserInputResponse> {
        self.question(question, choices, allow_freeform, Duration::from_secs(600))
            .await
    }
}

impl Dialog {
    async fn question(
        &self,
        question: String,
        choices: Option<Vec<String>>,
        allow_freeform: Option<bool>,
        wait: Duration,
    ) -> Option<UserInputResponse> {
        let key = Uuid::new_v4().to_string();
        let options = choices.unwrap_or_default();
        let mut text = question;
        for (n, s) in options.iter().enumerate() {
            text.push_str(&format!("\n{}. {s}", n + 1));
        }
        if !options.is_empty() {
            text.push_str("\n可填写选项编号或原文，数字优先按编号选择。");
        }
        let (tx, mut rx) = oneshot::channel();
        let (host, id, cancel) = self.pending(&key, tx, |a, k, tx| {
            a.inputs.insert(
                k,
                PendingInput {
                    original_id: key.clone(),
                    tx,
                    choices: options,
                    freeform: allow_freeform != Some(false),
                },
            );
        })?;
        host.action(
            &self.room,
            json!({"type":"chat/inputRequested","request":{"id":key,"questions":[
                {"kind":"text","id":"answer","message":text,"required":true}
            ]}}),
        )
        .ok()?;
        host.status(&self.room, &id, 24);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            response = tokio::time::timeout(wait, &mut rx) => response,
        };
        let answer = match response {
            Ok(value) => value.ok().flatten(),
            Err(_) => {
                // 与客户端提交共享房间锁，只有仍在等待的原问题才能发出超时终态。
                let mut store = host.store.lock();
                if let Some(active) = store
                    .rooms
                    .get_mut(&self.room)
                    .and_then(|r| r.active.as_mut())
                    && active.id == id
                    && !active.cancel.is_cancelled()
                    && let Some(key) = active
                        .inputs
                        .iter()
                        .find_map(|(id, input)| (input.original_id == key).then(|| id.clone()))
                {
                    active.inputs.remove(&key);
                    if let Err(e) = host.chat_locked(
                        &mut store,
                        &self.room,
                        json!({"type":"chat/inputCompleted","requestId":key,"response":"cancel"}),
                        None,
                    ) {
                        eprintln!("Agent Host 无法关闭超时问题 · {e}");
                    }
                    None
                } else {
                    rx.try_recv().ok().flatten()
                }
            }
        };
        host.status(&self.room, &id, 8);
        answer
    }
}

#[tokio::test]
async fn pending_approval_clears_the_chat_read_bit_in_live_actions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    for chat_read in [true, false] {
        let id = Uuid::new_v4().to_string();
        let session = uri("session", &id);
        let chat = uri("chat", &id);
        host.create(&json!({"provider":PROVIDER,"channel":session}), "test")?;
        let dispatch = |seq, channel: &str, action: Value| {
            host.dispatch(
                "test",
                json!({"channel":channel,"clientSeq":seq,"action":action}),
                false,
            )
        };
        dispatch(
            1,
            &chat,
            json!({"type":"chat/turnStarted","turnId":"turn","message":{"text":"/reconnect","origin":{"kind":"user"}}}),
        )?;
        if chat_read {
            dispatch(2, &chat, json!({"type":"chat/isReadChanged","isRead":true}))?;
        } else {
            dispatch(
                2,
                &session,
                json!({"type":"session/isReadChanged","isRead":true}),
            )?;
        }
        let mut live: ChatState = serde_json::from_value(host.snapshot(&chat)?["state"].clone())?;
        assert_eq!(live.status, if chat_read { 40 } else { 8 });
        let mut rx = host.channel.subscribe();
        let dialog = Dialog {
            host: Arc::downgrade(&host),
            room: id.clone(),
        };
        let approval = dialog.confirm(json!({"kind":"read"}));
        tokio::pin!(approval);
        assert!(futures::poll!(&mut approval).is_pending());
        let mut call = Value::Null;
        while let Ok(e) = rx.try_recv() {
            if e["params"]["channel"] == chat {
                let action = &e["params"]["action"];
                if action["type"] == "chat/toolCallReady" {
                    call = action["toolCallId"].clone();
                }
                ahp::reducers::apply_action_to_chat(
                    &mut live,
                    &serde_json::from_value(action.clone())?,
                );
            }
        }
        assert_eq!(host.snapshot(&session)?["state"]["status"], 24);
        assert_eq!(host.snapshot(&chat)?["state"]["status"], 24);
        assert_eq!(live.status, 24);
        dispatch(
            3,
            &chat,
            json!({"type":"chat/toolCallConfirmed","turnId":"turn","toolCallId":call,"approved":false,"reason":"denied"}),
        )?;
        assert!(!approval.await?);
        assert_eq!(host.snapshot(&chat)?["state"]["status"], 8);
    }
    host.stop();
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn expired_question_closes_only_its_input_while_approval_remains() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let auth = crate::auth::Auth::signed_in_fixture(dir.path())?;
    let services = Arc::new(Services::new(dir.path(), dir.path(), Some(auth), None));
    let held = services.plan_slot().get_or_init(std::future::pending);
    tokio::pin!(held);
    assert!(futures::poll!(&mut held).is_pending());
    let host = Host::new(services.clone(), Default::default())?;
    let id = Uuid::new_v4().to_string();
    host.create(
        &json!({"provider":PROVIDER,"channel":uri("session",&id)}),
        "test",
    )?;
    let chat = uri("chat", &id);
    let dispatch = |seq, action: Value| {
        host.dispatch(
            "test",
            json!({"channel":chat,"clientSeq":seq,"action":action}),
            false,
        )
    };
    dispatch(
        1,
        json!({"type":"chat/turnStarted","turnId":"turn","message":{"text":"/login chatgpt","origin":{"kind":"user"}}}),
    )?;
    let dialog = Dialog {
        host: Arc::downgrade(&host),
        room: id.clone(),
    };
    let mut events = host.channel.subscribe();
    let question = dialog.question(
        "test".into(),
        Some(vec!["valid".into()]),
        Some(false),
        Duration::from_millis(20),
    );
    tokio::pin!(question);
    assert!(futures::poll!(&mut question).is_pending());
    let approval = dialog.confirm(json!({"kind":"read"}));
    tokio::pin!(approval);
    assert!(futures::poll!(&mut approval).is_pending());
    let (key, call) = {
        let store = host.store.lock();
        let active = store.rooms[&id].active.as_ref().unwrap();
        (
            active.inputs.keys().next().unwrap().clone(),
            active.approvals.keys().next().unwrap().clone(),
        )
    };
    let session = uri("session", &id);
    dispatch(2, json!({"type":"chat/isReadChanged","isRead":true}))?;
    host.dispatch("test",json!({"channel":session,"clientSeq":3,"action":{"type":"session/isReadChanged","isRead":true}}),false)?;
    assert_eq!(host.snapshot(&chat)?["state"]["status"], 56);
    let mut updates = host.channel.subscribe();
    assert!(dispatch(2,json!({"type":"chat/inputCompleted","requestId":key,"response":"accept","answers":{"answer":{"state":"submitted","value":{"kind":"text","value":"wrong"}}}})).is_err());
    let retry = host.store.lock().rooms[&id]
        .active
        .as_ref()
        .unwrap()
        .inputs
        .keys()
        .next()
        .unwrap()
        .clone();
    assert_ne!(retry, key);
    let fresh = host.snapshot(&session)?;
    assert_eq!(host.snapshot(&chat)?["state"]["status"], 24);
    assert_eq!(host.list()["items"][0]["chats"][0]["status"], 24);
    assert_eq!(fresh["state"]["status"], 24);
    assert_eq!(fresh["state"]["chats"][0]["status"], 24);
    assert!(
        std::iter::from_fn(|| updates.try_recv().ok())
            .any(|e| e["method"] == "root/sessionSummaryChanged"
                && e["params"]["changes"]["status"] == 24
                && e["params"]["changes"]["chats"][0]["status"] == 24)
    );
    assert!(question.await.is_none());
    let snap = host.snapshot(&chat)?;
    assert_eq!(snap["state"]["status"], 24);
    assert!(
        host.store.lock().rooms[&id]
            .active
            .as_ref()
            .unwrap()
            .inputs
            .is_empty()
    );
    assert!(
        snap["state"]["activeTurn"]["responseParts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["request"]["id"] == retry && p["response"] == "cancel")
    );
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| e["params"]["action"]["type"] == "chat/inputCompleted"
                && e["params"]["action"]["requestId"] == retry)
    );
    dispatch(
        2,
        json!({"type":"chat/toolCallConfirmed","turnId":"turn","toolCallId":call,"approved":false,"reason":"denied"}),
    )?;
    assert!(!approval.await?);
    assert_eq!(host.snapshot(&chat)?["state"]["status"], 8);
    assert!(dispatch(3,json!({"type":"chat/inputCompleted","requestId":retry,"response":"accept","answers":{"answer":{"state":"submitted","value":{"kind":"text","value":"late"}}}})).is_err());
    host.stop();
    Ok(())
}

#[tokio::test]
async fn accepted_input_uses_synced_answers_unless_explicitly_overridden() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    host.create(
        &json!({"provider":PROVIDER,"channel":uri("session",&id)}),
        "test",
    )?;
    let chat = uri("chat", &id);
    let dispatch = |action: Value| {
        host.dispatch(
            "test",
            json!({"channel":chat,"clientSeq":1,"action":action}),
            false,
        )
    };
    dispatch(
        json!({"type":"chat/turnStarted","turnId":"turn","message":{"text":"/reconnect","origin":{"kind":"user"}}}),
    )?;
    let dialog = Dialog {
        host: Arc::downgrade(&host),
        room: id.clone(),
    };
    let value = |text: &str| json!({"state":"submitted","value":{"kind":"text","value":text}});
    for override_text in [None, Some("1")] {
        let mut question = UserInputHandler::handle(
            &dialog,
            SessionId::new("test"),
            None,
            "choose".into(),
            Some(vec!["first".into(), "second".into()]),
            Some(false),
        );
        assert!(futures::poll!(&mut question).is_pending());
        let key = host.store.lock().rooms[&id]
            .active
            .as_ref()
            .unwrap()
            .inputs
            .keys()
            .next()
            .unwrap()
            .clone();
        dispatch(
            json!({"type":"chat/inputAnswerChanged","requestId":key,"questionId":"answer","answer":value("2")}),
        )?;
        let mut completed =
            json!({"type":"chat/inputCompleted","requestId":key,"response":"accept"});
        if let Some(text) = override_text {
            completed["answers"]["answer"] = value(text);
        }
        dispatch(completed.clone())?;
        let answer = question.await.context("未收到已同步的回答")?;
        assert_eq!(
            answer.answer,
            if override_text.is_none() {
                "second"
            } else {
                "first"
            }
        );
        assert!(!answer.was_freeform);
        assert!(dispatch(completed).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn accepted_answers_are_delivered_as_the_displayed_choices_or_free_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    host.create(
        &json!({"provider":PROVIDER,"channel":uri("session",&id)}),
        "test",
    )?;
    let chat = uri("chat", &id);
    host.dispatch("test",json!({"channel":chat,"clientSeq":1,"action":{"type":"chat/turnStarted","turnId":"turn","message":{"text":"/reconnect","origin":{"kind":"user"}}}}),false)?;
    let dialog = Dialog {
        host: Arc::downgrade(&host),
        room: id.clone(),
    };
    for (choices, free, text, expected) in [
        (["approved", "declined"], false, "2", "declined"),
        (["approved", "declined"], false, "approved", "approved"),
        (["approved", "declined"], true, "different", "different"),
        (["10", "20"], false, "10", "10"),
        (["2", "1"], false, "1", "2"),
    ] {
        let mut question = UserInputHandler::handle(
            &dialog,
            SessionId::new("test"),
            None,
            "choose".into(),
            Some(choices.map(str::to_owned).into()),
            Some(free),
        );
        assert!(futures::poll!(&mut question).is_pending());
        let key = host.store.lock().rooms[&id]
            .active
            .as_ref()
            .unwrap()
            .inputs
            .keys()
            .next()
            .unwrap()
            .clone();
        let submit = |key: &str, value: &str| {
            host.dispatch("test",json!({"channel":chat,"clientSeq":2,"action":{"type":"chat/inputCompleted","requestId":key,"response":"accept",
            "answers":{"answer":{"state":"submitted","value":{"kind":"text","value":value}}}}}),false)
        };
        let mut current = key.clone();
        if text == "10" {
            assert!(submit(&key, "invalid").is_err());
            assert!(futures::poll!(&mut question).is_pending());
            let snapshot = host.snapshot(&chat)?;
            let parts = snapshot["state"]["activeTurn"]["responseParts"]
                .as_array()
                .unwrap();
            let open = parts
                .iter()
                .filter(|p| p["request"].is_object() && p["response"].is_null())
                .collect::<Vec<_>>();
            assert_eq!(open.len(), 1);
            current = open[0]["request"]["id"].as_str().unwrap().into();
            assert_ne!(current, key, "一次性回答卡片已完成，不能复用");
            assert!(submit(&key, "1").is_err());
        }
        submit(&current, text)?;
        let delivered = question
            .await
            .context("AHP 接受了回答，但 SDK 收到 noResponse")?;
        assert_eq!(delivered.answer, expected);
        assert_eq!(delivered.was_freeform, free);
    }
    Ok(())
}
