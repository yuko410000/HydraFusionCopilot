//! Codex consumes completed output items as they arrive. Copilot Runtime
//! resolves tool requests from the final Responses envelope. Retain finished
//! items for one stream only. Do not infer an action from partial arguments.
use serde_json::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(crate) struct CompletedOutput {
    items: Vec<Value>,
    announced: Vec<(String, String)>,
    calls: HashSet<String>,
    invalid: bool,
}

impl CompletedOutput {
    fn remember(&mut self, event: &Value, added: bool) -> bool {
        let Some(index) = event["output_index"].as_u64() else {
            return false;
        };
        let i = &event["item"];
        let (Some(id), Some(kind)) = (i["id"].as_str(), i["type"].as_str()) else {
            return false;
        };
        if id.is_empty()
            || !matches!(
                kind,
                "function_call" | "custom_tool_call" | "message" | "reasoning"
            )
        {
            return false;
        }
        if added {
            if index != self.announced.len() as u64 {
                return false;
            }
            self.announced.push((id.into(), kind.into()));
            return true;
        }
        if index != self.items.len() as u64
            || self
                .announced
                .get(self.items.len())
                .is_none_or(|(known, t)| known != id || t != kind)
        {
            return false;
        }
        if matches!(kind, "function_call" | "custom_tool_call") {
            let key = if kind == "function_call" {
                "arguments"
            } else {
                "input"
            };
            let Some(call) = i["call_id"].as_str().filter(|s| !s.is_empty()) else {
                return false;
            };
            if i["status"] != "completed"
                || !i[key].is_string()
                || i["name"].as_str().is_none_or(str::is_empty)
                || !self.calls.insert(call.into())
            {
                return false;
            }
        } else if !i["status"].is_null() && i["status"] != "completed" {
            return false;
        }
        self.items.push(i.clone());
        true
    }

    /// Returns true only when a new terminal frame must be serialized.
    /// All ordinary events (including vendor extensions) pass byte-for-byte.
    pub(crate) fn complete_envelope(&mut self, e: &mut Value) -> bool {
        let added = e["type"] == "response.output_item.added";
        if added || e["type"] == "response.output_item.done" {
            if !self.invalid && !self.remember(e, added) {
                self.invalid = true;
                self.items.clear();
            }
            return false;
        }
        if e["type"] != "response.completed" {
            return false;
        }
        let Some(response) = e.get_mut("response").filter(|v| v.is_object()) else {
            return false;
        };
        let count = response["output"].as_array().map(Vec::len);
        let consistent = !self.invalid && self.items.len() == self.announced.len();
        if std::env::var_os("C3_DIAGNOSTICS").is_some() {
            eprintln!(
                "Plan · finished={} calls={} envelope={count:?} compatible={consistent}",
                self.items.len(),
                self.calls.len()
            );
        }
        // Never merge with a non-empty authoritative list. In particular,
        // do not re-introduce an item which was filtered or cancelled.
        if !consistent
            || self.items.is_empty()
            || response["status"] != "completed"
            || !response["error"].is_null()
            || !response["incomplete_details"].is_null()
            || !(response["output"].is_null() || count == Some(0))
        {
            return false;
        }
        response["output"] = Value::Array(std::mem::take(&mut self.items));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn events() -> Vec<Value> {
        let mut events = vec![];
        for (n,item) in [
            json!({"id":"rs","type":"reasoning","summary":[],"encrypted_content":"opaque"}),
            json!({"id":"c","type":"custom_tool_call","status":"completed","call_id":"one","input":"大小 🧪","name":"apply_patch"}),
            json!({"id":"f","type":"function_call","status":"completed","call_id":"two","arguments":"{}","name":"view"}),
        ].into_iter().enumerate(){
            events.push(json!({"type":"response.output_item.added","item":{"type":item["type"],"id":item["id"]},"output_index":n}));
            events.push(json!({"type":"response.output_item.done","item":item,"output_index":n}));
        }
        events
    }
    fn finish() -> Value {
        json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"output_tokens":9},"extra":"retained"}})
    }
    fn replay(mut events: Vec<Value>, mut end: Value) -> (bool, Value) {
        let mut output = CompletedOutput::default();
        for e in &mut events {
            let original = e.clone();
            assert!(!output.complete_envelope(e));
            assert_eq!(original, *e);
        }
        (output.complete_envelope(&mut end), end)
    }
    #[test]
    fn fills_only_empty_envelopes_and_keeps_output_order() {
        let items = events();
        for missing in [false, true] {
            let mut end = finish();
            if missing {
                end["response"].as_object_mut().unwrap().remove("output");
            }
            let (changed, actual) = replay(items.clone(), end);
            let mut expected = finish();
            expected["response"]["output"] =
                json!([items[1]["item"], items[3]["item"], items[5]["item"]]);
            assert!(changed);
            assert_eq!(actual, expected);
            assert_eq!(replay(items.clone(), expected.clone()), (false, expected))
        }
    }
    #[test]
    fn never_reconstructs_partial_ambiguous_or_failed_calls() {
        for case in 0..12 {
            let mut frames = events();
            let mut end = finish();
            match case {
                0 => {
                    frames.pop();
                }
                1 => frames[3]["item"]["id"] = "mismatch".into(),
                2 => frames[3]["item"]["status"] = "incomplete".into(),
                3 => frames[5]["item"]["call_id"] = "one".into(),
                4 => frames[3]["output_index"] = 5000.into(),
                5 => end["response"]["status"] = "failed".into(),
                6 => end["response"]["incomplete_details"] = json!({"reason":"content_filter"}),
                7 => end["response"]["output"] = json!([{"type":"message"}]),
                8 => frames[3]["item"]["input"] = Value::Null,
                9 => end["type"] = "response.incomplete".into(),
                10 => end["response"]["error"] = json!({"code":"request_stopped"}),
                _ => {
                    frames.remove(2);
                }
            }
            assert_eq!(replay(frames, end.clone()), (false, end), "case {case}");
        }
    }
}
