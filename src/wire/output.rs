//! Codex consumes completed output items as they arrive. Copilot Runtime
//! resolves tool requests from the final Responses envelope. Retain finished
//! items for one stream only. Do not infer an action from partial arguments.
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(crate) struct CompletedOutput {
    pub(crate) confirmed_incomplete: bool,
    items: Vec<Value>,
    announced: Vec<Announcement>,
    item_ids: HashSet<String>,
    response_id: Option<String>,
    received_data: bool,
    calls: HashSet<String>,
    invalid: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("响应标识与开始事件不一致")]
pub(crate) struct ResponseIdConflict {
    pub isolated: bool,
}

struct Announcement {
    id: String,
    kind: String,
    call_id: Option<String>,
    name: Option<String>,
    phase: Option<String>,
    role: Option<String>,
    namespace: Option<String>,
}

impl CompletedOutput {
    pub(crate) fn only_created(&self) -> bool {
        self.response_id.is_some() && !self.received_data
    }
    fn tool_input(item: &Value) -> Option<&str> {
        match item["type"].as_str()? {
            "function_call" => item["arguments"].as_str(),
            "custom_tool_call" => item["input"].as_str(),
            _ => None,
        }
    }

    pub(crate) fn last_tool_has_input(&self) -> bool {
        self.items
            .last()
            .and_then(Self::tool_input)
            .is_some_and(|text| !text.trim().is_empty())
    }

    fn completed_tool(item: &Value) -> Option<(&str, &str)> {
        if item["status"] != "completed" || item["name"].as_str().is_none_or(str::is_empty) {
            return None;
        }
        Some((
            item["call_id"].as_str().filter(|s| !s.is_empty())?,
            Self::tool_input(item)?,
        ))
    }

    pub(crate) fn terminal_tool_has_input(&self, response: &Value) -> bool {
        if self.invalid
            || !self.announced.is_empty()
            || response["status"] != "completed"
            || response["id"].as_str().is_none_or(str::is_empty)
        {
            return false;
        }
        let mut calls = HashSet::new();
        let mut found = false;
        for item in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                matches!(
                    item["type"].as_str(),
                    Some("function_call" | "custom_tool_call")
                )
            })
        {
            let Some((call, input)) = Self::completed_tool(item) else {
                return false;
            };
            if !calls.insert(call) {
                return false;
            }
            found |= !input.trim().is_empty();
        }
        found
    }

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
            if index != self.announced.len() as u64 || !self.item_ids.insert(id.into()) {
                return false;
            }
            self.announced.push(Announcement {
                id: id.into(),
                kind: kind.into(),
                call_id: i["call_id"].as_str().map(str::to_owned),
                name: i["name"].as_str().map(str::to_owned),
                phase: i["phase"].as_str().map(str::to_owned),
                role: i["role"].as_str().map(str::to_owned),
                namespace: i["namespace"].as_str().map(str::to_owned),
            });
            return true;
        }
        if index != self.items.len() as u64
            || self.announced.get(self.items.len()).is_none_or(|a| {
                a.id != id
                    || a.kind != kind
                    || a.call_id.as_ref().is_some_and(|call| i["call_id"] != *call)
                    || a.name.as_ref().is_some_and(|name| i["name"] != *name)
                    || a.phase.as_ref().is_some_and(|phase| i["phase"] != *phase)
                    || a.role.as_ref().is_some_and(|role| i["role"] != *role)
            })
        {
            return false;
        }
        if matches!(kind, "function_call" | "custom_tool_call") {
            let Some((call, _)) = Self::completed_tool(i) else {
                return false;
            };
            if !self.calls.insert(call.into()) {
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
    pub(crate) fn complete_envelope(&mut self, e: &mut Value) -> Result<bool> {
        if matches!(
            e["type"].as_str(),
            Some(
                "response.created"
                    | "response.completed"
                    | "response.failed"
                    | "response.incomplete"
                    | "response.cancelled"
            )
        ) && let Some(id) = e["response"]["id"].as_str().filter(|id| !id.is_empty())
        {
            if self.response_id.as_deref().is_some_and(|prior| prior != id) {
                bail!(ResponseIdConflict {
                    isolated: !self.received_data && e["type"] == "response.completed"
                });
            }
            if e["type"] == "response.created" {
                self.received_data |= self.response_id.is_some()
                    || e["response"]
                        .get("status")
                        .is_some_and(|s| s != "in_progress")
                    || !e["response"]["error"].is_null()
                    || !e["response"]["incomplete_details"].is_null()
                    || !e["response"]["usage"].is_null();
                self.response_id = Some(id.to_owned());
            } else if e["type"] == "response.incomplete"
                && self.response_id.as_deref() == Some(id)
                && e["response"]["status"] == "incomplete"
                && e["response"]["error"].is_null()
            {
                self.confirmed_incomplete = true;
            }
        }
        if e["type"] == "response.output_item.done"
            && matches!(
                e["item"]["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            )
            && let Some(index) = e["output_index"]
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
            && let Some(announced) = self.announced.get(index)
            && let (Some(before), Some(after)) = (
                announced.namespace.as_deref(),
                e["item"]["namespace"].as_str(),
            )
            && before != after
        {
            bail!("工具调用的命名空间与开始事件不一致");
        }
        self.received_data |= e["type"] != "response.created"
            || e["response"]["id"].as_str().is_none_or(str::is_empty)
            || !(e["response"]["output"].is_null()
                || e["response"]["output"]
                    .as_array()
                    .is_some_and(Vec::is_empty));
        Ok(self.assemble(e))
    }

    fn confirmed_text(&self, id: &str, require_phase: bool, allow_progress: bool) -> bool {
        if self.response_id.as_deref() != Some(id) {
            return false;
        }
        let mut messages = self
            .items
            .iter()
            .rev()
            .filter(|i| i["type"] == "message")
            .peekable();
        let Some(item) = messages.next() else {
            return false;
        };
        let complete = |message: &Value| {
            message["role"] == "assistant"
                && message["status"] == "completed"
                && message["content"].as_array().is_some_and(|parts| {
                    !parts.is_empty()
                        && parts.iter().all(|p| {
                            p["type"] == "output_text"
                                && p["text"].as_str().is_some_and(|s| !s.trim().is_empty())
                        })
                })
        };
        let progress = messages.peek().is_some();
        complete(item)
            && (item["phase"] == "final_answer"
                || (!progress && !require_phase && item["phase"].is_null()))
            && messages
                .all(|prior| allow_progress && prior["phase"] == "commentary" && complete(prior))
    }

    fn assemble(&mut self, e: &mut Value) -> bool {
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
        let Some(response) = e.get_mut("response") else {
            return false;
        };
        let Some(fields) = response.as_object() else {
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
        // 纯文字精简终帧还要匹配起始 ID，不能把中间说明或部分文字当作最终回答。
        let compact = response["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .is_some_and(|id| {
                let simple =
                    fields.len() == 1 || (fields.len() == 2 && response["usage"].is_object());
                let with_metadata = fields.len() == 3
                    && response["usage"].is_object()
                    && response["usage_metadata"].as_object().is_some_and(|meta| {
                        meta.len() == 1 && meta.get("amount").is_some_and(Value::is_string)
                    });
                if !self.calls.is_empty() {
                    let with_transformations = fields.len() == 3
                        && response["usage"].is_object()
                        && response["input_transformations"].is_array();
                    return simple || with_metadata || with_transformations;
                }
                let final_text = response["usage"].is_object()
                    && fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "id" | "usage" | "output" | "end_turn"))
                    && fields.get("end_turn").is_none_or(|end| end == true)
                    && (!fields.contains_key("output") || count == Some(0));
                let allow_progress = (simple && response["usage"].is_object())
                    || (final_text && fields.len() == 3 && response["end_turn"] == true);
                (simple || final_text || with_metadata)
                    && self.confirmed_text(id, !simple, allow_progress)
            });
        if !consistent
            || self.items.is_empty()
            || (!compact && response["status"] != "completed")
            || !response["error"].is_null()
            || !response["incomplete_details"].is_null()
            || !(response["output"].is_null() || count == Some(0))
        {
            return false;
        }
        if compact {
            response["status"] = "completed".into();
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
            assert!(!output.complete_envelope(e).unwrap());
            assert_eq!(original, *e);
        }
        (output.complete_envelope(&mut end).unwrap(), end)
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
    fn omitted_tool_namespace_remains_compatible() {
        let end = json!({"type":"response.completed","response":{"id":"R"}});
        for (before, after) in [
            (None, Some("functions")),
            (Some("workspace"), None),
            (Some("functions"), Some("functions")),
        ] {
            let mut frames = events();
            if let Some(ns) = before {
                frames[4]["item"]["namespace"] = ns.into();
            }
            if let Some(ns) = after {
                frames[5]["item"]["namespace"] = ns.into();
            }
            let expected = frames[5]["item"].clone();
            let (changed, completed) = replay(frames, end.clone());
            assert!(changed);
            assert_eq!(completed["response"]["output"][2], expected);
        }
    }

    #[test]
    fn only_an_empty_identified_start_can_extend_interrupted_tool_history() {
        let created = json!({"type":"response.created","response":{"id":"r","status":"in_progress","output":[]}});
        for (frames, expected) in [
            (vec![], false),
            (vec![created.clone()], true),
            (vec![created.clone(), created.clone()], false),
            (
                vec![json!({"type":"response.created","response":{"output":[]}})],
                false,
            ),
            (
                vec![
                    json!({"type":"response.created","response":{"id":"r","output":[{"type":"message"}]}}),
                ],
                false,
            ),
            (
                vec![
                    created,
                    json!({"type":"response.output_text.delta","delta":"partial"}),
                ],
                false,
            ),
        ] {
            let mut output = CompletedOutput::default();
            for mut frame in frames {
                output.complete_envelope(&mut frame).unwrap();
            }
            assert_eq!(output.only_created(), expected);
        }
    }

    #[test]
    fn compact_end_turn_and_empty_output_do_not_expand_tool_recovery() {
        for end in [
            json!({"id":"r","usage":{},"end_turn":true}),
            json!({"id":"r","usage":{},"output":[]}),
            json!({"id":"r","usage":{},"end_turn":false,"output":[]}),
        ] {
            let frame = json!({"type":"response.completed","response":end});
            assert_eq!(replay(events(), frame.clone()), (false, frame));
        }
    }

    #[test]
    fn compact_completion_does_not_revive_ambiguous_tool_calls() {
        for response in [
            json!({"id":"response-id"}),
            json!({"id":"response-id","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}),
            json!({"id":"response-id","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"usage_metadata":{"amount":"0.125"}}),
            json!({"id":"response-id","usage":{},"input_transformations":[{"type":"reasoning","id":"rs-1","action":"removed","reason":"prefix_mismatch"}]}),
        ] {
            let end = json!({"type":"response.completed","response":response});
            for case in 0..6 {
                let mut frames = events();
                match case {
                    0 => {
                        frames.pop();
                    }
                    1 => frames[2]["item"]["call_id"] = "different".into(),
                    2 => frames[2]["item"]["name"] = "different".into(),
                    3 => frames[5]["item"]["status"] = "cancelled".into(),
                    4 => {
                        let mut output = CompletedOutput::default();
                        output
                            .complete_envelope(
                                &mut json!({"type":"response.created","response":{"id":"other"}}),
                            )
                            .unwrap();
                        for frame in &mut frames {
                            output.complete_envelope(frame).unwrap();
                        }
                        let error = output.complete_envelope(&mut end.clone()).unwrap_err();
                        assert!(!error.downcast_ref::<ResponseIdConflict>().unwrap().isolated);
                        continue;
                    }
                    _ => {
                        frames[4]["item"]["id"] = "c".into();
                        frames[5]["item"]["id"] = "c".into();
                    }
                }
                assert_eq!(
                    replay(frames, end.clone()),
                    (false, end.clone()),
                    "case {case}"
                );
            }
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
