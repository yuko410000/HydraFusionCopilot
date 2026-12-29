use super::{inference::Handler, models::Catalog, *};
use crate::support::{Answer, Fake, models};
use copilot_sdk::{
    Client, ClientMode, CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext,
    CopilotRequestError, CopilotRequestHandler, CopilotWebSocketHandler, CopilotWebSocketResponse,
    CreateSessionOptions, MessageOptions, ResumeSessionOptions,
    session_events::AssistantMessageData, test_support::http_handler_inputs,
};
use futures::TryStreamExt;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

mod fusion;

#[test]
fn fusion_vision_requires_shared_support_in_both_catalogs() -> Result<()> {
    for session in [false, true] {
        let key = if session { "list" } else { "models" };
        for (subscription, native) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut models = models()?;
            models[0].supports_fast = true;
            models[1].vision = subscription;
            models[1].supports_fast = true;
            let mut list = json!({
                "auto":{"tiers":[{"fusionTier":"high","status":{"enabled":true}}]},
                key:[
                    {"id":"gpt-6.3-astra","capabilities":{"supports":{"vision":true}}},
                    {"id":"gpt-test","capabilities":{"supports":{"vision":native}}},
                    {"id":"other","capabilities":{"supports":{"vision":true}}},
                    {"id":"gpt-custom","customModel":{},"capabilities":{"supports":{"vision":true}}}
                ]
            });
            let other = [list[key][2].clone(), list[key][3].clone()];
            Catalog(models.into()).list(session, &mut list)?;
            assert_eq!(&list[key].as_array().unwrap()[2..4], &other);
            for id in [
                models::FUSION,
                "hydra-gpt-fusion-fast",
                "gpt-test",
                "gpt-test-fast",
            ] {
                let row = list[key]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["id"] == id)
                    .unwrap();
                assert_eq!(
                    row["capabilities"]["supports"]["vision"],
                    subscription && native
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn intersected_efforts_do_not_advertise_a_removed_default() -> Result<()> {
    for session in [false, true] {
        let key = if session { "list" } else { "models" };
        for (default, levels, expected) in [
            (
                "none",
                json!(["none", "low", "high"]),
                json!(["low", "high"]),
            ),
            (
                "high",
                json!(["none", "low", "high"]),
                json!(["low", "high"]),
            ),
            ("none", json!(["none"]), json!([])),
        ] {
            let mut models = models()?;
            models[1].supports_fast = true;
            models[1].efforts = vec!["low".into(), "high".into()];
            let mut row = json!({"id":"gpt-test","defaultReasoningEffort":default});
            if session {
                row["capabilities"]["supports"]["reasoning_effort"] = levels;
            } else {
                row["supportedReasoningEfforts"] = levels;
            }
            let mut list = json!({key:[row]});
            let catalog = Catalog(models.into());
            catalog.list(session, &mut list)?;
            for row in list[key].as_array().unwrap() {
                let efforts = if session {
                    &row["capabilities"]["supports"]["reasoning_effort"]
                } else {
                    &row["supportedReasoningEfforts"]
                };
                assert_eq!(efforts, &expected);
                if default == "high" {
                    assert_eq!(row["defaultReasoningEffort"], default);
                } else {
                    assert!(row.get("defaultReasoningEffort").is_none(), "{row}");
                }
            }
            let fake = Arc::new(Fake::default());
            let handler = Handler::new(
                catalog,
                Arc::new(Router::new("test", Some(fake.clone()), 2)),
            );
            let mut raw = json!({"model":"gpt-test","input":"test"});
            if let Some(value) = list[key][0].get("defaultReasoningEffort") {
                raw["reasoning"]["effort"] = value.clone();
            }
            assert_eq!(request(&handler, &raw).await?.status, 200);
            assert_eq!(
                fake.log.lock()[0]["reasoning"]["effort"],
                list[key][0]["defaultReasoningEffort"]
            );
            if !expected.as_array().unwrap().is_empty() {
                raw["reasoning"]["effort"] = "low".into();
                assert_eq!(request(&handler, &raw).await?.status, 200);
                assert_eq!(fake.log.lock()[1]["reasoning"]["effort"], "low");
            }
        }
    }
    Ok(())
}

#[test]
fn policy_only_narrows_confirmed_native_reasoning_controls() -> Result<()> {
    let catalog = Catalog(models()?.into());
    let ids = catalog
        .native_ids(&json!({"list":[{"id":"gpt-6.3-astra"},{"id":"gpt-test","customModel":{}}]}));
    let mut policy = json!({"ready":true,"models":[
        {"modelId":"gpt-6.3-astra","reasoningEfforts":["none","high"],"defaultReasoningEffort":"none","needsEnablement":true,"contextTiers":[{"value":"default","name":"272K"}]},
        {"modelId":"gpt-test","reasoningEfforts":["custom"]},
        {"modelId":"gpt-6.3-astra","providerId":"other","reasoningEfforts":["other"]},
        {"modelId":"non-gpt","reasoningEfforts":["none"]}
    ]});
    let mut expected = policy.clone();
    expected["models"][0]["reasoningEfforts"] = json!(["high"]);
    expected["models"][0]
        .as_object_mut()
        .unwrap()
        .remove("defaultReasoningEffort");
    catalog.selection_policy(&mut policy, &ids);
    assert_eq!(policy, expected);
    Ok(())
}

#[test]
fn speed_variants_require_account_support_and_keep_native_policy() -> Result<()> {
    let mut rows = json!({"models":[
        {"slug":"gpt-alpha","visibility":"list","service_tiers":[{"id":"priority"}]},
        {"slug":"gpt-beta","visibility":"list","additional_speed_tiers":["fast"]},
        {"slug":"gpt-other","visibility":"list","service_tiers":[{"id":"ultrafast"}]},
        {"slug":"gpt-disabled","visibility":"list","additional_speed_tiers":["fast"]}
    ]});
    let catalog = Catalog(crate::catalog::catalog(&rows)?.into());
    let original = json!({"id":"gpt-alpha","name":"Alpha","vendor":"OpenAI",
        "provider":{"type":"copilot","id":"copilot"},"policy":{"state":"enabled"}});
    rows["models"] = json!([original,{"id":"gpt-beta"},{"id":"gpt-other"},
        {"id":"gpt-disabled","policy":{"state":"disabled"}},{"id":"claude-test"}]);
    rows["auto"] = json!({"tiers":[{"fusionTier":"high","status":{"enabled":true}},
        {"fusionTier":"max","status":{"enabled":false}}]});
    catalog.list(false, &mut rows)?;
    let ids = rows["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "gpt-alpha",
            "gpt-beta",
            "gpt-other",
            "gpt-disabled",
            "claude-test",
            "gpt-alpha-fast",
            "gpt-beta-fast",
            "hydra-gpt-fusion",
            "hydra-gpt-fusion-fast"
        ]
    );
    let mut fast = original;
    fast["id"] = "gpt-alpha-fast".into();
    assert_eq!(rows["models"][5], fast);
    assert_eq!(
        rows["models"][8]["supportedReasoningEfforts"],
        json!(["high"])
    );
    assert!(rows["models"][8].get("billing").is_none());
    Ok(())
}

#[tokio::test]
async fn speed_is_session_scoped_excludes_summaries_and_uses_only_the_completed_tier() -> Result<()>
{
    let (mut handler, fake) = fixture(6)?;
    Arc::make_mut(&mut handler.models.0)[0].supports_fast = true;
    let mut params = json!({"sessionId":"s","model":"gpt-6.3-astra-fast","inference":{"reasoningEffort":"medium","contextTier":"long_context"}});
    let change = handler
        .picker
        .prepare(&handler.models, "session.create", &mut params)?
        .unwrap();
    assert_eq!(params["model"], "gpt-6.3-astra");
    handler.picker.commit("s", change.choice)?;
    for (sid, kind, stream) in [
        ("s", "conversation", true),
        ("s", "conversation-compaction", true),
        ("s", "conversation-summary", false),
        ("other", "conversation", true),
        ("s", "conversation", false),
    ] {
        let (req, mut ctx) = http_handler_inputs(
            "test",
            "POST",
            "https://api.githubcopilot.com/responses",
            http::HeaderMap::new(),
            json!({"model":"gpt-6.3-astra","stream":stream,"input":"test",
            "reasoning":{"effort":"medium"},"service_tier":"priority"})
            .to_string(),
        );
        ctx.session_id = Some(sid.into());
        ctx.agent_invocation_id = Some("turn".into());
        ctx.interaction_type = Some(kind.into());
        let response = handler.send_request(req, &ctx).await?;
        assert_eq!(response.status, 200);
        body(response).await?;
        let log = fake.log.lock();
        let sent = log.last().unwrap();
        let fast = sid == "s" && kind == "conversation";
        assert_eq!(
            sent.get("service_tier").and_then(Value::as_str),
            fast.then_some("priority")
        );
        assert_eq!(sent["reasoning"]["effort"], "medium");
        let notice = handler.picker.notice(sid);
        assert_eq!(notice.is_some(), fast);
        if fast {
            assert!(notice.unwrap().contains("未确认 Fast"));
        }
    }
    let speed = || {
        handler
            .picker
            .speed("s", "gpt-6.3-astra", true, None)
            .unwrap()
            .unwrap()
    };
    speed().completed(Some("priority"));
    assert!(handler.picker.notice("s").is_none());
    speed().completed(Some("default"));
    assert!(
        handler
            .picker
            .notice("s")
            .unwrap()
            .contains("实际为 Standard")
    );
    assert!(
        handler
            .picker
            .prepare(
                &handler.models,
                "session.model.switchTo",
                &mut json!({"sessionId":"s","modelId":"gpt-test-fast"})
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn native_picker_keeps_copilot_identity_policy_and_both_context_tiers() -> Result<()> {
    let mut all = models()?;
    let mut other = all[0].clone();
    other.slug = "gemini-pro".into();
    all.push(other);
    let mut no_tools = all[0].clone();
    no_tools.slug = "gpt-no-tools".into();
    no_tools.tools = false;
    all.push(no_tools);
    assert!(subscription_models(all.clone(), &["gemini-pro".into()]).is_err());
    let catalog = Catalog(subscription_models(all, &[])?.into());
    let gemini = json!({"id":"gemini-pro","name":"Gemini Pro","billing":{"multiplier":2}});
    let gpt = json!({"id":"gpt-6.3-astra","name":"GPT-6.3 Astra","provider":{"id":"copilot"},
        "capabilities":{"limits":{"max_context_window_tokens":1050000,"max_output_tokens":128000,"max_prompt_tokens":1050000}},
        "billing":{"multiplier":4,"tokenPrices":{"maxPromptTokens":272000,"longContext":{"maxPromptTokens":1050000,"inputPrice":7}}},
        "policy":{"state":"disabled"},"supportedReasoningEfforts":["none","low","max"]});
    let mut list =
        json!({"models":[gemini, {"id":"gpt-not-on-plan"}, gpt],"auto":{"tiers":["test"]}});
    catalog.list(false, &mut list)?;
    assert_eq!(list["models"].as_array().unwrap().len(), 2);
    assert_eq!(list["models"][0], gemini);
    let mut expected = gpt;
    expected["capabilities"]["limits"] = json!({"max_context_window_tokens":872000,
        "max_prompt_tokens":855616,"max_output_tokens":16384});
    expected["billing"]["tokenPrices"]["longContext"]["maxPromptTokens"] = 872000.into();
    expected["supportedReasoningEfforts"] = json!(["low", "max"]);
    assert_eq!(list["models"][1], expected);
    assert_eq!(list["auto"]["tiers"][0], "test");
    let mut session = json!({"list":[gemini, {"id":"gpt-not-on-plan"},
        {"id":"gpt-6.3-astra","billing":{"token_prices":{"default":{"max_prompt_tokens":272000},
            "long_context":{"max_prompt_tokens":1050000}}}}]});
    catalog.list(true, &mut session)?;
    assert_eq!(session["list"].as_array().unwrap().len(), 2);
    let tiers = &session["list"][1]["billing"]["token_prices"];
    assert_eq!(tiers["default"]["max_prompt_tokens"], 272000);
    assert_eq!(tiers["long_context"]["max_prompt_tokens"], 872000);
    Ok(())
}

#[test]
fn native_tier_controls_the_runtime_budget_without_registering_a_provider() -> Result<()> {
    let catalog = Catalog(models()?.into());
    let other = json!({"name":"my-models","baseUrl":"https://example.org"});
    for method in ["session.create", "session.resume", "session.options.update"] {
        let mut params = json!({"model":"gpt-6.3-astra","inference":{
            "providers":[other],"contextTier":"long_context","reasoningEffort":"high",
            "capabilities":{"supports":{"vision":false}}},
            "policy":{"allowedModels":["gpt-6.3-astra"]}});
        catalog.request(method, &mut params)?;
        assert_eq!(params["model"], "gpt-6.3-astra");
        assert_eq!(params["inference"]["providers"], json!([other]));
        assert!(params["inference"].get("models").is_none());
        assert_eq!(
            params["inference"]["capabilities"]["supports"]["vision"],
            false
        );
        assert_eq!(
            params["inference"]["capabilities"]["limits"]["max_prompt_tokens"],
            855616
        );
        assert_eq!(params["policy"]["allowedModels"], json!(["gpt-6.3-astra"]));
    }
    let mut switch = json!({"modelId":"hydra-chatgpt/gpt-6.3-astra","contextTier":"default","reasoningEffort":"low"});
    catalog.request("session.model.switchTo", &mut switch)?;
    assert_eq!(switch["modelId"], "gpt-6.3-astra");
    assert_eq!(
        switch["modelCapabilities"]["limits"]["max_context_window_tokens"],
        272000
    );
    assert_eq!(
        switch["modelCapabilities"]["limits"]["max_prompt_tokens"],
        255616
    );
    assert_eq!(switch["reasoningEffort"], "low");
    switch["modelId"] = json!("gpt-not-on-plan");
    assert!(
        catalog
            .request("session.model.switchTo", &mut switch)
            .is_err()
    );
    for id in ["auto", "gemini-pro", "claude-sonnet", "other/gpt-test"] {
        let mut params = json!({"modelId":id});
        catalog.request("session.model.switchTo", &mut params)?;
        assert_eq!(params, json!({"modelId":id}));
    }
    Ok(())
}

fn fixture(limit: usize) -> Result<(Handler, Arc<Fake>)> {
    let fake = Arc::new(Fake::default());
    let router = Arc::new(Router::new("isolated", Some(fake.clone()), limit));
    Ok((Handler::new(Catalog(models()?.into()), router), fake))
}

async fn request(handler: &Handler, raw: &Value) -> Result<CopilotHttpResponse> {
    let (mut req, mut ctx) = http_handler_inputs(
        "test",
        "POST",
        "https://api.githubcopilot.com/responses",
        http::HeaderMap::new(),
        serde_json::to_vec(raw)?,
    );
    req.headers
        .insert("authorization", "Bearer synthetic-github".parse()?);
    ctx.session_id = Some("session".into());
    Ok(handler.send_request(req, &ctx).await?)
}

async fn body(response: CopilotHttpResponse) -> Result<String> {
    let chunks: Vec<_> = response.body.try_collect().await?;
    Ok(String::from_utf8(chunks.concat())?)
}

#[test]
fn non_gpt_and_catalog_requests_stay_native_and_unsupported_gpt_does_not_fall_through() -> Result<()>
{
    for (method, path, model) in [
        ("POST", "v1/messages", "claude-sonnet"),
        ("POST", "chat/completions", "gemini-pro"),
        ("POST", "responses", "gemini-pro"),
        ("GET", "models", ""),
    ] {
        let (req, _) = http_handler_inputs(
            "test",
            method,
            format!("https://api.githubcopilot.com/{path}"),
            http::HeaderMap::new(),
            json!({"model":model,"input":"gpt-test"}).to_string(),
        );
        let url = url::Url::parse(&req.url)?;
        assert!(inference::model_request(&req, &url, false)?.is_none());
        if method == "POST" {
            assert!(inference::model_request(&req, &url, true).is_err());
        }
    }
    let (req, _) = http_handler_inputs(
        "test",
        "POST",
        "https://api.githubcopilot.com/chat/completions",
        http::HeaderMap::new(),
        br#"{"model":"gpt-test","messages":[]}"#,
    );
    assert!(inference::model_request(&req, &url::Url::parse(&req.url)?, false).is_err());
    Ok(())
}

#[tokio::test]
async fn native_quota_pause_does_not_offer_a_terminal_command() -> Result<()> {
    let (handler, fake) = fixture(1)?;
    handler.router.note_failure(crate::metrics::LIMIT);
    assert!(
        handler
            .router
            .available()
            .unwrap_err()
            .to_string()
            .contains("/reconnect")
    );
    let response = request(&handler, &json!({"model":"gpt-test","input":"test"})).await?;
    assert_eq!(response.status, 400);
    let text = body(response).await?;
    assert!(text.contains("重新启动 VS Code") && !text.contains("/reconnect"));
    assert!(fake.log.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn execution_identity_reloads_without_changing_history_or_replacing_instructions()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let path = identity::path(root.path());
    let (mut handler, fake) = fixture(4)?;
    handler.identity_path = Some(path.clone());
    let raw = json!({"model":"gpt-test","instructions":"Original instructions.","input":"test"});
    assert_eq!(request(&handler, &raw).await?.status, 200);
    assert!(!path.exists());
    for mode in [IdentityCommand::Model, IdentityCommand::Full] {
        configure_identity(root.path(), Some(mode))?;
        assert_eq!(request(&handler, &raw).await?.status, 200);
    }
    for bad in [
        r#"{"mode":"secret"}"#,
        r#"{"mode":"full","model":"secret"}"#,
    ] {
        storage::atomic(&path, bad.as_bytes())?;
        let rejected = request(&handler, &raw).await?;
        assert_eq!(rejected.status, 400);
        let text = body(rejected).await?;
        assert!(text.contains("execution-identity.json") && !text.contains("secret"));
    }
    configure_identity(root.path(), Some(IdentityCommand::Off))?;
    assert_eq!(request(&handler, &raw).await?.status, 200);
    let log = fake.log.lock();
    assert_eq!(log.len(), 4);
    assert_eq!(log[0]["instructions"], raw["instructions"]);
    assert_eq!(log[3], log[0]);
    for req in &log[1..3] {
        assert_eq!(req["input"], log[0]["input"]);
        assert_eq!(
            req["instructions"],
            "Original instructions.\n\n<execution_identity>\n<model>gpt-test</model>\n</execution_identity>"
        );
    }
    Ok(())
}

#[tokio::test]
async fn execution_identity_handles_missing_but_not_malformed_instructions() -> Result<()> {
    let root = tempfile::tempdir()?;
    configure_identity(root.path(), Some(IdentityCommand::Full))?;
    let (mut handler, fake) = fixture(1)?;
    handler.identity_path = Some(identity::path(root.path()));
    let mut raw = json!({"model":"gpt-6.3-astra","input":"test","instructions":["keep"]});
    let rejected = request(&handler, &raw).await?;
    assert_eq!(rejected.status, 400);
    assert!(body(rejected).await?.contains("instructions"));
    assert!(fake.log.lock().is_empty());
    raw.as_object_mut().unwrap().remove("instructions");
    assert_eq!(request(&handler, &raw).await?.status, 200);
    assert_eq!(
        fake.log.lock()[0]["instructions"],
        "<execution_identity>\n<model>gpt-6.3-astra</model>\n</execution_identity>"
    );
    Ok(())
}

#[tokio::test]
async fn native_gpt_only_uses_the_plan_and_never_retries_on_github() -> Result<()> {
    let (handler, fake) = fixture(1)?;
    let raw = json!({
        "model":"gpt-6.3-astra","stream":true,"input":"test","store":true,
        "reasoning":{"effort":"high"},"metadata":{"private":"do not send"},
        "tools":[{"type":"function","name":"view","parameters":{"type":"object"},"defer_loading":true},
                 {"type":"namespace","name":"workspace","description":"Local","tools":[
                    {"type":"function","name":"read","defer_loading":true,"parameters":{"type":"object"}}]},
                 {"type":"tool_search"}]
    });
    for rejected in [
        json!({"model":"gpt-not-on-plan","input":"test"}),
        json!({"model":"gpt-test","input":"test","previous_response_id":"other"}),
    ] {
        let response = request(&handler, &rejected).await?;
        assert_eq!(response.status, 400);
        assert_eq!(response.headers["x-should-retry"], "false");
    }
    assert!(fake.log.lock().is_empty());
    fake.next([Answer::SparseText("hydra-ok")]);
    let response = request(&handler, &raw).await?;
    assert_eq!(response.headers["content-type"], "text/event-stream");
    let events = body(response).await?;
    let end = events
        .split("event: response.completed\ndata: ")
        .nth(1)
        .unwrap();
    let data: Value = serde_json::from_str(end)?;
    assert_eq!(
        data["response"]["output"][0]["content"][0]["text"],
        "hydra-ok"
    );
    assert_eq!(request(&handler, &raw).await?.status, 400);
    let log = fake.log.lock();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["model"], "gpt-6.3-astra");
    assert_eq!(log[0]["store"], false);
    assert_eq!(log[0]["reasoning"]["effort"], "high");
    assert!(!log[0].to_string().contains("synthetic-github"));
    assert!(log[0].get("metadata").is_none());
    assert_eq!(log[0]["tools"][0]["tools"][0]["name"], "view");
    assert_eq!(log[0]["tools"][1]["name"], "workspace");
    assert_eq!(log[0]["tools"][1]["tools"][0]["name"], "read");
    assert!(
        log[0]["tools"][1]["tools"][0]
            .get("defer_loading")
            .is_none()
    );
    assert_eq!(log[0]["tools"][0]["tools"].as_array().unwrap().len(), 1);
    assert!(
        log[0]["tools"][0]["tools"][0]
            .get("defer_loading")
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn rejected_tools_report_the_field_and_only_suggest_search_for_search_errors() -> Result<()> {
    let (handler, fake) = fixture(1)?;
    let view = json!({"type":"function","name":"view"});
    for (tools, field, search_reason) in [
        (
            json!([view, {"type":"tool_search"}]),
            "tools[1].type=tool_search",
            Some("无法与延迟加载的工具配对"),
        ),
        (
            json!([{"type":"function","name":"view","defer_loading":true},
                {"type":"tool_search","description":"private"}]),
            "tools[1].type=tool_search",
            Some("带有额外参数"),
        ),
        (
            json!([{"type":"namespace","name":"private","tools":[view,
                {"type":"web_search","description":"private"}]}]),
            "tools[0].tools[1].type=web_search",
            None,
        ),
        (json!([{"type":"function"}]), "tools[0].name", None),
        (
            json!([{"type":"private\ntext"}]),
            "tools[0].type=unknown",
            None,
        ),
    ] {
        let raw = json!({"model":"gpt-test","input":"private","tools":tools,"stream":true});
        let response = request(&handler, &raw).await?;
        assert_eq!(response.status, 400);
        assert_eq!(response.headers["x-should-retry"], "false");
        let error: Value = serde_json::from_str(&body(response).await?)?;
        let message = error["error"]["message"].as_str().context("缺少错误提示")?;
        assert!(
            message.contains("未发送到 ChatGPT") && message.contains(field),
            "{message}"
        );
        if let Some(reason) = search_reason {
            assert!(message.contains(reason), "{message}");
        }
        assert_eq!(message.contains("Search Tools"), search_reason.is_some());
        assert_eq!(
            message.contains("新建 Copilot 会话"),
            search_reason.is_some()
        );
        assert!(!message.contains("private"));
    }
    assert_eq!(handler.router.counts().0, 0);
    assert!(fake.log.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn disabled_search_does_not_hide_incompatible_history() -> Result<()> {
    let (handler, fake) = fixture(1)?;
    let raw =
        json!({"model":"gpt-test","input":[{"type":"tool_search_output","output":"private"}]});
    let response = request(&handler, &raw).await?;
    assert_eq!(response.status, 400);
    let error = body(response).await?;
    assert!(error.contains("tool_search_output") && error.contains("新建 Copilot 会话"));
    assert!(!error.contains("private"));
    assert!(fake.log.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn ordinary_rate_limit_after_upload_is_not_a_transport_break_or_quota_pause() -> Result<()> {
    let (handler, fake) = fixture(3)?;
    for stream in [true, false] {
        fake.next([Answer::Frames(vec![json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"private message","param":"private"}})])]);
        let reply = request(
            &handler,
            &json!({"model":"gpt-test","input":"fixture","stream":stream}),
        )
        .await?;
        let status = reply.status;
        assert_eq!(reply.headers["x-should-retry"], "false");
        let text = body(reply).await?;
        assert_eq!(status, if stream { 200 } else { 429 }, "{text}");
        assert!(
            text.contains("rate_limit_exceeded") && !text.contains("private"),
            "{text}"
        );
        if stream {
            let event: Value = serde_json::from_str(
                text.strip_prefix("event: error\ndata: ")
                    .context("missing event")?,
            )?;
            assert_eq!(event["code"], "rate_limit_exceeded");
            assert_eq!(event["status"], 429);
        }
    }
    assert_eq!(fake.log.lock().len(), 2);
    handler.router.available()?;
    Ok(())
}

#[tokio::test]
async fn nested_failures_use_explicit_codes_in_both_response_modes() -> Result<()> {
    for (code, status, kind) in [
        ("rate_limit_exceeded", 429, "rate_limit_exceeded"),
        ("slow_down", 429, "rate_limit_exceeded"),
        ("unknown_error", 502, "upstream_error"),
        (crate::metrics::LIMIT, 429, "upstream_error"),
    ] {
        for stream in [false, true] {
            let (handler, fake) = fixture(2)?;
            let mut response = json!({"id":"r","status":"failed","error":{
                "code":code,"message":"private: rate limit reached","param":"private"}});
            if code == "slow_down" && stream {
                response.as_object_mut().unwrap().remove("status");
            }
            fake.next([Answer::Frames(vec![
                json!({"type":"response.failed","response":response}),
            ])]);
            let reply = request(
                &handler,
                &json!({"model":"gpt-test","input":"fixture","stream":stream}),
            )
            .await?;
            let http = reply.status;
            assert_eq!(reply.headers["x-should-retry"], "false");
            let text = body(reply).await?;
            assert_eq!(http, if stream { 200 } else { status }, "{code}: {text}");
            assert!(!text.contains("private"), "{text}");
            if stream {
                let event: Value = serde_json::from_str(
                    text.strip_prefix("event: error\ndata: ")
                        .context("缺少失败事件")?,
                )?;
                assert_eq!(event["code"], kind, "{text}");
                if status == 429 {
                    assert_eq!(event["status"], 429);
                }
            }
            assert_eq!(fake.log.lock().len(), 1);
            assert_eq!(
                handler.router.available().is_err(),
                code == crate::metrics::LIMIT
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn upstream_limits_have_distinct_safe_messages() -> Result<()> {
    for (code, hint, status) in [
        ("context_length_exceeded", "上下文", 502),
        ("insufficient_quota", "额度", 502),
        ("usage_limit_reached", "usage_limit_reached", 429),
    ] {
        for stream in [false, true] {
            let (handler, fake) = fixture(2)?;
            let frame = if status == 429 {
                json!({"type":"error","status":429,"error":{"type":code,"message":"private","plan_type":"private"}})
            } else {
                json!({"type":"response.failed","response":{"id":"r","status":"failed","error":{"code":code,"message":"private","param":"private"}}})
            };
            fake.next([Answer::Frames(vec![frame])]);
            let reply = request(
                &handler,
                &json!({"model":"gpt-test","input":"fixture","stream":stream}),
            )
            .await?;
            let http = reply.status;
            assert_eq!(reply.headers["x-should-retry"], "false");
            let text = body(reply).await?;
            assert_eq!(http, if stream { 200 } else { status }, "{text}");
            assert!(
                text.contains(hint)
                    && !text.contains("private")
                    && !text.contains("inference_interrupted"),
                "{text}"
            );
            if stream && status == 429 {
                let data: Value = serde_json::from_str(
                    text.strip_prefix("event: error\ndata: ")
                        .context("缺少失败帧")?,
                )?;
                assert_eq!(data["status"], 429);
            }
            handler.router.available()?;
            assert_eq!(fake.log.lock().len(), 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn timeout_is_not_a_protocol_error_even_after_streaming_starts() -> Result<()> {
    struct ReadFailure(&'static str);
    #[async_trait::async_trait]
    impl crate::router::Inference for ReadFailure {
        async fn open(&self, _: Value) -> Result<crate::router::StreamBody> {
            let error = codex_api::ApiError::Stream(self.0.into());
            Ok(Box::pin(futures::stream::once(async move {
                Err(crate::plan::translate(error))
            })))
        }
    }
    for (error, status, kind, detail) in [
        (
            "idle timeout waiting for websocket",
            504,
            "upstream_timeout",
            "长时间无响应",
        ),
        ("io timeout", 504, "upstream_timeout", "网络读写超时"),
        ("connection reset", 502, "upstream_error", "连接被重置"),
    ] {
        let router = Arc::new(Router::new(
            "isolated",
            Some(Arc::new(ReadFailure(error))),
            2,
        ));
        let handler = Handler::new(Catalog(models()?.into()), router);
        for streaming in [false, true] {
            let raw = json!({"model":"gpt-test","input":"test","stream":streaming});
            let response = request(&handler, &raw).await?;
            assert_eq!(response.status, if streaming { 200 } else { status });
            assert_eq!(response.headers["x-should-retry"], "false");
            let data = body(response).await?;
            if streaming {
                let event: Value = serde_json::from_str(
                    data.strip_prefix("event: error\ndata: ")
                        .context("缺少错误事件")?,
                )?;
                assert_eq!(event["type"], "error");
                assert_eq!(event["code"], kind);
            } else {
                let body: Value = serde_json::from_str(&data)?;
                assert_eq!(body["error"]["type"], kind);
            }
            assert!(data.contains(detail));
        }
        assert_eq!(handler.router.counts().0, 2);
    }
    Ok(())
}

#[tokio::test]
async fn buffered_replies_recover_tools_but_never_commit_partial_output() -> Result<()> {
    let (handler, fake) = fixture(5)?;
    let mut raw = json!({"model":"gpt-test","input":"test"});
    fake.next([
        Answer::SparsePatch("patch".into()),
        Answer::Broken,
        Answer::Broken,
    ]);
    let result: Value = serde_json::from_str(&body(request(&handler, &raw).await?).await?)?;
    assert_eq!(result["output"][1]["name"], "apply_patch");
    assert_eq!(result["output"][1]["input"], "patch");
    raw["stream"] = false.into();
    let broken = request(&handler, &raw).await?;
    assert_eq!(broken.status, 502);
    assert_eq!(broken.headers["x-should-retry"], "false");
    raw["stream"] = true.into();
    let sse = body(request(&handler, &raw).await?).await?;
    assert!(sse.contains("event: error\n"));
    assert!(!sse.contains("event: response.completed\n"));
    let log = fake.log.lock();
    assert_eq!(log.len(), 3);
    assert!(log.iter().all(|request| request["stream"] == true));
    Ok(())
}

#[tokio::test]
async fn mismatched_response_ids_cannot_complete_either_response_mode() -> Result<()> {
    let (handler, fake) = fixture(6)?;
    let tool = json!({"id":"item","type":"function_call","name":"view","call_id":"call","status":"completed","arguments":"{}"});
    for created in [None, Some("B"), Some("A")] {
        let conflict = created == Some("A");
        for stream in [false, true] {
            let mut frames = vec![];
            if let Some(id) = created {
                frames.push(json!({"type":"response.created","response":{"id":id}}));
            }
            frames.push(json!({"type":"response.completed","response":{"id":"B","status":"completed","output":[tool]}}));
            fake.next([Answer::Frames(frames)]);
            let response = request(
                &handler,
                &json!({"model":"gpt-test","input":"test","stream":stream}),
            )
            .await?;
            assert_eq!(response.status, if conflict && !stream { 502 } else { 200 });
            let data = body(response).await?;
            assert_eq!(
                data.contains("event: response.completed"),
                stream && !conflict
            );
            assert_eq!(data.contains("event: error"), stream && conflict);
            assert_eq!(data.contains("\"call_id\":\"call\""), !conflict);
        }
    }
    Ok(())
}

fn compact_progress(case: &str) -> (Vec<Value>, Vec<Value>) {
    let mut frames = vec![json!({"type":"response.created","response":{"id":"r"}})];
    let mut items = vec![];
    for (index, (id, mut phase)) in [("a", "commentary"), ("b", "final_answer")]
        .into_iter()
        .enumerate()
    {
        if index == 0 {
            if matches!(case, "two-finals" | "late-progress") {
                phase = "final_answer";
            }
            if case == "partial" {
                phase = "partial_answer";
            }
        } else if case == "late-progress" {
            phase = "commentary";
        }
        let mut item = json!({"id":id,"type":"message","role":if case=="role" && index==0 {"user"}else{"assistant"},"phase":phase,"status":"completed","content":[{"type":"output_text","text":if index==0{"working"}else{"answer"}}]});
        frames.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":"message","id":id,"role":item["role"],"phase":phase}}));
        if case == "conflict" && index == 0 {
            item["id"] = "other".into();
        }
        frames.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
        items.push(item);
    }
    let mut end = json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}});
    if case == "continuing" {
        end["end_turn"] = false.into();
    } else if case == "ended" {
        end["end_turn"] = true.into();
    }
    frames.push(json!({"type":"response.completed","response":end}));
    (frames, items)
}

#[tokio::test]
async fn compact_progress_and_final_require_one_trailing_assistant_answer() -> Result<()> {
    let (handler, fake) = fixture(16)?;
    for case in [
        "two-finals",
        "late-progress",
        "partial",
        "role",
        "conflict",
        "continuing",
        "valid",
        "ended",
    ] {
        let valid = matches!(case, "valid" | "ended");
        for stream in [false, true] {
            let (frames, items) = compact_progress(case);
            let end = frames.last().unwrap()["response"].clone();
            fake.next([Answer::Frames(frames)]);
            let reply = request(
                &handler,
                &json!({"model":"gpt-test","input":"test","stream":stream}),
            )
            .await?;
            let status = reply.status;
            let text = body(reply).await?;
            let result = if stream {
                let data = text
                    .lines()
                    .filter_map(|s| s.strip_prefix("data: "))
                    .next_back()
                    .context("缺少终帧")?;
                serde_json::from_str::<Value>(data)?["response"].clone()
            } else {
                assert_eq!(status, if valid { 200 } else { 502 }, "{case}: {text}");
                serde_json::from_str(&text)?
            };
            if valid {
                assert_eq!(result["output"], json!(items));
                assert_eq!(result["usage"], end["usage"]);
                assert_eq!(result["end_turn"], end["end_turn"]);
            } else {
                assert!(result["output"].is_null(), "{case}");
            }
        }
    }
    Ok(())
}

#[test]
fn end_turn_keeps_progress_separate_from_final_text_and_usage() -> Result<()> {
    for case in [
        "two-finals",
        "late-progress",
        "partial",
        "role",
        "conflict",
        "valid",
    ] {
        let (mut frames, _) = compact_progress(case);
        let mut end = frames.pop().unwrap();
        end["response"]["end_turn"] = true.into();
        let mut output = crate::wire::CompletedOutput::default();
        let mut monitor = crate::metrics::Monitor::new(std::time::Instant::now(), 0, String::new());
        for frame in &mut frames {
            output.complete_envelope(frame)?;
            monitor.observe(frame)?;
        }
        assert_eq!(
            output.complete_envelope(&mut end)?,
            case == "valid",
            "{case}"
        );
        if case == "valid" {
            monitor.observe(&end)?;
            assert!(monitor.has_answer());
            let report = monitor.finish()?;
            assert_eq!(
                (report.tokens.input, report.tokens.output),
                (Some(1), Some(2))
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn compact_text_end_requires_a_complete_final_assistant_message() -> Result<()> {
    let (handler, fake) = fixture(126)?;
    for end in [
        json!({"id":"r"}),
        json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}),
        json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"end_turn":true}),
        json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"output":[]}),
        json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"end_turn":true,"output":[]}),
        json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"end_turn":false}),
        json!({"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"usage_metadata":{"amount":"0.125"}}),
    ] {
        for case in [
            "final",
            "unphased",
            "commentary",
            "partial_answer",
            "unfinished",
            "empty",
            "wrong-id",
            "wrong-role",
            "phase-conflict",
        ] {
            for stream in [false, true] {
                let final_text = (case == "final" && end["end_turn"] != false)
                    || (case == "unphased"
                        && end.get("usage_metadata").is_none()
                        && end.get("end_turn").is_none()
                        && end.get("output").is_none());
                let mut item = json!({"type":"message","id":"msg","role":"assistant","status":"completed",
                "phase":"final_answer","content":[{"type":"output_text","text":"confirmed"}]});
                let mut added = json!({"type":"message","id":"msg","role":"assistant"});
                match case {
                    "unphased" => {
                        item.as_object_mut().unwrap().remove("phase");
                    }
                    "phase-conflict" => added["phase"] = "commentary".into(),
                    "commentary" => item["phase"] = "commentary".into(),
                    "partial_answer" => item["phase"] = "partial_answer".into(),
                    "unfinished" => item["status"] = "in_progress".into(),
                    "empty" => item["content"][0]["text"] = " ".into(),
                    "wrong-id" => item["id"] = "other".into(),
                    "wrong-role" => item["role"] = "user".into(),
                    _ => (),
                }
                fake.next([Answer::Frames(vec![
                    json!({"type":"response.created","response":{"id":"r"}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":added}),
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.completed","response":end}),
                ])]);
                let reply = request(
                    &handler,
                    &json!({"model":"gpt-test","input":"test","stream":stream}),
                )
                .await?;
                let status = reply.status;
                let data = body(reply).await?;
                if !stream {
                    assert_eq!(status, if final_text { 200 } else { 502 }, "{case}: {data}");
                }
                let result = if stream {
                    let frame = data
                        .lines()
                        .filter_map(|s| s.strip_prefix("data: "))
                        .next_back()
                        .context("no event")?;
                    serde_json::from_str::<Value>(frame)?["response"].clone()
                } else {
                    serde_json::from_str(&data)?
                };
                if final_text {
                    assert_eq!(result["output"], json!([item]));
                    assert_eq!(result["usage"], end["usage"]);
                    assert_eq!(result["end_turn"], end["end_turn"]);
                    assert_eq!(result["usage_metadata"], end["usage_metadata"]);
                } else {
                    assert!(
                        result["output"].is_null() || result["output"] == json!([]),
                        "{case}: {result}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn compact_completion_preserves_confirmed_tools_in_both_response_modes() -> Result<()> {
    let (handler, fake) = fixture(10)?;
    let tool = json!({"id":"item","type":"function_call","name":"view","call_id":"call","status":"completed","arguments":"{}"});
    for end in [
        json!({"id":"resp1"}),
        json!({"id":"resp1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}),
        json!({"id":"resp1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"usage_metadata":{"amount":"0.125"}}),
        json!({"id":"resp1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"input_transformations":[{"type":"reasoning","id":"rs-1","action":"removed","reason":"prefix_mismatch"}]}),
        json!({"id":"resp1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"input_transformations":[]}),
    ] {
        let frames = vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"item","call_id":"call","name":"view"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":tool}),
            json!({"type":"response.completed","response":end}),
        ];
        for stream in [true, false] {
            fake.next([Answer::Frames(frames.clone())]);
            let reply = request(
                &handler,
                &json!({"model":"gpt-test","input":"test","stream":stream}),
            )
            .await?;
            assert_eq!(reply.status, 200);
            let text = body(reply).await?;
            let response = if stream {
                let last = text
                    .lines()
                    .filter_map(|s| s.strip_prefix("data: "))
                    .next_back()
                    .context("缺少末帧")?;
                serde_json::from_str::<Value>(last)?["response"].clone()
            } else {
                serde_json::from_str(&text)?
            };
            assert_eq!(response["output"], json!([tool]));
            assert_eq!(response["id"], "resp1");
            assert_eq!(response["status"], "completed");
            assert_eq!(response["usage"], end["usage"]);
            assert_eq!(response["usage_metadata"], end["usage_metadata"]);
            assert_eq!(
                response["input_transformations"],
                end["input_transformations"]
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn contradictory_completion_is_not_a_success_even_with_done_items() -> Result<()> {
    let (handler, fake) = fixture(4)?;
    for field in ["error", "incomplete_details"] {
        for stream in [true, false] {
            let mut end = json!({"type":"response.completed","response":{"id":"resp1","status":"completed","output":[]}});
            end["response"][field] = json!({"code":"stopped"});
            fake.next([Answer::Frames(vec![
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"item"}}),
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"item","call_id":"call","name":"view","arguments":"{}","status":"completed"}}),
                end,
            ])]);
            let reply = request(
                &handler,
                &json!({"model":"gpt-test","input":"test","stream":stream}),
            )
            .await?;
            assert_eq!(reply.status, if stream { 200 } else { 502 });
            let text = body(reply).await?;
            assert!(!text.contains("event: response.completed"));
            assert_eq!(text.contains("event: error"), stream);
        }
    }
    Ok(())
}

async fn send(pipe: &mut DuplexStream, data: Value) -> Result<()> {
    let bytes = data.to_string();
    pipe.write_all(format!("Content-Length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{bytes}", bytes.len()).as_bytes()).await?;
    Ok(())
}

async fn read(pipe: &mut DuplexStream) -> Result<Value> {
    let mut header = vec![];
    while !header.ends_with(b"\r\n\r\n") {
        header.push(pipe.read_u8().await?);
    }
    let size = std::str::from_utf8(&header)?
        .trim()
        .strip_prefix("Content-Length: ")
        .unwrap();
    let mut bytes = vec![0; size.parse()?];
    pipe.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn connected_bridge(
    handler: Handler,
) -> Result<(
    DuplexStream,
    DuplexStream,
    tokio::task::JoinHandle<Result<()>>,
)> {
    let (mut host, pipe) = duplex(4096);
    let (input, output) = io::split(pipe);
    let (mut child, pipe) = duplex(4096);
    let (from_child, to_child) = io::split(pipe);
    let relay = tokio::spawn(bridge::run(input, output, from_child, to_child, handler));
    let connect = json!({"jsonrpc":"2.0","id":0,"method":"connect","params":{"clientInfo":{"applicationName":"test"}}});
    send(&mut host, connect.clone()).await?;
    assert_eq!(read(&mut child).await?, connect);
    let ready = json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":4}});
    send(&mut child, ready.clone()).await?;
    let registration = read(&mut child).await?;
    assert_eq!(registration["method"], "llmInference.setProvider");
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":registration["id"],"result":{"success":true}}),
    )
    .await?;
    assert_eq!(read(&mut host).await?, ready);
    Ok((host, child, relay))
}

async fn enqueue_switch(
    host: &mut DuplexStream,
    child: &mut DuplexStream,
    id: u64,
    model: &str,
) -> Result<()> {
    send(host,json!({"jsonrpc":"2.0","id":id,"method":"session.model.switchTo","params":{"sessionId":"test","modelId":model}})).await?;
    assert_eq!(read(child).await?["id"], id);
    send(
        child,
        json!({"jsonrpc":"2.0","id":id,"result":{"deferred":true,"queueId":format!("queue-{id}")}}),
    )
    .await?;
    assert_eq!(read(host).await?["result"]["deferred"], true);
    Ok(())
}

#[tokio::test]
async fn pipelined_queue_removal_does_not_reuse_the_withdrawn_fast_switch() -> Result<()> {
    let (mut handler, _) = fixture(1)?;
    Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
    let picker = handler.picker.clone();
    let (mut host, mut child, relay) = connected_bridge(handler).await?;
    send(
        &mut host,
        json!({"jsonrpc":"2.0","id":1,"method":"session.model.switchTo",
        "params":{"sessionId":"test","modelId":"gpt-test-fast"}}),
    )
    .await?;
    read(&mut child).await?;
    send(&mut host,json!({"jsonrpc":"2.0","id":2,"method":"session.queue.removeMostRecent","params":{"sessionId":"test"}})).await?;
    read(&mut child).await?;
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":1,"result":{"deferred":true,"queueId":"prior"}}),
    )
    .await?;
    read(&mut host).await?;
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":2,"result":{"removed":true}}),
    )
    .await?;
    let query = tokio::time::timeout(Duration::from_secs(3), read(&mut child)).await??;
    assert_eq!(query["method"], "session.queue.pendingItems");
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":query["id"],"result":{"items":[]}}),
    )
    .await?;
    assert_eq!(read(&mut host).await?["result"]["removed"], true);
    enqueue_switch(&mut host, &mut child, 3, "gpt-test").await?;
    send(&mut child,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test","event":{"type":"session.model_change","data":{"newModel":"gpt-test"}}}})).await?;
    assert_eq!(
        read(&mut host).await?["params"]["event"]["data"]["newModel"],
        "gpt-test"
    );
    assert!(picker.speed("test", "gpt-test", true, None)?.is_none());
    host.shutdown().await?;
    relay.await??;
    Ok(())
}

#[tokio::test]
async fn sdk_snapshot_followed_immediately_by_a_draining_choice_cannot_reapply_fast() -> Result<()>
{
    for immediate in [false, true] {
        let (mut handler, _) = fixture(1)?;
        Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
        let picker = handler.picker.clone();
        let (mut host, mut child, relay) = connected_bridge(handler).await?;
        enqueue_switch(&mut host, &mut child, 1, "gpt-6.3-astra").await?;
        enqueue_switch(&mut host, &mut child, 2, "gpt-test").await?;
        enqueue_switch(&mut host, &mut child, 3, "gpt-test-fast").await?;
        send(&mut host,json!({"jsonrpc":"2.0","id":4,"method":"session.queue.moveItem","params":{"sessionId":"test","id":"queue-3","toPosition":0}})).await?;
        read(&mut child).await?;
        send(
            &mut child,
            json!({"jsonrpc":"2.0","id":4,"result":{"changed":true}}),
        )
        .await?;
        let check = read(&mut child).await?;
        let event = |session: &str, model: &str| json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":session,"event":{"type":"session.model_change","data":{"source":"sdk","newModel":model}}}});
        let snapshot = json!({"jsonrpc":"2.0","id":check["id"],"result":{"items":[{"id":"queue-3"},{"id":"message"},{"id":"queue-1"},{"id":"queue-2"}]}});
        send(&mut child, snapshot).await?;
        if !immediate {
            assert_eq!(read(&mut host).await?["id"], 4);
        }
        send(&mut child, event("test", "gpt-test")).await?;
        let mut first = read(&mut host).await?;
        if immediate {
            let mut second = read(&mut host).await?;
            if first["id"] == 4 {
                std::mem::swap(&mut first, &mut second);
            }
            assert_eq!(second["id"], 4);
        }
        send(&mut child, event("other", "gpt-test")).await?;
        read(&mut host).await?;
        send(&mut child, event("test", "gpt-6.3-astra")).await?;
        read(&mut host).await?;
        send(&mut child, event("test", "gpt-test")).await?;
        let last = read(&mut host).await?;
        assert_eq!(
            last["params"]["event"]["data"]["newModel"], "gpt-test",
            "immediate={immediate} first={first}"
        );
        assert!(picker.speed("test", "gpt-test", true, None)?.is_none());
        assert_eq!(
            first["params"]["event"]["data"]["newModel"],
            "gpt-test-fast"
        );
        host.shutdown().await?;
        relay.await??;
    }
    Ok(())
}

#[tokio::test]
async fn an_older_queue_retry_cannot_displace_the_newer_snapshot() -> Result<()> {
    let (mut handler, fake) = fixture(1)?;
    Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
    let mut mirror = Handler::new(handler.models.clone(), handler.router.clone());
    mirror.picker = handler.picker.clone();
    let (mut host, mut child, relay) = connected_bridge(handler).await?;
    enqueue_switch(&mut host, &mut child, 1, "gpt-test-fast").await?;
    let mut queries = vec![];
    for id in [2, 3] {
        send(&mut host,json!({"jsonrpc":"2.0","id":id,"method":"session.queue.removeMostRecent","params":{"sessionId":"test"}})).await?;
        assert_eq!(read(&mut child).await?["id"], id);
        send(
            &mut child,
            json!({"jsonrpc":"2.0","id":id,"result":{"removed":true}}),
        )
        .await?;
        let q = tokio::time::timeout(Duration::from_secs(2), read(&mut child)).await??;
        assert_eq!(q["method"], "session.queue.pendingItems");
        assert_eq!(q["params"], json!({"sessionId":"test"}));
        queries.push(q["id"].clone());
    }
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":queries[0],"error":{"code":-32603,"message":"busy"}}),
    )
    .await?;
    let retry = tokio::time::timeout(Duration::from_secs(2), read(&mut child)).await??;
    assert_eq!(retry["method"], "session.queue.pendingItems");
    for (query, reply) in [(&queries[1], 3), (&retry["id"], 2)] {
        send(
            &mut child,
            json!({"jsonrpc":"2.0","id":query,"result":{"items":[{"id":"queue-1"}]}}),
        )
        .await?;
        assert_eq!(read(&mut host).await?["id"], reply);
    }
    send(&mut child,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test","event":{"type":"session.model_change","data":{"source":"sdk","newModel":"gpt-test"}}}})).await?;
    let projected = read(&mut host).await?;
    assert_eq!(
        projected["params"]["event"]["data"]["newModel"],
        "gpt-test-fast"
    );
    let (req, mut ctx) = http_handler_inputs(
        "test",
        "POST",
        "https://api.githubcopilot.com/responses",
        http::HeaderMap::new(),
        json!({"model":"gpt-test","input":"after drain","stream":false}).to_string(),
    );
    ctx.session_id = Some("test".into());
    ctx.agent_invocation_id = Some("turn".into());
    ctx.interaction_type = Some("conversation".into());
    let reply = mirror.send_request(req, &ctx).await?;
    assert_eq!(reply.status, 200);
    assert_eq!(fake.log.lock()[0]["service_tier"], "priority");
    host.shutdown().await?;
    relay.await??;
    Ok(())
}

#[tokio::test]
async fn moved_queue_does_not_restore_priority_from_a_stale_snapshot() -> Result<()> {
    let (mut handler, _) = fixture(1)?;
    Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
    let picker = handler.picker.clone();
    let (mut host, mut child, relay) = connected_bridge(handler).await?;
    enqueue_switch(&mut host, &mut child, 1, "gpt-test-fast").await?;
    enqueue_switch(&mut host, &mut child, 2, "gpt-test").await?;
    send(&mut host,json!({"jsonrpc":"2.0","id":3,"method":"session.queue.pendingItems","params":{"sessionId":"test"}})).await?;
    read(&mut child).await?;
    send(&mut host,json!({"jsonrpc":"2.0","id":4,"method":"session.queue.moveItem","params":{"sessionId":"test","id":"queue-2","toPosition":0}})).await?;
    read(&mut child).await?;
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":4,"result":{"changed":true}}),
    )
    .await?;
    let check = read(&mut child).await?;
    assert_eq!(check["method"], "session.queue.pendingItems");
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":3,"result":{"items":[{"id":"queue-1"},{"id":"queue-2"}]}}),
    )
    .await?;
    assert_eq!(read(&mut host).await?["id"], 3);
    let event = json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test","event":{"type":"session.model_change","data":{"source":"sdk","newModel":"gpt-test"}}}});
    send(&mut child, event.clone()).await?;
    assert_eq!(
        read(&mut host).await?["params"]["event"]["data"]["newModel"],
        "gpt-test"
    );
    assert!(picker.speed("test", "gpt-test", true, None)?.is_none());
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":check["id"],"result":{"items":[{"id":"queue-1"}]}}),
    )
    .await?;
    assert_eq!(read(&mut host).await?["id"], 4);
    send(&mut child, event).await?;
    assert_eq!(
        read(&mut host).await?["params"]["event"]["data"]["newModel"],
        "gpt-test-fast"
    );
    host.shutdown().await?;
    relay.await??;
    Ok(())
}

#[tokio::test]
async fn uncertain_queue_removal_does_not_promote_standard_to_priority() -> Result<()> {
    for (retry, kept) in [(false, false), (true, false), (true, true), (false, true)] {
        let (mut handler, _) = fixture(1)?;
        Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
        let picker = handler.picker.clone();
        let (mut host, mut child, relay) = connected_bridge(handler).await?;
        enqueue_switch(&mut host, &mut child, 1, "gpt-test-fast").await?;
        send(&mut host,json!({"jsonrpc":"2.0","id":2,"method":"session.queue.removeMostRecent","params":{"sessionId":"test"}})).await?;
        read(&mut child).await?;
        send(
            &mut child,
            json!({"jsonrpc":"2.0","id":2,"result":{"removed":true}}),
        )
        .await?;
        let check = read(&mut child).await?;
        assert_eq!(check["method"], "session.queue.pendingItems");
        if !retry || kept {
            send(&mut child,json!({"jsonrpc":"2.0","id":check["id"],"error":{"code":-32603,"message":"temporary"}})).await?;
        }
        let again = tokio::time::timeout(Duration::from_secs(5), read(&mut child)).await??;
        assert_eq!(again["method"], "session.queue.pendingItems");
        let items = if kept {
            json!([{"id":"queue-1"}])
        } else {
            json!([])
        };
        if retry {
            send(
                &mut child,
                json!({"jsonrpc":"2.0","id":again["id"],"result":{"items":items}}),
            )
            .await?;
        } else {
            send(&mut child,json!({"jsonrpc":"2.0","id":again["id"],"error":{"code":-32603,"message":"still unavailable"}})).await?;
        }
        assert_eq!(read(&mut host).await?["result"]["removed"], true);
        if !kept {
            enqueue_switch(&mut host, &mut child, 3, "gpt-test").await?;
        } else if !retry {
            send(&mut host,json!({"jsonrpc":"2.0","id":4,"method":"session.queue.pendingItems","params":{"sessionId":"test"}})).await?;
            read(&mut child).await?;
            send(
                &mut child,
                json!({"jsonrpc":"2.0","id":4,"result":{"items":items}}),
            )
            .await?;
            read(&mut host).await?;
        }
        send(&mut child,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test","event":{"type":"session.model_change","data":{"newModel":"gpt-test"}}}})).await?;
        let event = read(&mut host).await?;
        assert_eq!(
            picker
                .speed("test", "gpt-test", true, None)?
                .is_some_and(|s| s.priority),
            kept,
            "{event}"
        );
        host.shutdown().await?;
        relay.await??;
    }
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn selection_store_failure_is_scoped_to_the_request_or_event() -> Result<()> {
    for method in [
        "session.model.switchTo",
        "session.model.switchFusionTier",
        "queued",
    ] {
        let dir = tempfile::tempdir()?;
        let (mut handler, _) = fixture(1)?;
        Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
        handler.picker = Arc::new(picker::Picker::persistent(dir.path().into()));
        let picker = handler.picker.clone();
        let mut params = json!({"sessionId":"test","model":"hydra-gpt-fusion"});
        let initial = picker
            .prepare(&handler.models, "session.create", &mut params)?
            .unwrap();
        picker.commit("test", initial.choice)?;
        let path = dir.path().join(crate::wire::digest("test"));
        std::fs::rename(&path, dir.path().join("original"))?;
        std::fs::create_dir(&path)?;
        let (mut host, mut child, relay) = connected_bridge(handler).await?;
        if method == "queued" {
            enqueue_switch(&mut host, &mut child, 1, "gpt-test-fast").await?;
            send(&mut child,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test","event":{"type":"session.model_change","data":{"newModel":"gpt-test"}}}})).await?;
        } else {
            let (params, result) = if method == "session.model.switchTo" {
                (
                    json!({"sessionId":"test","modelId":"gpt-test-fast"}),
                    json!({"status":"applied","modelId":"gpt-test"}),
                )
            } else {
                (
                    json!({"sessionId":"test","fusionTier":"max"}),
                    json!({"status":"pending","pendingFusionTier":"max"}),
                )
            };
            send(
                &mut host,
                json!({"jsonrpc":"2.0","method":method,"id":1,"params":params}),
            )
            .await?;
            read(&mut child).await?;
            send(&mut child, json!({"jsonrpc":"2.0","id":1,"result":result})).await?;
        }
        let reply = read(&mut host).await?;
        if method == "queued" {
            assert_eq!(reply["params"]["event"]["type"], "session.warning");
            assert_eq!(
                read(&mut host).await?["params"]["event"]["data"]["newModel"],
                "gpt-test"
            );
        } else {
            assert_eq!(reply["error"]["code"], -32603);
        }
        assert!(picker.current("test").is_none());
        if method == "session.model.switchFusionTier" {
            send(&mut host,json!({"jsonrpc":"2.0","id":3,"method":"session.delete","params":{"sessionId":"test"}})).await?;
            assert_eq!(read(&mut child).await?["method"], "session.delete");
            send(
                &mut child,
                json!({"jsonrpc":"2.0","id":3,"result":{"success":true}}),
            )
            .await?;
            let deleted = read(&mut host).await?;
            assert_eq!(deleted["error"]["code"], -32603);
            assert!(
                deleted["error"]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("已删除") && s.contains("偏好"))
            );
        }
        send(&mut host,json!({"jsonrpc":"2.0","id":2,"method":"session.model.getCurrent","params":{"sessionId":"other"}})).await?;
        assert_eq!(read(&mut child).await?["id"], 2);
        send(
            &mut child,
            json!({"jsonrpc":"2.0","id":2,"result":{"modelId":"gpt-test"}}),
        )
        .await?;
        assert_eq!(read(&mut host).await?["result"]["modelId"], "gpt-test");
        host.shutdown().await?;
        relay.await??;
    }
    Ok(())
}

#[tokio::test]
async fn bridge_registers_before_ready_and_correlates_interleaved_catalog_and_tool_calls()
-> Result<()> {
    let (mut handler, _) = fixture(1)?;
    Arc::make_mut(&mut handler.models.0)[1].supports_fast = true;
    let picker = handler.picker.clone();
    let (mut host, mut child, relay) = connected_bridge(handler).await?;
    let peers = async {
        send(
            &mut host,
            json!({"jsonrpc":"2.0","id":1,"method":"models.list","params":{}}),
        )
        .await?;
        assert_eq!(read(&mut child).await?["method"], "models.list");
        let tool = json!({"jsonrpc":"2.0","id":1,"method":"permission.request","params":{"input":"原样保留 gpt-test"}});
        send(&mut child, tool.clone()).await?;
        assert_eq!(read(&mut host).await?, tool);
        let reply = json!({"jsonrpc":"2.0","id":1,"result":{"kind":"denied-by-rules"}});
        send(&mut host, reply.clone()).await?;
        assert_eq!(read(&mut child).await?, reply);
        send(&mut child, json!({"jsonrpc":"2.0","id":1,"result":{"models":[{"id":"gpt-missing"},{"id":"gemini"},{"id":"gpt-test"}]}})).await?;
        let result = read(&mut host).await?;
        assert_eq!(
            result["result"]["models"],
            json!([{"id":"gemini"},{"id":"gpt-test"},{"id":"gpt-test-fast"}])
        );
        let sync = json!({"jsonrpc":"2.0","id":4,"method":"session.provider.sync","params":{"providers":[],"models":[]}});
        send(&mut host, sync.clone()).await?;
        assert_eq!(read(&mut child).await?, sync);
        send(&mut host, json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"model":"gpt-missing"}})).await?;
        assert!(
            read(&mut host).await?["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ChatGPT")
        );
        for (id, model, reply, expected) in [
            (
                5,
                "hydra-gpt-fusion",
                json!({"status":"applied","modelId":"auto"}),
                "hydra-gpt-fusion",
            ),
            (
                7,
                "gpt-test",
                json!({"status":"confirmation_required"}),
                "hydra-gpt-fusion",
            ),
            (
                9,
                "gpt-test",
                json!({"status":"applied","deferred":true}),
                "hydra-gpt-fusion",
            ),
        ] {
            let mut params = json!({"sessionId":"test","modelId":model});
            if id == 5 {
                params["reasoningEffort"] = "max".into();
            }
            send(
                &mut host,
                json!({"jsonrpc":"2.0","id":id,"method":"session.model.switchTo","params":params}),
            )
            .await?;
            let forwarded = read(&mut child).await?;
            if id == 5 {
                assert_eq!(
                    forwarded["params"],
                    json!({"sessionId":"test","modelId":"auto","fusionTier":"max"})
                );
            }
            send(&mut child, json!({"jsonrpc":"2.0","id":id,"result":reply})).await?;
            read(&mut host).await?;
            send(&mut host,json!({"jsonrpc":"2.0","id":id+1,"method":"session.model.getCurrent","params":{"sessionId":"test"}})).await?;
            read(&mut child).await?;
            send(&mut child,json!({"jsonrpc":"2.0","id":id+1,"result":{"modelId":"auto","autoTier":"hydrafusion-max"}})).await?;
            let current = read(&mut host).await?;
            assert_eq!(current["result"]["modelId"], expected);
            assert_eq!(current["result"]["reasoningEffort"], "max");
        }
        let event = json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test",
            "event":{"type":"session.model_change","data":{"newModel":"gpt-test"}}}});
        send(&mut child, event.clone()).await?;
        assert_eq!(read(&mut host).await?, event);
        send(
            &mut host,
            json!({"jsonrpc":"2.0","id":11,"method":"session.model.switchTo",
            "params":{"sessionId":"test","modelId":"hydra-gpt-fusion"}}),
        )
        .await?;
        read(&mut child).await?;
        send(
            &mut child,
            json!({"jsonrpc":"2.0","id":11,"result":{"status":"applied","modelId":"auto"}}),
        )
        .await?;
        read(&mut host).await?;
        assert!(picker.current("test").unwrap().fusion());
        for (agent, tier) in [
            (json!("child"), Some(json!("intelligence"))),
            (Value::Null, Some(json!("unknown-tier"))),
            (json!("child"), Some(Value::Null)),
            (Value::Null, None),
        ] {
            let mut data = json!({"source":"sdk","previousModel":"auto","newModel":"auto","previousAutoTier":"hydrafusion"});
            if let Some(tier) = tier {
                data["autoTier"] = tier;
            }
            send(
                &mut child,
                json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"test",
                "event":{"type":"session.model_change","agentId":agent,"data":data}}}),
            )
            .await?;
            read(&mut host).await?;
            assert_eq!(picker.current("test").unwrap().tier(), Some("high"));
        }
        for (id, result) in [
            (41, json!({"error":{"code":-32602,"message":"rejected"}})),
            (
                42,
                json!({"result":{"status":"failed","pendingFusionTier":"max"}}),
            ),
            (
                43,
                json!({"result":{"status":"pending","pendingFusionTier":"max","effectiveFusionTier":"high"}}),
            ),
        ] {
            send(
                &mut host,
                json!({"jsonrpc":"2.0","id":id,"method":"session.model.switchFusionTier",
                "params":{"sessionId":"test","fusionTier":"max"}}),
            )
            .await?;
            read(&mut child).await?;
            assert_eq!(picker.current("test").unwrap().tier(), Some("high"));
            let mut response = result;
            response["jsonrpc"] = "2.0".into();
            response["id"] = id.into();
            send(&mut child, response.clone()).await?;
            assert_eq!(read(&mut host).await?, response);
            assert_eq!(
                picker.current("test").unwrap().tier(),
                Some(if id == 43 { "max" } else { "high" })
            );
        }
        send(
            &mut host,
            json!({"jsonrpc":"2.0","id":12,"method":"session.model.switchTo",
            "params":{"sessionId":"test","modelId":"gpt-test-fast"}}),
        )
        .await?;
        assert_eq!(read(&mut child).await?["params"]["modelId"], "gpt-test");
        send(&mut child, event.clone()).await?;
        assert_eq!(
            read(&mut host).await?["params"]["event"]["data"]["newModel"],
            "gpt-test-fast"
        );
        send(&mut child, json!({"jsonrpc":"2.0","id":12,"result":{"status":"applied","modelId":"auto","deferred":true,"queueId":"done"}})).await?;
        read(&mut host).await?;
        assert!(
            picker
                .current("test")
                .is_some_and(|c| c.fast() && !c.fusion())
        );
        // 失败中断不清队列；成功回执也不能清掉中断请求之后才入队的切换。
        for (id, interrupted) in [(20, false), (30, true)] {
            let enqueue = |id, model| {
                json!({"jsonrpc":"2.0","id":id,"method":"session.model.switchTo",
                "params":{"sessionId":"test","modelId":model}})
            };
            send(&mut host, enqueue(id, "gpt-test")).await?;
            read(&mut child).await?;
            send(
                &mut child,
                json!({"jsonrpc":"2.0","id":id,"result":{"deferred":true,"queueId":"prior"}}),
            )
            .await?;
            read(&mut host).await?;
            send(&mut host,json!({"jsonrpc":"2.0","id":id+1,"method":"session.interruptMainTurn","params":{"sessionId":"test"}})).await?;
            read(&mut child).await?;
            if interrupted {
                send(&mut host, enqueue(id + 2, "gpt-test-fast")).await?;
                read(&mut child).await?;
                send(
                    &mut child,
                    json!({"jsonrpc":"2.0","id":id+2,"result":{"deferred":true,"queueId":"later"}}),
                )
                .await?;
                read(&mut host).await?;
            }
            send(
                &mut child,
                json!({"jsonrpc":"2.0","id":id+1,"result":{"interrupted":interrupted}}),
            )
            .await?;
            read(&mut host).await?;
            send(&mut child, event.clone()).await?;
            read(&mut host).await?;
            assert_eq!(picker.current("test").unwrap().fast(), interrupted);
        }
        for (id, model, reply) in [
            (50, "gpt-test", json!({"result":{"removed":false}})),
            (
                60,
                "gpt-test-fast",
                json!({"error":{"code":-32602,"message":"rejected"}}),
            ),
        ] {
            send(&mut host,json!({"jsonrpc":"2.0","id":id,"method":"session.model.switchTo","params":{"sessionId":"test","modelId":model}})).await?;
            read(&mut child).await?;
            send(
                &mut child,
                json!({"jsonrpc":"2.0","id":id,"result":{"deferred":true,"queueId":"kept"}}),
            )
            .await?;
            read(&mut host).await?;
            send(&mut host,json!({"jsonrpc":"2.0","id":id+1,"method":"session.queue.removeMostRecent","params":{"sessionId":"test"}})).await?;
            read(&mut child).await?;
            let mut response = reply;
            response["id"] = (id + 1).into();
            response["jsonrpc"] = "2.0".into();
            send(&mut child, response.clone()).await?;
            assert_eq!(read(&mut host).await?, response);
            send(&mut child, event.clone()).await?;
            assert_eq!(
                read(&mut host).await?["params"]["event"]["data"]["newModel"],
                model
            );
        }
        host.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        peers.await?;
        relay.await?
    })
    .await??;
    Ok(())
}

struct MetadataOnly;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "需要现有订阅授权；speed-stdio-live 会用真实额度发送两次最小合成题"]
async fn native_speed_stdio() -> Result<()> {
    let mode = env::var("C3_NATIVE_TEST").unwrap_or_default();
    if !matches!(mode.as_str(), "speed-stdio-catalog" | "speed-stdio-live") {
        return Ok(());
    }
    let cwd = tempfile::tempdir()?;
    let exe = env::current_exe()?
        .parent()
        .and_then(Path::parent)
        .context("找不到构建目录")?
        .join(format!("HydraFusionCopilot{}", env::consts::EXE_SUFFIX));
    let mut child = Command::new(exe)
        .args(["--server", "--stdio", "--no-auto-update"])
        .current_dir(cwd.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let client = Client::from_streams(
        ClientMode::CodingAgent,
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        cwd.path().into(),
    )?;
    tokio::time::timeout(Duration::from_secs(30), client.verify_protocol_version()).await??;
    let models = client.list_models().await?;
    for base in ["gpt-6.3-astra", models::FUSION] {
        let standard = models
            .iter()
            .find(|m| m.id == base)
            .context("没有标准入口")?;
        let fast = models
            .iter()
            .find(|m| m.id == format!("{base}-fast"))
            .context("没有对应 Fast 入口")?;
        ensure!(
            standard.vendor == fast.vendor
                && standard.supported_reasoning_efforts == fast.supported_reasoning_efforts
        );
        let row = serde_json::to_value(standard)?;
        if base == models::FUSION {
            ensure!(row["supportedReasoningEfforts"] == json!(["high", "max"]));
        } else {
            ensure!(
                row["billing"]["tokenPrices"]["maxPromptTokens"] == 272000
                    && row["billing"]["tokenPrices"]["longContext"]["maxPromptTokens"] == 872000
            );
        }
        let fast_row = serde_json::to_value(fast)?;
        assert_eq!(
            row["capabilities"]["supports"]["vision"],
            fast_row["capabilities"]["supports"]["vision"]
        );
        eprintln!(
            "配对 {} / {} · {:?} · 窗口 {} / {} · vision={}",
            base,
            fast.id,
            standard.supported_reasoning_efforts,
            row["billing"]["tokenPrices"]["maxPromptTokens"],
            row["billing"]["tokenPrices"]["longContext"]["maxPromptTokens"],
            row["capabilities"]["supports"]["vision"]
        );
    }
    if mode == "speed-stdio-live" {
        let mut permissions = crate::permission::Terminal::new(cwd.path().canonicalize()?, false);
        permissions.interactive = false;
        let session = client
            .create_session(
                CreateSessionOptions::default()
                    .with_model("gpt-6.3-astra-fast")
                    .with_inference(|o| {
                        o.with_reasoning_effort("low")
                            .with_context_tier("long_context")
                    })
                    .with_working_directory(cwd.path())
                    .with_enable_config_discovery(false)
                    .with_instructions(|i| i.with_skip_custom_instructions(true))
                    .with_state(|s| s.with_enable_cross_session_store(false))
                    .with_tools(|t| t.with_available_tools(Vec::<String>::new()))
                    .with_permissions(|p| p.with_on_request(Arc::new(permissions)))
                    .with_github(|g| g.with_telemetry_enabled(false)),
            )
            .await?;
        let test = async {
            for (id, word) in [("gpt-6.3-astra-fast", "ONE"), ("gpt-6.3-astra", "TWO")] {
                if !id.ends_with("-fast") {
                    session.set_model(id, None).await?;
                }
                let current = session.rpc().model().get_current().await?;
                ensure!(
                    current.model_id.as_deref() == Some(id)
                        && current.reasoning_effort.as_deref() == Some("low")
                        && current.context_tier
                            == Some(copilot_sdk::session_events::ContextTier::LongContext),
                    "速度或模型配置不符"
                );
                let mut rx = session.subscribe();
                let reply = session
                    .send_and_wait(
                        MessageOptions::new(format!("Reply only {word}."))
                            .with_wait_timeout(Duration::from_secs(90)),
                    )
                    .await?
                    .and_then(|e| e.typed_data::<AssistantMessageData>())
                    .context("未交付回答")?;
                ensure!(reply.content.trim() == word);
                let mut warning = false;
                loop {
                    let e = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await??;
                    match e.event_type.as_str() {
                        "session.warning"
                            if e.data["message"]
                                .as_str()
                                .is_some_and(|s| s.starts_with("Hydra · ")) =>
                        {
                            eprintln!("{}", e.data["message"]);
                            warning = true;
                        }
                        "session.idle" => break,
                        "tool.execution_start" => anyhow::bail!("意外的工具调用"),
                        _ => (),
                    }
                }
                ensure!(!warning || id.ends_with("-fast"));
                eprintln!("{id} · low · long_context · 合成回答正确 · 速度提示={warning}");
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let id = session.id().clone();
        session.disconnect().await?;
        client.delete_session(&id).await?;
        test?;
    }
    client.stop().await?;
    drop(client);
    tokio::time::timeout(Duration::from_secs(12), child.wait()).await??;
    Ok(())
}

#[async_trait::async_trait]
impl CopilotRequestHandler for MetadataOnly {
    async fn send_request(
        &self,
        req: CopilotHttpRequest,
        _: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        if req.method != "GET" {
            return Err(CopilotRequestError::message("测试只允许读取目录和模拟 GPT"));
        }
        copilot_sdk::forward_http(req).await
    }

    async fn open_websocket(
        &self,
        _: &CopilotRequestContext,
        _: CopilotWebSocketResponse,
    ) -> Result<Box<dyn CopilotWebSocketHandler>, CopilotRequestError> {
        Err(CopilotRequestError::message("测试不允许连接模型 WebSocket"))
    }
}

#[tokio::test]
#[ignore = "requires an authorized read-only GitHub catalog; all inference is simulated"]
async fn native_copilot_runs_tools_through_the_subscription_bridge() -> Result<()> {
    if env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("sample.txt");
    fs::write(&file, "HYDRA-LOCAL-FIXTURE")?;
    let path = runtime::runtime_path()?;
    runtime::verify_runtime(&path)?;
    let mut child = Command::new(path)
        .args(["--server", "--stdio", "--no-auto-update"])
        .current_dir(cwd.path())
        .env("COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(5)?;
    handler.forwarder = Some(Arc::new(MetadataOnly));
    let relay = tokio::spawn(bridge::run(
        input,
        output,
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        handler,
    ));
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    tokio::time::timeout(Duration::from_secs(20), client.verify_protocol_version()).await??;
    let mut permissions = crate::permission::Terminal::new(cwd.path().canonicalize()?, true);
    permissions.interactive = false;
    let permissions = Arc::new(permissions);
    let options = CreateSessionOptions::default()
        .with_model("gpt-6.3-astra")
        .with_working_directory(cwd.path())
        .with_enable_config_discovery(false)
        .with_inference(|o| o.with_context_tier("default"))
        .with_events(|e| e.with_streaming(true))
        .with_permissions(|p| p.with_on_request(permissions.clone()))
        .with_github(|g| g.with_telemetry_enabled(false));
    let session = client.create_session(options).await?;
    let id = session.id().clone();
    let result = async {
        let list = session.rpc().model().list().await?;
        let entry = list
            .list
            .iter()
            .find(|m| m["id"] == "gpt-6.3-astra")
            .context("原生 GPT 不可用")?;
        assert_eq!(
            entry["billing"]["token_prices"]["long_context"]["max_prompt_tokens"],
            872000
        );
        assert!(!list.list.iter().any(|m| {
            m["id"]
                .as_str()
                .is_some_and(|s| s.starts_with("hydra-chatgpt/"))
        }));
        fake.next([
            Answer::View(file.display().to_string()),
            Answer::Text("hydra-done"),
        ]);
        let answer = session
            .send_and_wait(
                MessageOptions::new("Read sample.txt").with_wait_timeout(Duration::from_secs(35)),
            )
            .await?;
        let text = answer
            .and_then(|e| e.typed_data::<AssistantMessageData>())
            .context("没有收到 Runtime 的回答")?
            .content;
        assert_eq!(text, "hydra-done");
        {
            let log = fake.log.lock();
            assert_eq!(log.len(), 2);
            assert!(log.iter().all(|raw| raw["model"] == "gpt-6.3-astra"));
            assert!(
                log[1]["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["type"] == "function_call_output"
                        && item["output"].to_string().contains("HYDRA-LOCAL-FIXTURE"))
            );
        }
        async fn budget(session: &copilot_sdk::session::Session) -> Result<i64> {
            Ok(session
                .rpc()
                .metadata()
                .get_context_attribution()
                .await?
                .context_attribution
                .context("缺少上下文统计")?
                .prompt_token_limit)
        }
        let initial = budget(&session).await?;
        ensure!(initial == 255616, "默认档位实际预算不符：{initial}");
        session
            .set_model(
                "gpt-6.3-astra",
                Some(
                    copilot_sdk::SetModelOptions::default()
                        .with_context_tier(copilot_sdk::session_events::ContextTier::LongContext),
                ),
            )
            .await?;
        session
            .send_and_wait(
                MessageOptions::new("Continue").with_wait_timeout(Duration::from_secs(35)),
            )
            .await?;
        let long = budget(&session).await?;
        ensure!(long == 855616, "长档位实际预算不符：{long}");
        session.disconnect().await?;
        let resumed = client
            .resume_session(
                ResumeSessionOptions::new(id.clone())
                    .with_working_directory(cwd.path())
                    .with_enable_config_discovery(false)
                    .with_permissions(|p| p.with_on_request(permissions.clone()))
                    .with_github(|g| g.with_telemetry_enabled(false)),
            )
            .await?;
        let current = resumed.rpc().model().get_current().await?;
        assert_eq!(current.model_id.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(
            current.context_tier,
            Some(copilot_sdk::session_events::ContextTier::LongContext)
        );
        resumed
            .send_and_wait(MessageOptions::new("Resume").with_wait_timeout(Duration::from_secs(35)))
            .await?;
        let restored = budget(&resumed).await?;
        ensure!(restored == 855616, "恢复后长档位实际预算不符：{restored}");
        resumed.disconnect().await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    client.delete_session(&id).await?;
    client.stop().await?;
    drop(client);
    tokio::time::timeout(Duration::from_secs(10), relay).await???;
    child.wait().await?;
    result
}
