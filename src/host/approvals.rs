//! One default chat per AHP session. Publish both channels from one setting.
//! Only a client configuration action (never user/model text or a tool's
//! arguments) can enable automatic tool approval. It is not serialized to disk.
use super::*;
use anyhow::bail;
use copilot_sdk::{PermissionRequestData, PermissionRequestKind};
use std::path::{Component, Path, PathBuf};

/// VS Code supplies these workspace-relative paths in session configuration.
/// Consume only the file locations reported by the SDK, never parse a diff.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SensitiveLocation {
    path: String,
    is_directory: bool,
}
pub(super) fn locations(config: &Value) -> Result<Vec<SensitiveLocation>> {
    let Some(v) = config.get("sensitiveEditLocations") else {
        return Ok(vec![]);
    };
    let entries: Vec<SensitiveLocation> =
        serde_json::from_value(v.clone()).context("敏感路径列表无效")?;
    for loc in &entries {
        ensure!(
            !loc.path.is_empty()
                && Path::new(&loc.path)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "敏感路径应相对于工作区"
        );
    }
    Ok(entries)
}

fn protected(entries: &[SensitiveLocation], cwd: &Path, data: &PermissionRequestData) -> bool {
    if entries.is_empty() || data.kind != Some(PermissionRequestKind::Write) {
        return false;
    }
    let raw = data.extra.get("permissionRequest").unwrap_or(&data.extra);
    let ok = |path: &Value| -> bool {
        let Some(path) = path.as_str().filter(|p| !p.is_empty()) else {
            return false;
        };
        let path = Path::new(path);
        if !crate::permission::local_disk(path)
            || path.components().any(|c| c == Component::ParentDir)
        {
            return false;
        }
        let normalize = |p: &Path| -> PathBuf {
            #[cfg(windows)]
            {
                let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
                PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
            }
            #[cfg(unix)]
            {
                // WSL 挂载盘可能不区分大小写，但目录分隔符仍是斜杠。
                PathBuf::from(p.to_string_lossy().to_lowercase())
            }
        };
        let file = normalize(&cwd.join(path));
        entries.iter().all(|loc| {
            let sensitive = normalize(&cwd.join(&loc.path));
            file != sensitive && !(loc.is_directory && file.starts_with(&sensitive))
        })
    };
    if !ok(&raw["fileName"]) || (!raw["resolvedPath"].is_null() && !ok(&raw["resolvedPath"])) {
        return true;
    }
    if raw["fileEdits"].is_null() {
        return false;
    }
    let Some(edits) = raw["fileEdits"].as_array() else {
        return true;
    };
    edits.iter().any(|edit| {
        (edit["before"].is_null() && edit["after"].is_null())
            || ["before", "after"]
                .iter()
                .any(|key| !edit[*key].is_null() && !ok(&edit[*key]["path"]))
    })
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Approval {
    #[default]
    Manual,
    All,
}
impl Approval {
    pub(super) fn requested(config: &Value) -> Result<Self> {
        match config.get("autoApprove") {
            None | Some(Value::Null) => Ok(Self::Manual),
            Some(v) if v == "default" => Ok(Self::Manual),
            Some(v) if v == "autoApprove" => Ok(Self::All),
            _ => bail!("只支持手动审批或允许全部"),
        }
    }
    pub(super) fn check(self, restricted: bool) -> Result<()> {
        ensure!(!restricted || self == Self::Manual, "当前策略要求手动审批");
        Ok(())
    }
    pub(super) fn values(self) -> Value {
        json!({"autoApprove":if self==Self::All {"autoApprove"} else {"default"}})
    }
    fn session_values(self, protected: &[SensitiveLocation]) -> Value {
        let mut values = self.values();
        values["sensitiveEditLocations"] = json!(protected);
        values
    }
    pub(super) fn config(self, restricted: bool, protected: &[SensitiveLocation]) -> Value {
        let mut prop = json!({"type":"string","title":"工具权限","description":"此会话使用的工具审批方式",
            "enum":["default"],"enumLabels":["手动审批"],"enumDescriptions":["每次请求权限时询问"],
            "default":"default","sessionMutable":true,"chatMutable":true});
        let effective = if restricted {
            Self::Manual
        } else {
            prop["enum"] = json!(["default", "autoApprove"]);
            prop["enumLabels"] = json!(["手动审批", "允许全部"]);
            prop["enumDescriptions"] = json!([
                "每次请求权限时询问",
                "允许此会话直接运行工具、执行命令和写入文件。强制人工审批仍然有效。"
            ]);
            self
        };
        json!({"schema":{"type":"object","properties":{"autoApprove":prop,
            "sensitiveEditLocations":{"type":"array","title":"敏感编辑位置","readOnly":true,"sessionMutable":true,
            "items":{"type":"object","title":"敏感位置","properties":{"path":{"type":"string","title":"路径"},"isDirectory":{"type":"boolean","title":"目录"}},"required":["path","isDirectory"]}}
        }},"values":effective.session_values(protected)})
    }
}
impl Host {
    pub(super) fn set_approval(
        &self,
        store: &mut Store,
        id: &str,
        from_chat: bool,
        action: &Value,
        origin: Option<&Value>,
    ) -> Result<()> {
        let values = &action["config"];
        let map = values.as_object().context("权限配置无效")?;
        ensure!(
            map.keys()
                .all(|k| k == "autoApprove" || (!from_chat && k == "sensitiveEditLocations")),
            "不支持此会话设置"
        );
        let current = store.rooms.get(id).context("会话不存在")?.approval;
        let sensitive = if map.contains_key("sensitiveEditLocations") {
            Some(locations(values)?)
        } else {
            None
        };
        let mode = if map.contains_key("autoApprove") || action["replace"] == true {
            Approval::requested(values)?
        } else {
            current
        };
        mode.check(store.restricted)?;
        let changed = mode != current;
        if from_chat || changed {
            self.chat_locked(
                store,
                id,
                json!({"type":"chat/configChanged","config":mode.values(),"replace":true}),
                origin.filter(|_| from_chat).cloned(),
            )?;
        }
        let room = store.rooms.get_mut(id).context("会话不存在")?;
        room.approval = mode;
        if let Some(paths) = sensitive {
            room.protected = paths;
        }
        let session_values = mode.session_values(&room.protected);
        if !from_chat || changed {
            self.emit_locked(
                store,
                &uri("session", id),
                json!({"type":"session/configChanged","config":session_values,"replace":true}),
                origin.filter(|_| !from_chat).cloned(),
                None,
            );
        }
        Ok(())
    }
    pub(super) fn reset_approvals(&self, restricted: bool) {
        let mut store = self.store.lock();
        store.restricted |= restricted;
        let ids: Vec<_> = store
            .rooms
            .iter()
            .filter(|(_, r)| r.approval == Approval::All)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if self
                .set_approval(
                    &mut store,
                    &id,
                    false,
                    &json!({"config":Approval::Manual.values()}),
                    None,
                )
                .is_err()
            {
                // Even if the client reducer could not consume a change, revoke it.
                if let Some(r) = store.rooms.get_mut(&id) {
                    r.approval = Approval::Manual;
                }
            }
        }
    }
    pub(super) fn auto_approves(&self, id: &str, data: &PermissionRequestData) -> bool {
        if !data.host_auto_approval_allowed()
            || data.managed_approval_required == Some(true)
            || data.managed_settings_enabled
        {
            return false;
        }
        let store = self.store.lock();
        !store.restricted
            && store.rooms.get(id).is_some_and(|room| {
                room.approval == Approval::All
                    && !protected(&room.protected, &self.services.cwd, data)
                    && room
                        .active
                        .as_ref()
                        .is_some_and(|a| !a.cancel.is_cancelled())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edits_cover_moves_and_resolved_locations() -> Result<()> {
        let cwd = Path::new(if cfg!(windows) {
            r"C:\sample"
        } else {
            "/sample"
        });
        let config = json!({"sensitiveEditLocations":[{"path":".github/agents","isDirectory":true},{"path":"rules.md","isDirectory":false}]});
        let entries = locations(&config)?;
        let denied = |request: Value| {
            let data: PermissionRequestData =
                serde_json::from_value(json!({"kind":"write","permissionRequest":request}))
                    .unwrap();
            protected(&entries, cwd, &data)
        };
        assert!(denied(json!({"fileName":".GitHub/Agents/agent.md"})));
        assert!(denied(
            json!({"fileName":"normal","resolvedPath":cwd.join("RULES.md")})
        ));
        #[cfg(windows)]
        assert!(denied(
            json!({"fileName":"normal","resolvedPath":r"\\?\C:\sample\RULES.md"})
        ));
        assert!(denied(
            json!({"fileName":"out.md","fileEdits":[{"before":{"path":"rules.md"},"after":{"path":"out.md"}}]})
        ));
        assert!(denied(json!({"fileName":"out.md","fileEdits":[{}]})));
        assert!(!denied(json!({"fileName":".github/agents-other/agent.md"})));
        assert!(!denied(json!({"fileName":"rules.md.bak"})));
        assert!(
            locations(
                &json!({"sensitiveEditLocations":[{"path":"../outside","isDirectory":true}]})
            )
            .is_err()
        );
        assert!(Approval::All.check(true).is_err());
        Ok(())
    }
}
