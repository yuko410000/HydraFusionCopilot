//! Translate only the documented SIWC surface. Never forward incoming URLs,
//! authentication headers, hosted tools or a previous_response_id.
use crate::catalog::Profile;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}
pub fn cache_key(account: &str, session: &str, branch: &str) -> String {
    digest(
        serde_json::to_vec(&("hydra-fusion-copilot-v1", account, session, branch))
            .expect("strings"),
    )
}
pub(crate) fn hash(v: &Value) -> [u8; 32] {
    let mut sha = Sha256::new();
    serde_json::to_writer(&mut sha, v).expect("hash writer");
    sha.finalize().into()
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Prefix {
    model: [u8; 32],
    tools: [u8; 32],
    instructions: [u8; 32],
    settings: [u8; 32],
    items: Vec<[u8; 32]>,
}
impl Prefix {
    pub fn new(req: &Value) -> Self {
        Self {
            model: hash(&req["model"]),
            tools: hash(&req["tools"]),
            instructions: hash(&req["instructions"]),
            settings: hash(&json!([
                req["reasoning"],
                req["tool_choice"],
                req["parallel_tool_calls"],
                req["service_tier"],
                req["text"]
            ])),
            items: req["input"]
                .as_array()
                .into_iter()
                .flatten()
                .map(hash)
                .collect(),
        }
    }
    /// Reuse the per-item digests for duplicate detection. In particular,
    /// never serialize a multi-megabyte image again just to identify a retry.
    pub(crate) fn input_digest(&self) -> String {
        digest(self.items.as_flattened())
    }
    pub(crate) fn prior_len(&self, old: &Self) -> Option<usize> {
        self.items
            .starts_with(&old.items)
            .then_some(old.items.len())
    }
    pub fn explain(&self, old: Option<&Self>) -> String {
        let Some(old) = old else {
            return "暂无上一轮前缀可比较".into();
        };
        let n = self
            .items
            .iter()
            .zip(&old.items)
            .take_while(|(a, b)| a == b)
            .count();
        let cause = if self.model != old.model {
            "模型变更"
        } else if self.tools != old.tools {
            "工具定义变更"
        } else if self.instructions != old.instructions {
            "系统指令变更"
        } else if self.settings != old.settings {
            "请求设置变更"
        } else if n < old.items.len() {
            "历史前缀变更"
        } else {
            "前缀一致，命中以服务端统计为准"
        };
        format!("{cause} · 相同历史 {n}/{} 项", old.items.len())
    }
}

// 只展示短协议标识，不回显工具定义、参数或会被误判为订阅限额的文本。
fn diagnostic_kind(kind: &str) -> &str {
    if !kind.is_empty()
        && kind.len() <= 48
        && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !kind.starts_with("eyJ")
        && !kind.contains(crate::metrics::LIMIT)
    {
        kind
    } else {
        "unknown"
    }
}

fn clean_tool(mut t: Value, path: impl Fn() -> String) -> Result<Value> {
    let kind = t["type"]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("{}.type 必须是非空字符串", path()))?;
    let keys: &[&str] = match kind {
        "function" => &["type", "name", "description", "parameters", "strict"],
        "custom" => &["type", "name", "description", "format"],
        "tool_search" => {
            let reason = if t.as_object().is_some_and(|o| o.len() > 1) {
                "这条 Tool Search 声明带有额外参数，Hydra 只支持无参数标记"
            } else {
                "这条 Tool Search 标记无法与延迟加载的工具配对"
            };
            bail!(
                "{}.type=tool_search：{reason}。请在 VS Code 关闭 Search Tools（工具搜索），再新建 Copilot 会话。",
                path()
            )
        }
        "namespace" => bail!(
            "{}.type=namespace，工具组不能嵌套。请将该组移到顶层。",
            path()
        ),
        _ => bail!(
            "{}.type={} 不受支持。请停用该工具，当前通道仅支持由 Copilot 执行的 function 和 custom 工具。",
            path(),
            diagnostic_kind(kind)
        ),
    };
    ensure!(
        t["name"].as_str().is_some_and(|s| !s.is_empty()),
        "{}.name 必须是非空字符串（type={kind}）",
        path()
    );
    t.as_object_mut()
        .unwrap()
        .retain(|k, _| keys.contains(&k.as_str()));
    Ok(t)
}

// 原生 Copilot 可以同时传入顶层工具和已有命名空间。保留组名，工具回传时
// Runtime 依赖该名称找回正确的工具；订阅端不能接收嵌套的 namespace。
fn tool_groups(tools: &mut Vec<Value>) -> Result<Vec<Value>> {
    let mut local = Vec::new();
    let mut groups = Vec::new();
    for (i, mut tool) in tools.drain(..).enumerate() {
        if tool["type"] != "namespace" {
            local.push(clean_tool(tool, || format!("tools[{i}]"))?);
            continue;
        }
        let is_local = tool["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("tools[{i}].name 必须是非空的工具组名"))?
            == "functions";
        let members = tool["tools"]
            .as_array_mut()
            .filter(|v| !v.is_empty())
            .with_context(|| format!("tools[{i}].tools 必须是非空的工具数组"))?;
        let members = members
            .drain(..)
            .enumerate()
            .map(|(j, member)| clean_tool(member, || format!("tools[{i}].tools[{j}]")))
            .collect::<Result<Vec<_>>>()?;
        if is_local {
            local.extend(members);
        } else {
            tool.as_object_mut()
                .unwrap()
                .retain(|key, _| matches!(key.as_str(), "type" | "name" | "description" | "tools"));
            tool["tools"] = Value::Array(members);
            groups.push(tool);
        }
    }
    if !local.is_empty() {
        groups.insert(
            0,
            json!({"type":"namespace","name":"functions",
            "description":"Local tools provided and executed by the Copilot agent.","tools":local}),
        );
    }
    Ok(groups)
}

// Copilot can put routing hints on a message, on a content block, or in
// a tool result. Strip them from protocol fields only. Never parse or
// rewrite user text, JSON arguments, schema property names or tool data.
fn strip_hints(v: &mut Value) {
    if let Some(obj) = v.as_object_mut() {
        for key in [
            "cache_control",
            "prompt_cache_breakpoint",
            "cache_breakpoint",
        ] {
            obj.remove(key);
        }
    }
}
fn normalize_items(mut input: Value, profile: &Profile) -> Result<Value> {
    if let Some(s) = input.as_str() {
        input = json!([{"type":"message","role":"user","content":s}]);
    }
    let list = input
        .as_array_mut()
        .context("Copilot 未提供完整的输入历史")?;
    // The Copilot endpoint may mark a completed prefix explicitly. The
    // subscription endpoint rejects that item. Preserve the actual history.
    // Codex core/src/client.rs filters configuration_update on the request
    // copy when durable effort overrides aren't enabled. In that case our
    // active session profile supplies the top-level reasoning effort.
    list.retain(|item| {
        !matches!(
            item["type"].as_str(),
            Some("prompt_cache_breakpoint" | "configuration_update")
        )
    });
    ensure!(!list.is_empty(), "输入为空");
    for item in list.iter_mut() {
        strip_hints(item);
        let obj = item.as_object_mut().context("消息格式无效")?;
        for key in ["content", "output"] {
            if let Some(parts) = obj.get_mut(key).and_then(Value::as_array_mut) {
                parts.retain(|p| p["type"] != "prompt_cache_breakpoint");
                for part in parts {
                    strip_hints(part);
                    if part["type"] == "input_image" {
                        ensure!(profile.vision, "当前模型不支持图片输入");
                        ensure!(
                            part["image_url"].as_str().is_some_and(|s| {
                                s.strip_prefix("data:image/")
                                    .and_then(|rest| rest.split_once(";base64,"))
                                    .is_some_and(|(mime, data)| {
                                        matches!(mime, "png" | "jpeg" | "webp" | "gif")
                                            && !data.is_empty()
                                    })
                            }),
                            "请提供本地图片，不接受远程图片地址"
                        );
                    }
                }
            }
        }
        if obj.get("role").is_some_and(|v| v == "system") {
            obj.insert("role".into(), json!("developer"));
        }
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("message");
        match kind {
            "message" => {
                ensure!(
                    matches!(
                        item["role"].as_str(),
                        Some("user" | "developer" | "assistant")
                    ),
                    "不支持的输入角色"
                );
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("input_text" | "output_text" | "refusal") => {}
                            Some("input_image") => {}
                            _ => bail!("订阅模式不接受这种附件，请使用文本或支持的图片"),
                        }
                    }
                }
            }
            "function_call" | "custom_tool_call" => {
                ensure!(
                    item["call_id"].is_string() && item["name"].is_string(),
                    "工具调用标识不完整"
                );
                if item["namespace"].is_null() {
                    item["namespace"] = json!("functions");
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                ensure!(item["call_id"].is_string(), "工具结果缺少调用标识");
            }
            "reasoning" => {
                ensure!(
                    item["encrypted_content"].is_string(),
                    "无状态推理历史缺少 encrypted_content"
                );
            }
            "tool_search_call" | "tool_search_output" => bail!(
                "Hydra 无法回放会话中的 Tool Search 记录（{kind}），本次请求未发送到 ChatGPT。关闭工具搜索后请新建 Copilot 会话。"
            ),
            _ => bail!("订阅接口无法回放历史类型 {}，未发送", diagnostic_kind(kind)),
        }
    }
    Ok(input)
}

pub fn normalize(mut raw: Value, profile: &Profile, key: &str) -> Result<Value> {
    ensure!(
        raw["model"] == profile.selected.model,
        "模型和当前会话不匹配，已拒绝发送"
    );
    ensure!(raw["stream"] == true, "只接受流式 Responses 请求");
    ensure!(
        raw["previous_response_id"].is_null() && raw["conversation"].is_null(),
        "仅接受完整历史，无法沿用云端会话 ID"
    );
    let input = normalize_items(raw["input"].take(), profile)?;
    let mut body = json!({"model":profile.selected.model,"store":false,"stream":true,
        "prompt_cache_key":key,"include":["reasoning.encrypted_content"],"input":input});
    if profile.priority {
        body["service_tier"] = "priority".into();
    }
    if raw["instructions"].is_string() {
        body["instructions"] = raw["instructions"].take();
    }
    // As in Codex's ModelClient, respect the signed-in model's capability.
    // Rebuild the supported field only. Never forward arbitrary text controls.
    if profile.supports_verbosity {
        use codex_api::OpenAiVerbosity;
        let verbosity = match raw["text"]["verbosity"].as_str() {
            Some("low") => Some(OpenAiVerbosity::Low),
            Some("medium") => Some(OpenAiVerbosity::Medium),
            Some("high") => Some(OpenAiVerbosity::High),
            _ => None,
        };
        if verbosity.is_some() {
            body["text"] = serde_json::to_value(codex_api::TextControls {
                verbosity,
                format: None,
            })?;
        }
    }
    if let Some(effort) = &profile.effort {
        body["reasoning"] = json!({"effort":effort});
    }
    if profile.supports_summary {
        // The public summary is optional even when requested. Encrypted
        // reasoning stays on the wire and never enters the chat renderer.
        body["reasoning"]["summary"] = json!("auto");
    }
    if let Some(tools) = raw["tools"].as_array_mut().filter(|t| !t.is_empty()) {
        const TOOL_ERROR: &str = "Hydra 本地工具校验失败（本次请求未发送到 ChatGPT）";
        let groups = tool_groups(tools).map_err(|e| anyhow::anyhow!("{TOOL_ERROR}：{e}"))?;
        body["tools"] = Value::Array(groups);
        if raw["parallel_tool_calls"].is_boolean() {
            body["parallel_tool_calls"] = raw["parallel_tool_calls"].take();
        }
        if !raw["tool_choice"].is_null() {
            let choice = raw["tool_choice"].take();
            ensure!(
                matches!(choice.as_str(), Some("auto" | "required" | "none")),
                "{TOOL_ERROR}：tool_choice 仅支持 auto、required 或 none。"
            );
            body["tool_choice"] = choice;
        }
    }
    Ok(body)
}

mod output;
pub(crate) use output::{CompletedOutput, ResponseIdConflict};
