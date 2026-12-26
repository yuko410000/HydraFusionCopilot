//! Count only values actually reported by the subscription endpoint.
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, time::Instant};

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tokens {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
    pub written: Option<u64>,
    pub reasoning: Option<u64>,
}
impl Tokens {
    pub fn from_usage(u: &Value) -> Self {
        Self {
            input: u["input_tokens"].as_u64(),
            output: u["output_tokens"].as_u64(),
            cached: u["input_tokens_details"]["cached_tokens"].as_u64(),
            written: u["input_tokens_details"]["cache_write_tokens"].as_u64(),
            reasoning: u["output_tokens_details"]["reasoning_tokens"].as_u64(),
        }
    }
    pub fn merge(&self, rhs: &Self) -> Self {
        fn sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            a?.checked_add(b?)
        }
        Self {
            input: sum(self.input, rhs.input),
            output: sum(self.output, rhs.output),
            cached: sum(self.cached, rhs.cached),
            written: sum(self.written, rhs.written),
            reasoning: sum(self.reasoning, rhs.reasoning),
        }
    }
    pub fn hit_rate(&self) -> Option<f64> {
        let input = self.input?;
        let cached = self.cached?;
        (input > 0 && cached <= input).then(|| 100.0 * cached as f64 / input as f64)
    }
    pub fn cache_line(&self) -> String {
        let ratio = self
            .hit_rate()
            .map(|r| format!("{r:.1}%"))
            .unwrap_or_else(|| "—".into());
        let missed = self
            .input
            .zip(self.cached)
            .and_then(|(total, read)| total.checked_sub(read));
        format!(
            "命中 {} / {}（{}） · 未命中 {} · 写入 {}",
            amount(self.cached),
            amount(self.input),
            ratio,
            amount(missed),
            amount(self.written)
        )
    }
}
fn amount(n: Option<u64>) -> String {
    n.map_or_else(|| "未报告".into(), |n| n.to_string())
}
impl fmt::Display for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "输入 {} · 输出 {}（含思考 {}）· 缓存读取 {}{} · 写入 {}",
            amount(self.input),
            amount(self.output),
            amount(self.reasoning),
            amount(self.cached),
            self.hit_rate()
                .map(|n| format!(" ({n:.1}%)"))
                .unwrap_or_default(),
            amount(self.written)
        )
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Report {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    #[cfg(feature = "fusion-preview")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_stage: Option<String>,
    #[serde(default)]
    pub transfer: Option<Transfer>,
    pub tokens: Tokens,
    pub bytes: u64,
    pub prepare_ms: u64,
    pub headers_ms: u64,
    pub first_delta_ms: Option<u64>,
    #[serde(default)]
    pub first_summary_ms: Option<u64>,
    #[serde(default)]
    pub first_tool_ms: Option<u64>,
    pub first_text_ms: Option<u64>,
    pub total_ms: u64,
    pub prefix: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transfer {
    pub incremental: bool,
    pub sent: u64,
    pub sent_items: usize,
    pub total_items: usize,
}
impl fmt::Display for Transfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WSS {} · 发送 {}/{} 项 · {:.1} KiB",
            if self.incremental { "增量" } else { "完整" },
            self.sent_items,
            self.total_items,
            self.sent as f64 / 1024.0
        )
    }
}
impl Report {
    pub fn speed(&self) -> String {
        // Output includes reasoning tokens produced before the first delta.
        // Use the full request, not just the tail after the first summary.
        let span = self.total_ms;
        let tks = match self.tokens.output {
            Some(n) if span >= 10 && n > 0 => format!("{:.1} tk/s", n as f64 * 1000. / span as f64),
            _ => "— tk/s".into(),
        };
        let duration = self.total_ms.saturating_sub(self.headers_ms);
        let kb = if duration >= 10 && self.bytes > 0 {
            format!(
                "事件流 {:.1} KiB/s",
                self.bytes as f64 * 1000.0 / 1024.0 / duration as f64
            )
        } else {
            "事件流未计量".into()
        };
        format!("全程平均 {tks} · {kb}")
    }
}
pub fn ms(t: Option<u64>) -> String {
    t.map_or("—".into(), |n| format!("{n} ms"))
}
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(feature = "fusion-preview")]
        if let Some(stage) = &self.fusion_stage {
            writeln!(f, "{stage}")?;
        }
        write!(
            f,
            "{}\n{} · 本地 {} ms · {} {} ms · 首段 {} · 首次摘要 {} · 工具首段 {} · 正文首字 {} · 耗时 {} ms\n{}",
            self.tokens,
            self.speed(),
            self.prepare_ms,
            if self.transfer.is_some() {
                "请求发出"
            } else {
                "响应头"
            },
            self.headers_ms,
            ms(self.first_delta_ms),
            ms(self.first_summary_ms),
            ms(self.first_tool_ms),
            ms(self.first_text_ms),
            self.total_ms,
            self.transfer
                .as_ref()
                .map_or_else(|| self.prefix.clone(), |t| format!("{} · {t}", self.prefix))
        )
    }
}

pub const LIMIT: &str = "subscription_sharing_usage_limit_exceeded";
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
pub(crate) const EMPTY_TURN: &str =
    "模型没有返回最终回答（empty_turn）。已执行的工具可能已修改文件，请核对结果后再继续。";

fn diagnostic(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 140
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.[ ]".contains(&c))
        })
        .filter(|s| !s.starts_with("sk-") && !s.starts_with("eyJ"))
        .map(String::from)
}
pub(crate) fn failure_code(body: &Value) -> Option<String> {
    let e = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    diagnostic(&e["code"]).or_else(|| diagnostic(&e["type"]))
}
/// Do not reflect server-provided messages, prompts, headers or token content.
pub fn failure(status: u16, body: &Value) -> String {
    let e = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    let code = failure_code(body).unwrap_or_else(|| "request_failed".to_owned());
    let param = diagnostic(&e["param"])
        .map(|s| format!(" · 参数 {s}"))
        .unwrap_or_default();
    let hint = if code == LIMIT {
        format!(" · 套餐或应用共享额度受限，已暂停。请检查 {USAGE_URL}")
    } else if status == 401 {
        " · 授权无效，请重新登录".to_owned()
    } else if e["param"] == "reasoning.effort" {
        " · 本次未重试，可选择 /effort auto".to_owned()
    } else {
        String::new()
    };
    format!("ChatGPT HTTP {status} · {code}{param}{hint}")
}

pub(crate) fn summary_parts(item: &Value) -> impl Iterator<Item = &str> {
    item["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "summary_text")
        .filter_map(|part| part["text"].as_str().filter(|text| !text.is_empty()))
}

/// Metadata only. Codex decodes the event stream. Copilot assembles the
/// messages, tool arguments and history. Keep no second transcript here.
pub struct Monitor {
    start: Instant,
    stage: &'static str,
    has_text: bool,
    nonfinal_ids: std::collections::HashSet<String>,
    nonfinal_indices: std::collections::HashSet<u64>,
    terminal_message: Option<bool>,
    completed: bool,
    pub(crate) generated_bytes: u64,
    last_event: Instant,
    pub report: Report,
}
impl Monitor {
    pub(crate) fn note_tool_input(&mut self) {
        self.report
            .first_tool_ms
            .get_or_insert_with(|| self.start.elapsed().as_millis() as u64);
    }

    pub fn new(start: Instant, prepare_ms: u64, prefix: String) -> Self {
        Self {
            start,
            stage: "等待模型输出",
            has_text: false,
            nonfinal_ids: Default::default(),
            nonfinal_indices: Default::default(),
            terminal_message: None,
            completed: false,
            generated_bytes: 0,
            last_event: Instant::now(),
            report: Report {
                prepare_ms,
                headers_ms: start.elapsed().as_millis() as u64,
                prefix,
                ..Report::default()
            },
        }
    }
    fn observe_item(&mut self, item: &Value, time: u64) {
        match item["type"].as_str() {
            Some("message") => {
                self.terminal_message = Some(
                    !matches!(
                        item["phase"].as_str(),
                        Some("commentary" | "partial_answer")
                    ) && item["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|part| {
                            part["text"]
                                .as_str()
                                .or_else(|| part["refusal"].as_str())
                                .is_some_and(|s| !s.trim().is_empty())
                        }),
                );
                if self.terminal_message == Some(true) {
                    self.report.first_text_ms.get_or_insert(time);
                }
            }
            Some("function_call" | "custom_tool_call") => self.terminal_message = Some(false),
            _ => {}
        }
    }
    pub fn observe(&mut self, e: &Value) -> Result<()> {
        self.last_event = Instant::now();
        let time = self.start.elapsed().as_millis() as u64;
        let kind = e["type"].as_str().unwrap_or_default();
        self.stage = match kind {
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                "正在生成工具参数"
            }
            "response.output_text.delta" => "正在输出文字",
            _ if kind.starts_with("response.reasoning") => "模型正在思考",
            "response.output_item.added" if e["item"]["type"] == "reasoning" => "模型正在思考",
            _ => self.stage,
        };
        if kind == "response.output_item.done" && e["item"].is_object() {
            if std::env::var_os("C3_DIAGNOSTICS").is_some() {
                // Log only fixed, known categories. Never print the wire
                // object, tool arguments, account, item identifiers or text.
                let item = &e["item"];
                let category = match item["type"].as_str() {
                    Some("message") if item["phase"] == "commentary" => "commentary",
                    Some("message") if item["phase"] == "final_answer" => "final_answer",
                    Some("message") => "message",
                    Some("reasoning") => "reasoning",
                    Some("function_call" | "custom_tool_call") => item["name"]
                        .as_str()
                        .filter(|s| {
                            matches!(
                                *s,
                                "view"
                                    | "powershell"
                                    | "apply_patch"
                                    | "task_complete"
                                    | "reply_to_user"
                                    | "report_intent"
                                    | "final"
                                    | "final_answer"
                                    | "rg"
                                    | "glob"
                                    | "create"
                                    | "edit"
                                    | "task"
                            )
                        })
                        .unwrap_or("tool"),
                    _ => "other",
                };
                eprintln!("Plan · item={category} · elapsed={time}ms");
            }
            self.observe_item(&e["item"], time);
        }
        if (kind == "response.reasoning_summary_text.done"
            && e["text"].as_str().is_some_and(|text| !text.is_empty()))
            || (kind == "response.output_item.done"
                && e["item"]["type"] == "reasoning"
                && summary_parts(&e["item"]).next().is_some())
        {
            self.report.first_summary_ms.get_or_insert(time);
        }
        if kind == "response.output_item.added"
            && e["item"]["type"] == "message"
            && matches!(
                e["item"]["phase"].as_str(),
                Some("commentary" | "partial_answer")
            )
        {
            if let Some(id) = e["item"]["id"].as_str().filter(|id| !id.is_empty()) {
                self.nonfinal_ids.insert(id.to_owned());
            }
            if let Some(index) = e["output_index"].as_u64() {
                self.nonfinal_indices.insert(index);
            }
        }
        if kind == "response.output_text.delta"
            && let Some(chunk) = e["delta"].as_str()
            && !e["item_id"]
                .as_str()
                .is_some_and(|id| self.nonfinal_ids.contains(id))
            && !e["output_index"]
                .as_u64()
                .is_some_and(|i| self.nonfinal_indices.contains(&i))
        {
            self.has_text |= !chunk.trim().is_empty();
        }
        if let Some(delta) = e["delta"].as_str().filter(|d| !d.is_empty())
            && matches!(
                kind,
                "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta"
                    | "response.output_text.delta"
                    | "response.reasoning_summary_text.delta"
            )
        {
            self.report.first_delta_ms.get_or_insert(time);
            if kind == "response.reasoning_summary_text.delta" {
                self.report.first_summary_ms.get_or_insert(time);
            } else {
                self.generated_bytes += delta.len() as u64;
                if kind == "response.output_text.delta" {
                    self.report.first_text_ms.get_or_insert(time);
                } else {
                    self.report.first_tool_ms.get_or_insert(time);
                }
            }
        }
        if matches!(
            kind,
            "response.failed" | "response.incomplete" | "response.cancelled"
        ) {
            self.report.incomplete = true;
            self.report.tokens = Tokens::from_usage(&e["response"]["usage"]);
            self.report.total_ms = time;
        }
        match kind {
            "response.completed" => {
                ensure!(
                    !self.completed
                        && e["response"].is_object()
                        && e["response"].get("status").is_none_or(|s| s == "completed")
                        && e["response"]["error"].is_null()
                        && e["response"]["incomplete_details"].is_null(),
                    "响应终止状态异常"
                );
                self.completed = true;
                if let Some(items) = e["response"]["output"]
                    .as_array()
                    .filter(|items| !items.is_empty())
                {
                    for item in items {
                        self.observe_item(item, time);
                    }
                }
                if e["response"]["end_turn"] == false {
                    self.terminal_message = Some(false);
                }
                self.report.tokens = Tokens::from_usage(&e["response"]["usage"]);
                self.report.total_ms = time;
            }
            "error" | "response.failed" => {
                let detail = if kind == "error" { e } else { &e["response"] };
                return Err(crate::router::explicit_rejection(e)
                    .unwrap_or_else(|| anyhow::anyhow!("{}", self.event_error(detail))));
            }
            "response.incomplete" | "response.cancelled" => bail!("模型未完成回答 · {kind}"),
            _ => {}
        }
        Ok(())
    }
    fn event_error(&self, event: &Value) -> String {
        let message = failure(200, event);
        if self.report.transfer.is_some() {
            message.replacen("HTTP 200", "WebSocket", 1)
        } else {
            message
        }
    }
    pub fn finish(&self) -> Result<Report> {
        ensure!(
            self.completed,
            "流提前结束，未收到 response.completed，已停止重试"
        );
        Ok(self.report.clone())
    }
    pub fn complete(&self) -> bool {
        self.completed
    }
    pub(crate) fn interruption(&self) -> String {
        let protocol = if self.report.transfer.is_some() {
            "WSS"
        } else {
            "HTTPS"
        };
        let elapsed = self.start.elapsed();
        let idle = self.last_event.elapsed();
        if std::env::var_os("C3_DIAGNOSTICS").is_some() {
            eprintln!(
                "Plan · interrupted · {protocol} · stage={} elapsed={}ms idle={}ms bytes={}",
                self.stage,
                elapsed.as_millis(),
                idle.as_millis(),
                self.report.bytes
            );
        }
        format!(
            "{protocol} · {} · 已用 {} 秒 · 距上次事件 {} 秒",
            self.stage,
            elapsed.as_secs(),
            idle.as_secs()
        )
    }
    pub fn progress(&self, rate: f64) -> String {
        let time = self.start.elapsed().as_secs();
        let silence = self.last_event.elapsed().as_secs();
        if silence >= 10 {
            format!("{} · {time} 秒 · {silence} 秒未收到新事件", self.stage)
        } else if rate > 0.0 {
            format!(
                "{} · {time} 秒 · {:.1} KiB · {rate:.0} B/s",
                self.stage,
                self.generated_bytes as f64 / 1024.
            )
        } else {
            format!("{} · {time} 秒", self.stage)
        }
    }
    /// A progress delta before a tool call is not a terminal reply.
    pub fn has_answer(&self) -> bool {
        self.terminal_message.unwrap_or(self.has_text)
    }
}
