use super::valid_id;
use anyhow::{Context, Result, ensure};
use copilot_sdk::CopilotHttpResponse;
use futures::StreamExt;
use serde_json::Value;

// 只读取有界副本，返回给 Runtime 的仍是 GitHub 的原始字节。
pub(super) async fn read(reply: &mut CopilotHttpResponse) -> Result<Value> {
    let mut data = Vec::new();
    while let Some(chunk) = reply.body.next().await {
        let chunk =
            chunk.map_err(|_| crate::router::upstream_error(502, "Fusion 方案未完整返回"))?;
        ensure!(
            data.len().saturating_add(chunk.len()) <= 512 * 1024,
            "Fusion 方案过大"
        );
        data.extend_from_slice(&chunk);
    }
    let plan = serde_json::from_slice(&data).context("无法识别 Fusion 方案")?;
    reply.body = Box::pin(futures::stream::once(async move {
        Ok(bytes::Bytes::from(data))
    }));
    Ok(plan)
}

// CAPI 使用 snake_case，Runtime 使用 camelCase，并可能补充备用、追问和升级目标。
pub(super) fn outside(
    value: &Value,
    allowed: impl Fn(&str, bool) -> bool,
) -> Result<Option<String>> {
    fn collect<'a>(v: &'a Value, root: bool, models: &mut Vec<(&'a str, bool)>) -> Result<()> {
        match v {
            Value::Object(o) => {
                for (k, v) in o {
                    let key = k.to_ascii_lowercase().replace('_', "");
                    if !v.is_null()
                        && key != "syntheticmodel"
                        && (key.ends_with("modelid") || key.ends_with("model"))
                    {
                        let id = v
                            .as_str()
                            .filter(|id| valid_id(id))
                            .context("Fusion 方案的模型标识无效")?;
                        // 只有顶层备用声明不代表已分配步骤；嵌套的修复和升级方案仍须完整检查。
                        let standby = root
                            && matches!(
                                k.as_str(),
                                "fallbackModel"
                                    | "fallbackModelId"
                                    | "fallback_model"
                                    | "fallback_model_id"
                            );
                        models.push((id, standby));
                    } else {
                        collect(v, false, models)?;
                    }
                }
            }
            Value::Array(a) => {
                for v in a {
                    collect(v, false, models)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    let mut ids = Vec::new();
    collect(value, true, &mut ids)?;
    ensure!(!ids.is_empty(), "Fusion 方案缺少可核对的模型");
    Ok(ids
        .into_iter()
        .find_map(|(id, standby)| (!allowed(id, standby)).then(|| id.to_owned())))
}
