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
        host.status(&self.room, 24);
        let approved = tokio::select! {
            biased;
            _=cancel.cancelled()=>false,
            v=tokio::time::timeout(Duration::from_secs(600),rx)=>v.ok().and_then(Result::ok).unwrap_or(false)
        };
        let (still_needed, expired) = {
            let mut store = host.store.lock();
            let active = store
                .rooms
                .get_mut(&self.room)
                .and_then(|r| r.active.as_mut())
                .filter(|a| a.id == id)
                .context("审批已失效")?;
            let expired = active.approvals.remove(&key).is_some();
            (
                !active.approvals.is_empty() || !active.inputs.is_empty(),
                expired,
            )
        };
        if !still_needed {
            host.status(&self.room, 8);
        }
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
        let key = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let (host, _, cancel) = self.pending(&key, tx, |a, k, t| {
            a.inputs.insert(k, t);
        })?;
        let options = choices.unwrap_or_default();
        let mut text = question;
        for (n, s) in options.iter().enumerate() {
            text.push_str(&format!("\n{}. {s}", n + 1));
        }
        host.action(
            &self.room,
            json!({"type":"chat/inputRequested","request":{"id":key,"questions":[
                {"kind":"text","id":"answer","message":text,"required":true}
            ]}}),
        )
        .ok()?;
        host.status(&self.room, 24);
        let answer = tokio::select! {
            _=cancel.cancelled()=>None,
            r=tokio::time::timeout(Duration::from_secs(600),rx)=>r.ok()?.ok()?
        };
        host.status(&self.room, 8);
        let answer = answer?;
        if let Some(value) = answer
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| options.get(n))
        {
            return Some(UserInputResponse {
                answer: value.clone(),
                was_freeform: false,
            });
        }
        if answer.is_empty() || allow_freeform == Some(false) {
            return None;
        }
        Some(UserInputResponse {
            answer,
            was_freeform: true,
        })
    }
}
