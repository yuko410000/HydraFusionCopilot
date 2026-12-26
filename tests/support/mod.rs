#![allow(dead_code)]
use anyhow::{Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream;
use hydra_fusion_copilot::{
    catalog::{Model, catalog},
    router::{Inference, StreamBody},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::sync::Notify;
use uuid::Uuid;

pub fn models() -> Result<Vec<Model>> {
    catalog(&json!({"models":[
        {"slug":"gpt-6.3-astra","display_name":"Astra","visibility":"list","context_window":272000,
         "max_context_window":872000,"input_modalities":["text","image"],
         "supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"},{"effort":"high"},{"effort":"xhigh"},{"effort":"max"},{"effort":"ultra"},{"effort":"persistent"}]},
        {"slug":"gpt-test","visibility":"list","context_window":128000}
    ]}))
}

pub enum Answer {
    Text(&'static str),
    SparseText(&'static str),
    Summarized(&'static str),
    Commentary(&'static str),
    View(String),
    NarratedView(String),
    Tasks(usize),
    Patch(String),
    SparsePatch(String),
    Gated(Arc<Notify>, &'static str),
    Frames(Vec<Value>),
    Slow,
    Error(&'static str),
    Broken,
}
#[derive(Default)]
pub struct Fake {
    pub log: Mutex<Vec<Value>>,
    pub completed: Mutex<Vec<Vec<Value>>>,
    queue: Mutex<VecDeque<Answer>>,
    // Summary calls can race the primary model. They must never consume a
    // fixture intended for a tool or for the read-only judge.
    pub summaries: Mutex<Option<(String, &'static str)>>,
    pub waiting: Arc<Notify>,
}
impl Fake {
    pub fn next(&self, sequence: impl IntoIterator<Item = Answer>) {
        self.queue.lock().extend(sequence);
    }
}
#[async_trait]
impl Inference for Fake {
    async fn open(&self, body: Value) -> Result<StreamBody> {
        let summary = self
            .summaries
            .lock()
            .as_ref()
            .filter(|(key, _)| body["prompt_cache_key"] == *key)
            .map(|(_, s)| Answer::Text(s));
        self.log.lock().push(body);
        let id = Uuid::new_v4().simple().to_string();
        let what = summary
            .or_else(|| self.queue.lock().pop_front())
            .unwrap_or(Answer::Text("OK"));
        if let Answer::Gated(gate, _) = &what {
            self.waiting.notify_one();
            gate.notified().await;
        }
        let call = format!("call_{id}");
        let mid = format!("msg_{id}");
        let rid = format!("resp_{id}");
        let mut events = vec![
            json!({"type":"response.created","response":{"id":rid,"object":"response","status":"in_progress","output":[]}}),
        ];
        let sparse = matches!(what, Answer::SparsePatch(_) | Answer::SparseText(_));
        // A nonzero duration is required to test the native speed indicator.
        if matches!(what, Answer::SparseText(_)) {
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
        let narrated = matches!(what, Answer::NarratedView(_));
        let summarized = narrated || matches!(what, Answer::Summarized(_) | Answer::SparsePatch(_));
        let commentary = matches!(what, Answer::Commentary(_));
        let task = |n: usize| {
            let mid = format!("{mid}_{n}");
            let call = format!("{call}_{n}");
            let args = json!({"agent_type":"explore","description":"Check fixture","prompt":"Return the word checked.","mode":"sync","name":format!("checker{n}")}).to_string();
            (
                json!({"type":"function_call","namespace":"functions","id":mid,"name":"task","arguments":"","call_id":call,"status":"in_progress"}),
                json!({"type":"response.function_call_arguments.delta","item_id":mid,"output_index":n,"delta":args}),
                json!({"type":"response.function_call_arguments.done","item_id":mid,"output_index":n,"arguments":args}),
                json!({"type":"function_call","namespace":"functions","id":mid,"name":"task","arguments":args,"call_id":call,"status":"completed"}),
            )
        };
        let mut outputs = 1;
        let (start, delta, end, item) = match what {
            Answer::Text(text)
            | Answer::Gated(_, text)
            | Answer::SparseText(text)
            | Answer::Summarized(text)
            | Answer::Commentary(text) => (
                json!({"id":mid,"type":"message","role":"assistant","content":[],"status":"in_progress"}),
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":mid,"delta":text}),
                json!({"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":mid,"text":text}),
                json!({"id":mid,"type":"message","role":"assistant","content":[{"type":"output_text","text":text}],"status":"completed"}),
            ),
            Answer::View(path) | Answer::NarratedView(path) => {
                let args = json!({"path":path}).to_string();
                (
                    json!({"type":"function_call","namespace":"functions","id":mid,"name":"view","arguments":"","call_id":call,"status":"in_progress"}),
                    json!({"type":"response.function_call_arguments.delta","item_id":mid,"output_index":0,"delta":args}),
                    json!({"type":"response.function_call_arguments.done","item_id":mid,"output_index":0,"arguments":args}),
                    json!({"type":"function_call","namespace":"functions","id":mid,"name":"view","arguments":args,"call_id":call,"status":"completed"}),
                )
            }
            Answer::Tasks(count) => {
                outputs = count;
                task(0)
            }
            Answer::Patch(input) | Answer::SparsePatch(input) => (
                json!({"type":"custom_tool_call","namespace":"functions","id":mid,"name":"apply_patch","input":"","call_id":call,"status":"in_progress"}),
                json!({"type":"response.custom_tool_call_input.delta","output_index":0,"item_id":mid,"delta":input}),
                json!({"type":"response.custom_tool_call_input.done","output_index":0,"item_id":mid,"input":input}),
                json!({"type":"custom_tool_call","namespace":"functions","id":mid,"name":"apply_patch","input":input,"call_id":call,"status":"completed"}),
            ),
            Answer::Frames(frames) => {
                return Ok(Box::pin(stream::iter(
                    frames.into_iter().map(|v| Ok(v.to_string())),
                )));
            }
            Answer::Slow => {
                self.waiting.notify_one();
                return Ok(Box::pin(stream::once(async {
                    tokio::time::sleep(Duration::from_secs(180)).await;
                    Ok(String::new())
                })));
            }
            Answer::Broken => {
                return Ok(Box::pin(stream::once(async {
                    Ok(json!({"type":"response.output_text.delta","delta":"partial"}).to_string())
                })));
            }
            Answer::Error(message) => bail!("{message}"),
        };
        let mut output = vec![];
        for (n, (start, delta, end, item)) in std::iter::once((start, delta, end, item))
            .chain((1..outputs).map(task))
            .enumerate()
        {
            events.extend([
                json!({"type":"response.output_item.added","output_index":n,"item":start}),
                delta,
                end,
                json!({"type":"response.output_item.done","output_index":n,"item":item}),
            ]);
            output.push(item);
        }
        events.push(json!({"type":"response.completed","response":{"id":rid,"object":"response","status":"completed","output":output,
                 "usage":{"input_tokens":2000,"output_tokens":40,"total_tokens":2040,
                 "input_tokens_details":{"cached_tokens":1280,"cache_write_tokens":512},
                 "output_tokens_details":{"reasoning_tokens":7}}}}));
        // Replay a large, token-sized stream without a paid request. The
        // final done event still carries the same complete patch as in SSE.
        if events[2]["type"] == "response.custom_tool_call_input.delta"
            && let Some(text) = events[2]["delta"]
                .as_str()
                .filter(|s| s.is_ascii() && s.len() >= 30000)
        {
            let template = events[2].clone();
            let chunks = text
                .as_bytes()
                .chunks(4)
                .map(|bytes| {
                    let mut event = template.clone();
                    event["delta"] = std::str::from_utf8(bytes).unwrap().into();
                    event
                })
                .collect::<Vec<_>>();
            events.splice(2..3, chunks);
        }
        if commentary {
            events[1]["item"]["phase"] = "commentary".into();
            events[4]["item"]["phase"] = "commentary".into();
            events[5]["response"]["output"][0]["phase"] = "commentary".into();
        }
        if narrated {
            for event in &mut events[1..] {
                if event.get("output_index").is_some() {
                    event["output_index"] = 1.into();
                }
            }
            let key = format!("msg_note_{id}");
            let note = "I will check the example.";
            let item = json!({"id":key,"type":"message","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":note,"annotations":[],"logprobs":[]}]});
            events.last_mut().unwrap()["response"]["output"]
                .as_array_mut()
                .unwrap()
                .insert(0, item.clone());
            events.splice(1..1, [
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":key,"status":"in_progress","phase":"commentary","content":[]}}),
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":key,"delta":note}),
                json!({"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":key,"text":note}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
            ]);
        }
        if summarized {
            for next in &mut events[1..] {
                if let Some(index) = next["output_index"].as_u64() {
                    next["output_index"] = (index + 1).into();
                }
            }
            let key = format!("rs_{id}");
            let rs = json!({"id":key,"type":"reasoning","status":"completed","encrypted_content":"opaque-test-only","summary":[{"type":"summary_text","text":"Checking example"}]});
            events.last_mut().unwrap()["response"]["output"]
                .as_array_mut()
                .unwrap()
                .insert(0, rs.clone());
            events.splice(1..1, [
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":key,"status":"in_progress","summary":[]}}),
                json!({"type":"response.reasoning_summary_part.added","output_index":0,"item_id":key,"summary_index":0,"part":{"type":"summary_text","text":""}}),
                json!({"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":key,"summary_index":0,"delta":"Checking "}),
                json!({"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":key,"summary_index":0,"delta":"example"}),
                json!({"type":"response.reasoning_summary_text.done","output_index":0,"item_id":key,"summary_index":0,"text":"Checking example"}),
                json!({"type":"response.output_item.done","output_index":0,"item":rs})
            ]);
        }
        self.completed.lock().push(
            events.last().unwrap()["response"]["output"]
                .as_array()
                .unwrap()
                .clone(),
        );
        if sparse {
            events.last_mut().unwrap()["response"]["output"] = json!([]);
        }
        let text = events
            .iter()
            .map(|v| {
                format!(
                    "event: {}\r\ndata: {v}\r\n\r\n",
                    v["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        let chunks = text
            .as_bytes()
            .chunks(51)
            .map(Bytes::copy_from_slice)
            .map(Ok)
            .collect::<Vec<_>>();
        Ok(hydra_fusion_copilot::plan::frames(Box::pin(stream::iter(
            chunks,
        ))))
    }
}

pub(crate) mod agent_host;
mod benchmark;
mod cache;
mod runtime;

impl crate::router::Router {
    async fn sample(
        &self,
        p: &crate::catalog::Profile,
        sid: &str,
        raw: Value,
        branch: &mut crate::router::Branch,
        turn: &mut crate::router::Turn,
        events: &crate::events::Events,
    ) -> Result<()> {
        let prepared = self.prepare(p, sid, raw, branch)?;
        self.reserve()?;
        let mut download = prepared.open().await?;
        while download.read(events, true).await?.is_some() {}
        turn.reports.push(download.monitor.finish()?);
        branch.prefix = Some(download.prefix);
        Ok(())
    }
}

/// Do not leave disposable native sessions in the authenticated user's
/// history when an assertion fails or the fixture times out.
pub(crate) async fn checked(
    service: &crate::engine::Services,
    run: impl Future<Output = Result<()>>,
) -> Result<()> {
    use futures::FutureExt;
    let result = std::panic::AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(170), run))
        .catch_unwind()
        .await;
    service.shutdown().await;
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
