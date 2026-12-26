use crate::support;
use anyhow::Result;
use hydra_fusion_copilot::{
    events,
    metrics::{Monitor, Tokens},
    router::{Branch, Router, Turn},
    wire::{Prefix, cache_key, normalize},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Instant};
use support::{Answer, Fake, models};

fn raw() -> Value {
    json!({"model":"gpt-6.3-astra","stream":true,"instructions":"stable",
        "input":[{"type":"message","role":"user","content":"first"}],
        "tools":[{"name":"view","type":"function","parameters":{"type":"object"}}]})
}

#[test]
fn preserves_prefix_across_window_and_detects_real_changes() -> Result<()> {
    let models = models()?;
    let profile = models[0].profile("128k", "low")?;
    let key = cache_key("a", "b", "main");
    let first = normalize(raw(), &profile, &key)?;
    let prior: Prefix = serde_json::from_slice(&serde_json::to_vec(&Prefix::new(&first))?)?;
    let mut changed = raw();
    changed["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":"next"}));
    let mut next = normalize(changed, &models[0].profile("872k", "low")?, &key)?;
    assert_eq!(first["prompt_cache_key"], next["prompt_cache_key"]);
    assert_eq!(first["model"], next["model"]);
    assert_eq!(first["tools"], next["tools"]);
    assert!(
        Prefix::new(&next)
            .explain(Some(&prior))
            .contains("前缀一致")
    );
    next["input"][0]["content"] = "other".into();
    assert!(
        Prefix::new(&next)
            .explain(Some(&prior))
            .contains("历史前缀变更")
    );
    next["reasoning"]["effort"] = "high".into();
    assert!(
        Prefix::new(&next)
            .explain(Some(&prior))
            .contains("请求设置变更")
    );
    next["instructions"] = "changed".into();
    assert!(
        Prefix::new(&next)
            .explain(Some(&prior))
            .contains("系统指令变更")
    );
    next["tools"] = json!([]);
    assert!(
        Prefix::new(&next)
            .explain(Some(&prior))
            .contains("工具定义变更")
    );
    next["model"] = "other".into();
    assert!(
        Prefix::new(&next)
            .explain(Some(&prior))
            .contains("模型变更")
    );
    Ok(())
}

#[test]
fn native_verbosity_requires_a_confirmed_subscription_capability() -> Result<()> {
    let list = hydra_fusion_copilot::catalog::catalog(&json!({"models":[
        {"slug":"gpt-6.3-astra","visibility":"list","support_verbosity":true}
    ]}))?;
    let profile = list[0].profile("auto", "auto")?;
    let no_flag = models()?[0].profile("auto", "auto")?;
    let mut input = raw();
    let mut previous = None;
    for setting in ["low", "medium", "high"] {
        input["text"] =
            json!({"verbosity":setting,"format":{"name":"do-not-forward"},"unknown":"private"});
        let clean = normalize(input.clone(), &profile, "local")?;
        assert_eq!(clean["text"], json!({"verbosity":setting}));
        let current = Prefix::new(&clean);
        if let Some(prev) = previous {
            assert!(!current.explain(Some(&prev)).contains("前缀一致"));
        }
        previous = Some(current);
        assert!(
            normalize(input.clone(), &no_flag, "local")?
                .get("text")
                .is_none()
        );
    }
    for setting in [json!("auto"), json!({"hidden":true}), Value::Null] {
        input["text"] = json!({"verbosity":setting});
        assert!(
            normalize(input.clone(), &profile, "local")?
                .get("text")
                .is_none()
        );
    }
    Ok(())
}

#[test]
fn allowed_subscription_payload_only() -> Result<()> {
    let p = models()?[0].profile("max", "auto")?;
    let mut body = raw();
    body["input"].as_array_mut().unwrap().extend([
        json!({"type":"configuration_update","reasoning":{"effort":"medium"}}),
        json!({"type":"prompt_cache_breakpoint"}),
    ]);
    for key in [
        "prompt_cache_retention",
        "prompt_cache_options",
        "prompt_cache_breakpoint",
        "metadata",
        "max_output_tokens",
        "temperature",
        "user",
        "service_tier",
        "background",
        "model_provider",
    ] {
        body[key] = "untrusted".into();
    }
    body["prompt_cache_key"] = "untrusted".into();
    let clean = normalize(body, &p, "local")?;
    assert!(!clean.to_string().contains("untrusted"));
    assert_eq!(clean["prompt_cache_key"], "local");
    assert_eq!(clean["input"].as_array().unwrap().len(), 1);
    assert_eq!(clean["store"], false);
    assert_eq!(clean["stream"], true);
    assert_eq!(clean["reasoning"], json!({"summary":"auto"}));
    let mut no_summary = p.clone();
    no_summary.supports_summary = false;
    assert!(
        normalize(raw(), &no_summary, "local")?
            .get("reasoning")
            .is_none()
    );
    let mut body = raw();
    body["previous_response_id"] = "not-local".into();
    assert!(normalize(body, &p, "local").is_err());
    assert!(models()?[0].profile("900k", "low").is_err());
    assert!(models()?[0].profile("128k", "invalid").is_err());
    assert!(models()?[0].profile("272k", "ultra").is_err());
    assert!(models()?[0].profile("872k", "persistent").is_err());
    Ok(())
}

#[test]
fn image_cost_does_not_depend_on_transport_encoding() -> Result<()> {
    let p = models()?[0].profile("272k", "low")?;
    let data = format!("data:image/png;base64,{}", "0Xqx2BFNm3n2tDHG".repeat(85000));
    let mut body = raw();
    body["input"] = json!([
        {"role":"user","content":[{"type":"input_image","image_url":data}]},
        {"type":"function_call","name":"view","call_id":"one","arguments":"{}"},
        {"type":"function_call_output","call_id":"one","output":[{"type":"input_text","text":"image"},{"type":"input_image","image_url":data}]},
        {"type":"custom_tool_call_output","call_id":"two","output":[{"type":"input_image","image_url":data,"detail":"original"}]}
    ]);
    let ready = normalize(body.clone(), &p, "local")?;
    assert_eq!(ready["input"][2]["output"], body["input"][2]["output"]);
    assert_eq!(ready["input"][0]["content"], body["input"][0]["content"]);
    let mut no_vision = p.clone();
    no_vision.vision = false;
    body["input"].as_array_mut().unwrap().remove(0);
    assert!(normalize(body.clone(), &no_vision, "local").is_err());
    body["input"][1]["output"][1]["image_url"] = "https://example.invalid/file".into();
    assert!(normalize(body, &p, "local").is_err());
    let mut huge = raw();
    huge["input"] = json!([{"type":"function_call_output","call_id":"tool","output":"real text ".repeat(16000)}]);
    assert_eq!(
        normalize(huge.clone(), &models()?[0].profile("16k", "low")?, "local")?["input"],
        huge["input"]
    );
    Ok(())
}

#[test]
fn progress_then_tool_or_empty_output_cannot_finish_a_turn() -> Result<()> {
    for (output, valid) in [
        (
            json!([{"type":"message","phase":"commentary","content":[{"text":"working"}]},{"type":"function_call"}]),
            false,
        ),
        (
            json!([{"type":"message","phase":"commentary","content":[{"text":"working"}]}]),
            false,
        ),
        (json!([{"type":"reasoning"}]), false),
        (
            json!([{"type":"message","phase":"final_answer","content":[{"text":"done"}]}]),
            true,
        ),
    ] {
        let mut m = Monitor::new(Instant::now(), 0, String::new());
        let event =
            json!({"type":"response.completed","response":{"status":"completed","output":output}});
        m.observe(&event)?;
        assert_eq!(m.has_answer(), valid);
    }
    Ok(())
}

#[test]
fn nested_runtime_cache_hints_do_not_reach_the_plan() -> Result<()> {
    let p = models()?[0].profile("272k", "max")?;
    let mut body = raw();
    body["input"] = json!([
        {"role":"system","type":"message","content":[
            {"type":"input_text","text":"literal prompt_cache_breakpoint","prompt_cache_breakpoint":true},
            {"type":"prompt_cache_breakpoint"}]},
        {"type":"message","role":"user","content":"hello","cache_breakpoint":true},
        {"type":"function_call","name":"view","arguments":"{\"prompt_cache_breakpoint\":true}","call_id":"tool"},
        {"type":"function_call_output","call_id":"tool","output":[
            {"type":"input_text","text":"data","prompt_cache_breakpoint":true,"cache_control":{"type":"ephemeral"}}]}
    ]);
    let cleaned = normalize(body, &p, "local")?;
    let input = &cleaned["input"];
    assert_eq!(
        input[0]["content"],
        json!([{"type":"input_text","text":"literal prompt_cache_breakpoint"}])
    );
    assert!(input[1].get("cache_breakpoint").is_none());
    assert_eq!(input[2]["arguments"], r#"{"prompt_cache_breakpoint":true}"#);
    assert_eq!(
        input[3]["output"],
        json!([{"type":"input_text","text":"data"}])
    );
    Ok(())
}

#[test]
fn genuine_zero_missing_and_weighted_totals_are_distinct() {
    let miss = Tokens::from_usage(
        &json!({"input_tokens":100,"output_tokens":0,"input_tokens_details":{"cached_tokens":0}}),
    );
    let hit = Tokens::from_usage(
        &json!({"input_tokens":900,"input_tokens_details":{"cached_tokens":800,"cache_write_tokens":0}}),
    );
    assert_eq!(miss.hit_rate(), Some(0.0));
    assert!(miss.cache_line().contains("写入 未报告"));
    assert_eq!(miss.merge(&hit).hit_rate(), Some(80.0));
    assert!(hit.merge(&Tokens::default()).hit_rate().is_none());
    assert!(hit.cache_line().contains("未命中 100"));
    assert!(
        Tokens {
            cached: Some(11),
            input: Some(10),
            ..Default::default()
        }
        .hit_rate()
        .is_none()
    );
}

#[tokio::test]
async fn utf8_chunks_tool_deltas_and_missing_termination() -> Result<()> {
    use futures::StreamExt;
    let mut m = Monitor::new(Instant::now(), 0, String::new());
    let sample = json!({"type":"response.custom_tool_call_input.delta","delta":"patch"});
    m.observe(&sample)?;
    assert!(m.report.first_delta_ms.is_some() && m.report.first_text_ms.is_none());
    let event = json!({"type":"response.output_text.delta","delta":"缓存🛠️"});
    let text = format!(": heartbeat\r\ndata: {event}\r\n\r\n");
    let mut stream = crate::plan::frames(Box::pin(futures::stream::iter(
        text.into_bytes()
            .into_iter()
            .map(|b| bytes::Bytes::from(vec![b]))
            .map(Ok),
    )));
    let decoded: Value = serde_json::from_str(&stream.next().await.unwrap()?)?;
    assert_eq!(decoded, event);
    m.observe(&decoded)?;
    assert!(m.report.first_text_ms.is_some());
    assert!(stream.next().await.unwrap().is_err());
    assert!(m.finish().is_err());
    let err = json!({"type":"error","code":"invalid_value","param":"reasoning.effort","message":"do-not-display"});
    let error = m.observe(&err).unwrap_err().to_string();
    assert!(error.contains("reasoning.effort"));
    assert!(!error.contains("do-not-display"));
    Ok(())
}

#[tokio::test]
async fn no_hidden_retry_or_prefix_commit_on_failure() -> Result<()> {
    let fake = Arc::new(Fake::default());
    let unlimited = Router::new("local", Some(fake.clone()), None);
    for _ in 0..60 {
        unlimited.reserve()?;
    }
    assert_eq!(unlimited.counts(), (60, None));
    let router = Router::new("local", Some(fake.clone()), 2);
    let p = models()?[0].profile("128k", "low")?;
    let mut b = Branch {
        name: "main".into(),
        ..Default::default()
    };
    let mut t = Turn::default();
    let (events, _) = events::channel();
    fake.next([Answer::Text("ready"), Answer::Broken]);
    router
        .sample(&p, "sid", raw(), &mut b, &mut t, &events)
        .await?;
    let prefix = b.prefix.clone();
    let mut altered = raw();
    altered["instructions"] = "modified".into();
    assert!(
        router
            .sample(&p, "sid", altered, &mut b, &mut t, &events)
            .await
            .is_err()
    );
    assert_eq!(b.prefix, prefix);
    assert!(
        router
            .sample(&p, "sid", raw(), &mut b, &mut t, &events)
            .await
            .is_err()
    );
    assert_eq!(t.reports.len(), 1);
    assert_eq!(fake.log.lock().len(), 2);
    Ok(())
}
