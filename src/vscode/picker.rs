//! 界面选项只存在于 VS Code 一侧。Runtime 始终持有真实型号及原生编排档位。
use super::models::{Catalog, FUSION, base, is_gpt};
use crate::{storage, wire::digest};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, fs, io::ErrorKind, path::PathBuf, sync::Arc};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Choice {
    id: String,
    effort: Option<String>,
    context: Option<String>,
}

fn fusion_target(id: &str) -> bool {
    matches!(id, "auto" | "fusion" | "hydrafusion" | "hydrafusion-max")
}

impl Choice {
    pub fn ordinary_auto(tier: &Value) -> bool {
        matches!(
            tier.as_str(),
            Some("balance" | "intelligence" | "efficiency")
        )
    }

    pub fn fast(&self) -> bool {
        self.id.ends_with("-fast")
    }

    pub fn fusion(&self) -> bool {
        base(&self.id) == FUSION
    }

    pub fn tier(&self) -> Option<&str> {
        self.effort.as_deref().filter(|_| self.fusion())
    }

    pub fn confirmed_tier(
        mut self,
        requested: &str,
        by_auto: bool,
        result: &Value,
    ) -> Option<Self> {
        let auto_for = |tier: &str| match tier {
            "high" => Some("hydrafusion"),
            "max" => Some("hydrafusion-max"),
            _ => None,
        };
        // 普通 Auto 尚未激活，但替代了待切换的 Fusion 档位时应显示生效档。
        if result["status"] == "pending"
            && Self::ordinary_auto(&result["pendingAutoTier"])
            && result["activatingAutoTier"].is_null()
            && ((by_auto && result["pendingAutoTier"] == requested)
                || (!by_auto
                    && requested == "standard"
                    && result["pendingFusionTier"] == "standard"))
            && result["supersededAutoTier"] == auto_for(self.tier()?)?
        {
            let effective = result["effectiveFusionTier"].as_str()?;
            if result["effectiveAutoTier"] == auto_for(effective)? {
                self.effort = Some(effective.into());
                return Some(self);
            }
        }
        let (tier, auto) = match result["status"].as_str()? {
            "pending" => (&result["pendingFusionTier"], &result["pendingAutoTier"]),
            "unchanged" => (&result["effectiveFusionTier"], &result["effectiveAutoTier"]),
            _ => return None,
        };
        let tier = tier.as_str()?;
        let expected = auto_for(tier)?;
        let confirmed = if by_auto {
            requested == expected && auto == expected
        } else {
            requested == tier
        };
        if !self.fusion() || !confirmed {
            return None;
        }
        self.effort = Some(tier.to_owned());
        Some(self)
    }

    pub fn matches(&self, id: &str) -> bool {
        if self.fusion() {
            fusion_target(id)
        } else {
            base(&self.id) == id
        }
    }

    pub fn project(&self, data: &mut Value, field: &str) {
        if !data[field].as_str().is_some_and(|id| self.matches(id)) {
            return;
        }
        data[field] = self.id.clone().into();
        if self.fusion() {
            data["reasoningEffort"] = self.effort.clone().into();
        }
    }

    pub fn sync(previous: Option<Self>, current: &Value) -> Option<Self> {
        let id = current["modelId"].as_str()?;
        let mut choice = previous.filter(|c| c.matches(id));
        if let Some(c) = choice.as_mut().filter(|c| c.fusion()) {
            let pending = &current["pendingAutoTier"];
            let tier = if Self::ordinary_auto(pending) && current["activatingAutoTier"].is_null() {
                // 普通 Auto 还未激活，失败时仍须沿用已生效的 Fusion 选择。
                Some(current["autoTier"].as_str()?)
            } else {
                pending
                    .as_str()
                    .or_else(|| current["activatingAutoTier"].as_str())
                    .or_else(|| current["autoTier"].as_str())
            };
            c.effort = match tier {
                Some("hydrafusion") => Some("high".into()),
                Some("hydrafusion-max") => Some("max".into()),
                Some(_) => return None,
                None => return choice,
            };
            return choice;
        }
        if !is_gpt(id) {
            return None;
        }
        Some(Self {
            id: choice.map_or_else(|| id.to_owned(), |c| c.id),
            effort: current["reasoningEffort"].as_str().map(str::to_owned),
            context: current["contextTier"].as_str().map(str::to_owned),
        })
    }

    pub fn effort(&self, model: &str) -> Option<&str> {
        if !self.fusion() && self.matches(model) {
            self.effort.as_deref()
        } else {
            None
        }
    }

    fn validate(&self, catalog: &Catalog) -> Result<()> {
        if self.fusion() {
            ensure!(
                matches!(self.effort.as_deref(), Some("high" | "max")),
                "HydraFusion 编排档位只支持 High 或 Max"
            );
            ensure!(
                !self.fast() || catalog.0.iter().any(|m| m.supports_fast),
                "订阅没有可用的 Fast 型号"
            );
        } else {
            let model = catalog.find(base(&self.id))?;
            ensure!(
                !self.fast() || model.supports_fast,
                "{} 当前不支持 Fast，请选择 Standard",
                model.slug
            );
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Picker {
    directory: Option<PathBuf>,
    sessions: Mutex<HashMap<String, Choice>>,
    restores: Mutex<HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>,
    notices: Mutex<HashMap<String, Vec<String>>>,
}

#[derive(Clone)]
pub(super) struct Change {
    pub session: Option<String>,
    pub choice: Option<Choice>,
    native_target: Option<String>,
    pub effort_only: bool,
    pub switching: bool,
}

impl Change {
    pub fn matches(&self, id: &str) -> bool {
        match &self.choice {
            Some(choice) => choice.matches(id),
            None => self
                .native_target
                .as_deref()
                .is_none_or(|target| target == id),
        }
    }

    pub fn switches_to_regular_model(&self) -> bool {
        self.switching
            && match &self.choice {
                Some(choice) => !choice.fusion(),
                None => self
                    .native_target
                    .as_deref()
                    .is_some_and(|id| !id.is_empty() && !fusion_target(id)),
            }
    }

    pub fn applied(&self, result: &Value) -> bool {
        if self.switching {
            return matches!(result["status"].as_str(), Some("applied" | "unchanged"))
                && result["deferred"] != true;
        }
        result["success"] != false
            && !matches!(
                result["status"].as_str(),
                Some("failed" | "rejected" | "not_found")
            )
    }
}

impl Picker {
    pub fn persistent(directory: PathBuf) -> Self {
        Self {
            directory: Some(directory),
            ..Self::default()
        }
    }

    pub fn current(&self, session: &str) -> Option<Choice> {
        self.sessions.lock().get(session).cloned()
    }

    pub fn begin_restore(
        &self,
        session: &str,
        id: u64,
        switching: bool,
    ) -> tokio::sync::watch::Receiver<bool> {
        let (tx, rx) = tokio::sync::watch::channel(switching);
        self.restores.lock().insert(session.into(), (id, tx));
        rx
    }

    pub fn switching(&self, session: &str, busy: bool) {
        if let Some((_, tx)) = self.restores.lock().get(session) {
            tx.send_replace(busy);
        }
    }

    pub fn restoring(&self, session: &str, id: u64) -> bool {
        self.restores
            .lock()
            .get(session)
            .is_some_and(|(current, _)| *current == id)
    }

    pub fn finish_restore(&self, session: &str, id: u64) -> bool {
        let mut pending = self.restores.lock();
        if pending
            .get(session)
            .is_none_or(|(current, _)| *current != id)
        {
            return false;
        }
        pending.remove(session);
        true
    }

    fn load(&self, session: &str) -> Result<Option<Choice>> {
        if let Some(choice) = self.current(session) {
            return Ok(Some(choice));
        }
        let Some(dir) = &self.directory else {
            return Ok(None);
        };
        let bytes = match fs::read(dir.join(digest(session))) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        serde_json::from_slice(&storage::protect(&bytes, false)?)
            .context("无法恢复速度偏好，请重新选择模型")
    }

    pub fn commit(&self, session: &str, choice: Option<Choice>) -> Result<()> {
        ensure!(!session.is_empty(), "无法关联速度选择与会话");
        self.restores.lock().remove(session);
        if let Some(dir) = &self.directory {
            let file = dir.join(digest(session));
            if let Some(saved) = choice.as_ref().filter(|c| c.fast() || c.fusion()) {
                storage::atomic(&file, &storage::protect(&serde_json::to_vec(saved)?, true)?)?;
            } else if let Err(e) = fs::remove_file(file)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        let mut sessions = self.sessions.lock();
        if let Some(choice) = choice {
            sessions.insert(session.into(), choice);
        } else {
            sessions.remove(session);
        }
        Ok(())
    }

    pub fn detach(&self, session: &str) {
        self.restores.lock().remove(session);
        self.sessions.lock().remove(session);
        self.notices.lock().remove(session);
    }

    pub fn prepare(
        &self,
        catalog: &Catalog,
        method: &str,
        params: &mut Value,
    ) -> Result<Option<Change>> {
        let switch = method == "session.model.switchTo";
        let resume = method == "session.resume";
        let effort_only = method == "session.model.setReasoningEffort";
        let field = if switch { "modelId" } else { "model" };
        let session = params["sessionId"].as_str().map(str::to_owned);
        let explicit = params[field].as_str();
        let previous = match session.as_deref() {
            Some(s) if resume => self.load(s)?,
            Some(s) if method != "session.create" => self.current(s),
            _ => None,
        };
        if effort_only && previous.is_none() {
            return Ok(None);
        }
        let options = if switch || effort_only {
            &*params
        } else {
            &params["inference"]
        };
        if explicit.is_none()
            && !resume
            && !effort_only
            && (previous.is_none()
                || (options["reasoningEffort"].is_null() && options["contextTier"].is_null()))
        {
            return Ok(None);
        }
        let selected = explicit.or_else(|| previous.as_ref().map(|c| c.id.as_str()));
        let Some(id) = selected
            .map(|s| s.strip_prefix("hydra-chatgpt/").unwrap_or(s))
            .filter(|id| is_gpt(id) || base(id) == FUSION)
        else {
            return Ok(Some(Change {
                session,
                choice: None,
                native_target: explicit.map(str::to_owned),
                effort_only: false,
                switching: switch,
            }));
        };
        let prior = previous.as_ref().filter(|p| base(&p.id) == base(id));
        let fusion = base(id) == FUSION;
        let setting = |name: &str, saved: Option<&String>| -> Result<Option<String>> {
            match options.get(name) {
                Some(Value::String(value)) => Ok(Some(value.clone())),
                Some(Value::Null) => Ok(None),
                None => Ok(saved.cloned()),
                _ => anyhow::bail!("模型设置 {name} 无效"),
            }
        };
        let choice = Choice {
            id: id.into(),
            effort: setting("reasoningEffort", prior.and_then(|p| p.effort.as_ref()))?
                .or_else(|| fusion.then(|| "high".into())),
            context: setting("contextTier", prior.and_then(|p| p.context.as_ref()))?,
        };
        choice.validate(catalog)?;
        let has_id = explicit.is_some();
        if fusion && (!resume || has_id || options.get("reasoningEffort").is_some()) {
            let tier = choice.effort.clone().context("缺少 Fusion 档位")?;
            if switch || effort_only {
                let object = params.as_object_mut().context("模型切换参数无效")?;
                object.remove("reasoningEffort");
                object.remove("autoTier");
                object.remove("modelCapabilities");
                if switch {
                    params["modelId"] = "auto".into();
                }
                params["fusionTier"] = tier.into();
            } else {
                if has_id {
                    params["model"] = "auto".into();
                }
                if let Some(inference) = params["inference"].as_object_mut() {
                    inference.remove("reasoningEffort");
                    inference.remove("capabilities");
                }
                ensure!(
                    params["github"].is_null() || params["github"].is_object(),
                    "SDK github 配置无效"
                );
                let capi = &mut params["github"]["capi"];
                ensure!(capi.is_null() || capi.is_object(), "SDK CAPI 配置无效");
                if let Some(capi) = capi.as_object_mut() {
                    capi.remove("autoTier");
                }
                capi["fusionTier"] = tier.into();
            }
        } else if !fusion && has_id {
            params[field] = base(&choice.id).into();
            if prior.is_some() && !resume {
                let options = if switch {
                    &mut *params
                } else {
                    &mut params["inference"]
                };
                ensure!(
                    options.is_null() || options.is_object(),
                    "SDK inference 格式无效"
                );
                for (key, value) in [
                    ("contextTier", &choice.context),
                    ("reasoningEffort", &choice.effort),
                ] {
                    if options.get(key).is_none()
                        && let Some(value) = value
                    {
                        options[key] = value.clone().into();
                    }
                }
            }
        } else if !fusion
            && method == "session.options.update"
            && options.get("contextTier").is_some()
        {
            // 仅更新窗口时不重选型号，但也要同步该型号的订阅上限。
            params["model"] = base(&choice.id).into();
            catalog.request(method, params)?;
            params
                .as_object_mut()
                .context("SDK 更新参数无效")?
                .remove("model");
        }
        Ok(Some(Change {
            session,
            choice: Some(choice),
            native_target: None,
            effort_only: effort_only && fusion,
            switching: switch,
        }))
    }

    pub fn speed(
        self: &Arc<Self>,
        session: &str,
        model: &str,
        supported: bool,
        role: Option<&str>,
    ) -> Result<Option<Speed>> {
        let Some(choice) = self.current(session).filter(Choice::fast) else {
            return Ok(None);
        };
        if choice.fusion() {
            ensure!(
                role.is_some(),
                "HydraFusion 未确认推理阶段，未提交 Fast 请求"
            );
        } else if !choice.matches(model) || role.is_some() {
            return Ok(None);
        }
        ensure!(
            supported || choice.fusion(),
            "{model} 不支持 Fast，请改选 Standard"
        );
        let label = match role {
            Some("judge" | "critic") => "审查",
            Some("draft" | "primary") => "起草",
            Some("repair" | "revision") => "修复",
            _ => "生成",
        };
        Ok(Some(Speed {
            picker: self.clone(),
            session: session.into(),
            label: format!("{label} {model}"),
            priority: supported,
        }))
    }

    pub fn notice(&self, session: &str) -> Option<String> {
        let entries = self.notices.lock().remove(session)?;
        Some(format!("Hydra · 已选 Fast：{}。", entries.join("；")))
    }
}

pub(super) struct Speed {
    picker: Arc<Picker>,
    session: String,
    label: String,
    pub priority: bool,
}

impl Speed {
    pub fn completed(self, actual: Option<&str>) {
        let reason = match (self.priority, actual) {
            (false, _) => "不支持 Fast，已用 Standard",
            (true, Some("priority" | "fast")) => return,
            (true, Some("default" | "standard")) => "实际为 Standard",
            _ => "上游未确认 Fast",
        };
        let mut notices = self.picker.notices.lock();
        let entries = notices.entry(self.session).or_default();
        let message = format!("{} {reason}", self.label);
        if !entries.contains(&message) {
            entries.push(message);
        }
    }
}
