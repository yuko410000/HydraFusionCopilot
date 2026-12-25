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
    digest(serde_json::to_vec(&("copilot-codex-v1", account, session, branch)).expect("strings"))
}
fn hash(v: &Value) -> [u8; 32] {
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
fn clean_tool(mut t: Value) -> Result<Value> {
    let keys: &[&str] = match t["type"].as_str() {
        Some("function") => &["type", "name", "description", "parameters", "strict"],
        Some("custom") => &["type", "name", "description", "format"],
        _ => bail!("订阅通道仅支持由 Copilot 执行的函数和自定义工具"),
    };
    ensure!(
        t["name"].as_str().is_some_and(|s| !s.is_empty()),
        "工具名缺失"
    );
    t.as_object_mut()
        .unwrap()
        .retain(|k, _| keys.contains(&k.as_str()));
    Ok(t)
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
            _ => {
                let safe = if kind.len() <= 48
                    && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    kind
                } else {
                    "unknown"
                };
                bail!("订阅接口无法回放历史类型 {safe}，未发送")
            }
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
        let tools = tools
            .drain(..)
            .map(clean_tool)
            .collect::<Result<Vec<_>>>()?;
        body["tools"] = json!([{"type":"namespace","name":"functions",
            "description":"Local tools provided and executed by the Copilot agent.","tools":tools}]);
        if raw["parallel_tool_calls"].is_boolean() {
            body["parallel_tool_calls"] = raw["parallel_tool_calls"].take();
        }
        if !raw["tool_choice"].is_null() {
            let choice = raw["tool_choice"].take();
            ensure!(
                matches!(choice.as_str(), Some("auto" | "required" | "none")),
                "不支持的工具选择策略"
            );
            body["tool_choice"] = choice;
        }
    }
    Ok(body)
}

mod output;
pub(crate) use output::CompletedOutput;
