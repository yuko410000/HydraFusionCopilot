//! VS Code uses the current model call for its context ring when there is
//! no live SDK snapshot. Only turnTokenTotals sums repeated prompt prefixes.
use crate::metrics::{Report, Tokens};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct TurnUsage {
    totals: Option<Tokens>,
    latest: Option<Value>,
}

impl TurnUsage {
    pub(super) fn update(
        &mut self,
        session: &str,
        turn: &str,
        model: &Value,
        main: bool,
        report: &Report,
    ) -> Value {
        let tokens = &report.tokens;
        let total = self
            .totals
            .take()
            .map_or_else(|| tokens.clone(), |t| t.merge(tokens));
        // A summary or a child agent consumes tokens but has a different
        // context. Keep the parent call (including its original event ID).
        if main {
            let mut usage = json!({"model":model,"_meta":{"hydraFusionCopilot":{
                "speed":report.speed(),"lastRequestPrefix":report.prefix,
                "durationMs":report.total_ms,"firstTextMs":report.first_text_ms,
                "firstSummaryMs":report.first_summary_ms,"firstToolMs":report.first_tool_ms
            }}});
            for (name, count) in [
                ("inputTokens", tokens.input),
                ("outputTokens", tokens.output),
                ("cacheReadTokens", tokens.cached),
            ] {
                if let Some(n) = count {
                    usage[name] = n.into();
                }
            }
            if report.total_ms > 0 && tokens.output.is_some() {
                usage["_meta"]["vscode.modelCall"] = json!({
                    "schemaVersion":1,"sdkSessionId":session,"eventId":Uuid::new_v4().to_string(),
                    "model":model,"turnId":turn,"durationMs":report.total_ms,
                    "timeToFirstTokenMs":report.first_delta_ms,
                    "outputTtftMs":report.first_text_ms.into_iter().chain(report.first_tool_ms).min(),
                    "inputTokens":tokens.input,"outputTokens":tokens.output,
                    "cacheReadTokens":tokens.cached
                });
            }
            self.latest = Some(usage);
        }
        let mut usage = self
            .latest
            .clone()
            .unwrap_or_else(|| json!({"model":model}));
        let meta = &mut usage["_meta"]["hydraFusionCopilot"];
        #[cfg(feature = "fusion-preview")]
        if let Some(stage) = &report.fusion_stage {
            meta["fusionStage"] = json!(stage);
        }
        meta["cacheHitPercent"] = json!(total.hit_rate());
        meta["reasoningTokens"] = json!(total.reasoning);
        meta["cacheWriteTokens"] = json!(total.written);
        if let (Some(input), Some(output), Some(cached)) = (total.input, total.output, total.cached)
        {
            usage["_meta"]["turnTokenTotals"] = json!([{"model":model,"inputTokens":input,
                "outputTokens":output,"cachedTokens":cached}]);
        }
        self.totals = Some(total);
        usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(input: u64, output: u64, cached: u64) -> Report {
        Report {
            tokens: Tokens {
                input: Some(input),
                output: Some(output),
                cached: Some(cached),
                ..Default::default()
            },
            total_ms: 100,
            ..Default::default()
        }
    }

    #[test]
    fn repeated_history_and_background_calls_do_not_fill_the_context_window() {
        let mut usage = TurnUsage::default();
        let model = json!("chatgpt:sample");
        for _ in 0..16 {
            usage.update("sdk", "turn", &model, true, &report(55000, 400, 50000));
        }
        let latest = usage.update("sdk", "turn", &model, true, &report(73343, 347, 71306));
        let after = usage.update("sdk", "turn", &model, false, &report(94000, 120, 100));
        assert_eq!(after["inputTokens"], 73343);
        assert_eq!(after["outputTokens"], 347);
        assert_eq!(after["cacheReadTokens"], 71306);
        assert_eq!(
            after["_meta"]["vscode.modelCall"],
            latest["_meta"]["vscode.modelCall"]
        );
        let sum = &after["_meta"]["turnTokenTotals"][0];
        assert_eq!(sum["inputTokens"], 1047343);
        assert_eq!(sum["outputTokens"], 6867);
        assert_eq!(sum["cachedTokens"], 871406);
        let next = usage.update("sdk", "turn", &model, true, &report(6000, 32, 0));
        assert_eq!(next["inputTokens"], 6000);
        assert_eq!(next["cacheReadTokens"], 0);
        assert_eq!(next["_meta"]["turnTokenTotals"][0]["inputTokens"], 1053343);
    }
}
