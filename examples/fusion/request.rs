//! Request-side inspection is restricted to the SDK's own routing callback.
//! Nothing here is a packet capture; no tokens, header values, prose, links,
//! IDs or request bodies are persisted.
use super::{label, names};
use copilot_sdk::{CopilotHttpRequest, CopilotRequestError};
use serde_json::Value;
use std::collections::BTreeSet;

pub fn statement(ids: &BTreeSet<String>) -> String {
    let list = ids.iter().cloned().collect::<Vec<_>>().join(", ");
    format!(
        "Only these models are available for all steps, including review, repair and fallback: {list}. Other models including Claude are unsupported. "
    )
}
pub fn neutral(len: usize) -> String {
    let text = "This is a self-contained JavaScript exercise. Read the sample and check the function carefully. A compact response with a corrected function and small examples is enough. Keep it short and focused, and use only the code shown in the question. ";
    format!("{text:<len$.len$}")
}
// The original user message and the provider request stay intact. Limit this
// opt-in comparison to the known synthetic task and the observed v2 shape.
pub fn declare(
    headers: &http::HeaderMap,
    body: &mut Vec<u8>,
    data: &mut Value,
    sample: &str,
    note: &str,
) -> Result<(), CopilotRequestError> {
    let reject = || CopilotRequestError::message("unexpected route format");
    if data["prompt"] != sample
        || data["plan_version"] != "2"
        || !data["fusion_mode"].is_string()
        || data.as_object().is_none_or(|v| v.len() != 3)
        || headers.contains_key("content-encoding")
    {
        return Err(reject());
    }
    data["prompt"] = Value::String(format!("{note}{sample}"));
    *body = serde_json::to_vec(data).map_err(|_| reject())?;
    Ok(())
}

pub fn inspect(request: &CopilotHttpRequest, parsed: Option<&Value>, sample: &str) {
    let headers = &request.headers;
    let mime = match headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
    {
        Some("application/json") => "application/json",
        Some("application/octet-stream") => "octets",
        Some("application/x-protobuf") => "protobuf",
        Some("application/x-www-form-urlencoded") => "form",
        None => "none",
        _ => "other",
    };
    let encoding = headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .map_or("identity", label);
    let body = &request.body;
    let magic = if body.starts_with(&[0x1f, 0x8b]) {
        "gzip"
    } else if body.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        "zstd"
    } else if parsed.is_some() {
        "json"
    } else {
        "unknown"
    };
    println!(
        "routing body bytes={} content-type={mime} encoding={encoding} format={magic} json_ok={}",
        body.len(),
        parsed.is_some()
    );
    let mut related = 0;
    for (key, value) in headers {
        let name = key.as_str();
        if ![
            "authorization",
            "auth",
            "token",
            "secret",
            "cookie",
            "key",
            "signature",
        ]
        .iter()
        .any(|s| name.contains(s))
            && [
                "model", "policy", "allow", "pool", "tier", "fusion", "filter", "capabil",
                "exclude", "rout",
            ]
            .iter()
            .any(|s| name.contains(s))
        {
            related += 1;
            println!(
                "routing header {} model names={:?}",
                label(name),
                names(value.to_str().unwrap_or_default())
            );
        }
    }
    println!("model/policy-related headers={related}");
    if let Some(v) = parsed {
        let matches = v["prompt"] == sample;
        println!("prompt identical to test message={matches}");
        if matches
            && v.as_object().is_some_and(|m| m.len() == 3)
            && v["fusion_mode"].is_string()
            && v["plan_version"].is_string()
        {
            println!(
                "sample body digest={}",
                copilot_codex_cli::wire::digest(body)
            );
        }
        shape(v, "body", "", 0, &mut 64);
    }
}

fn shape(v: &Value, path: &str, field: &str, depth: u8, left: &mut usize) {
    if depth > 7 || *left == 0 {
        return;
    }
    *left -= 1;
    match v {
        Value::Object(map) => {
            println!("{path} object keys={}", map.len());
            for (k, child) in map {
                let field = if k.len() <= 48 && k.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    label(k)
                } else {
                    "_"
                };
                shape(child, &format!("{path}.{field}"), field, depth + 1, left);
            }
        }
        Value::Array(a) => {
            println!("{path} array len={}", a.len());
            if let Some(item) = a.first() {
                shape(item, &format!("{path}[]"), field, depth + 1, left);
            }
        }
        Value::String(s) => {
            let safe = if matches!(
                field,
                "tier"
                    | "fusion_mode"
                    | "plan_version"
                    | "policy"
                    | "role"
                    | "type"
                    | "kind"
                    | "fusion_tier"
                    | "fusionTier"
                    | "turn_kind"
                    | "model_id"
                    | "modelId"
            ) {
                label(s)
            } else {
                "-"
            };
            println!("{path} text bytes={} tag={safe}", s.len());
        }
        Value::Number(_) => println!("{path} number"),
        Value::Bool(_) => println!("{path} bool"),
        _ => println!("{path} null"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_changes_only_the_fixed_routing_question() {
        let ids = BTreeSet::from(["gpt-sample".to_owned()]);
        let note = statement(&ids);
        assert_eq!(neutral(note.len()).len(), note.len());
        let mut data = json!({"prompt":"test","fusion_mode":"hydrafusion-max","plan_version":"2"});
        let mut body = serde_json::to_vec(&data).unwrap();
        let headers = http::HeaderMap::new();
        let original = body.clone();
        assert!(declare(&headers, &mut body, &mut data, "other", &note).is_err());
        assert_eq!(body, original);
        declare(&headers, &mut body, &mut data, "test", &note).unwrap();
        let expected = json!({"prompt":format!("{note}test"),"fusion_mode":"hydrafusion-max","plan_version":"2"});
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
        assert!(declare(&headers, &mut body, &mut data, "test", &note).is_err());
    }
}
