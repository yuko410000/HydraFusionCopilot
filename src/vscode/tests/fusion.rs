use super::*;
use copilot_sdk::{CapiSessionOptions, FusionTier, session_events::AutoTier};
use parking_lot::Mutex;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const DRAFT: &str = "gpt-6.2-sol";
const JUDGE: &str = "gpt-6-luna";
const REPAIR: &str = "gpt-6.3-astra";
const FALLBACK: &str = "gpt-6.1-sol";
const TASK: &str = "Refactor the clamp helper across math.js, renderer.js and controls.js. Keep the API stable, handle reversed bounds and NaN, add regression tests and review the change for edge cases. Existing code: function clamp(x,lo,hi){return Math.max(hi,Math.min(lo,x))}";

fn models_fixture() -> Result<Vec<Model>> {
    let base = models()?.remove(0);
    Ok([DRAFT, JUDGE, REPAIR, FALLBACK]
        .map(|id| Model {
            slug: id.into(),
            supports_verbosity: true,
            supports_fast: id != JUDGE,
            ..base.clone()
        })
        .into())
}

fn metadata() -> Value {
    let rows = [DRAFT, JUDGE, REPAIR, FALLBACK, "claude-test"].map(|id| {
        let gpt = id.starts_with("gpt-");
        let (window, prompt) = if id == DRAFT { (48_000, 32_000) } else { (200_000, 180_000) };
        json!({
            "id":id,"name":id,"object":"model","model_picker_enabled":true,
            "vendor":if gpt {"OpenAI"} else {"Anthropic"},
            "policy":{"state":"enabled"},
            "supported_endpoints":[if gpt {"/responses"} else {"/v1/messages"}],
            "capabilities":{"type":"chat","family":id,"tokenizer":"o200k_base",
                "limits":{"max_context_window_tokens":window,"max_prompt_tokens":prompt,"max_output_tokens":16000},
                "supports":{"streaming":true,"tool_calls":true,"vision":true,"reasoning_effort":["medium","high"]}}
        })
    });
    json!({"models":{"data":rows},"auto":{"default_tier":"balance","tiers":[
        {"id":"balance","display_name":"Standard","type":"auto","description":"Standard","status":{"enabled":true}},
        {"id":"intelligence","display_name":"Intelligence","type":"auto","description":"Intelligence","status":{"enabled":true}},
        {"id":"efficiency","display_name":"Efficiency","type":"auto","description":"Efficiency","status":{"enabled":true}},
        {"id":"hydrafusion","display_name":"High","type":"fusion","description":"High","status":{"enabled":true}},
        {"id":"hydrafusion-max","display_name":"Max","type":"fusion","description":"Max","status":{"enabled":true}}
    ]}})
}

fn cascade(repair: &str) -> Value {
    json!({"fusion_mode":"hydrafusion","fusion_pattern":"cascade","plan_version":"2",
        "steps":[
            {"role":"draft","model_id":DRAFT,"reasoning_effort":"medium"},
            {"role":"escalation","model_id":JUDGE,"reasoning_effort":"high"},
            {"role":"repair","model_id":repair,"reasoning_effort":"medium"}
        ],"session":{"token":"offline-fixture","expires_at":0}})
}

#[test]
fn explicit_fusion_defaults_to_high_without_changing_auto_or_saved_tiers() -> Result<()> {
    let catalog = Catalog(models_fixture()?.into());
    let mut params = json!({"model":"fusion"});
    catalog.request("session.create", &mut params)?;
    assert_eq!(params["github"]["capi"]["fusionTier"], "high");
    for (method, mut params) in [
        ("session.create", json!({"model":"auto"})),
        (
            "session.create",
            json!({"model":"fusion","github":{"capi":{"fusionTier":"max"}}}),
        ),
        ("session.resume", json!({"model":"fusion"})),
        (
            "session.model.switchTo",
            json!({"modelId":"auto","autoTier":"hydrafusion-max"}),
        ),
    ] {
        let before = params.clone();
        catalog.request(method, &mut params)?;
        assert_eq!(params, before);
    }
    Ok(())
}

#[derive(Default)]
struct Replay {
    selection_policy: bool,
    routes: Mutex<Vec<Value>>,
    native_messages: Mutex<usize>,
    unexpected: Mutex<Vec<String>>,
    plan: Option<(Arc<crate::adapter::Adapter>, Arc<Router>)>,
    reject: Mutex<Option<Rejection>>,
}

enum Rejection {
    Pause,
    LastSlot,
    #[cfg(feature = "fusion-preview")]
    AfterUnavailable,
}

#[async_trait::async_trait]
impl CopilotRequestHandler for Replay {
    async fn send_request(
        &self,
        req: CopilotHttpRequest,
        ctx: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        let url = url::Url::parse(&req.url).unwrap();
        #[cfg(feature = "fusion-preview")]
        if let Some((adapter, router)) = &self.plan
            && req.method == "POST"
            && url.path() == "/model/fusion"
        {
            assert!(adapter.route_fixture.is_some());
            let raw: Value = serde_json::from_slice(&req.body).unwrap();
            let response = adapter.send_request(req, ctx).await;
            if raw["prompt"] == "budget outside"
                || raw["prompt"]
                    .as_str()
                    .is_some_and(|v| v.contains("No work has started."))
            {
                router.reserve().unwrap();
            }
            return response;
        }
        if let Some((adapter, router)) = &self.plan
            && req.method == "POST"
            && url.path() == "/responses"
        {
            let rejection = self.reject.lock().take();
            match rejection {
                Some(Rejection::Pause) => router.note_failure(crate::metrics::LIMIT),
                Some(Rejection::LastSlot) => router.reserve().unwrap(),
                #[cfg(feature = "fusion-preview")]
                Some(Rejection::AfterUnavailable) => *self.reject.lock() = Some(Rejection::Pause),
                None => (),
            }
            return adapter.send_request(req, ctx).await;
        }
        let value = match (req.method.as_str(), url.path()) {
            ("GET", "/meta") if self.selection_policy => {
                let mut data = metadata();
                let model = &mut data["models"]["data"][2];
                model["capabilities"]["supports"]["reasoning_effort"] =
                    json!(["none", "low", "high"]);
                model["default_reasoning_effort"] = "none".into();
                data
            }
            ("GET", "/meta") => metadata(),
            ("GET", "/models") => metadata()["models"].take(),
            ("POST", "/auto") => {
                let raw: Value = serde_json::from_slice(&req.body).unwrap();
                assert!(matches!(
                    raw["tier"].as_str(),
                    Some("balance" | "intelligence" | "efficiency") | None
                ));
                if raw["prompt"]
                    .as_str()
                    .is_some_and(|s| s.contains("fail activation"))
                {
                    return Err(CopilotRequestError::message("fixture auto unavailable"));
                }
                json!({"selected_model":{"id":FALLBACK},"available_models":[FALLBACK],"session_token":"offline-test","expires_at":2000000000})
            }
            ("POST", "/v1/messages") => {
                let raw: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(raw["model"], "claude-test");
                assert!(raw["messages"].to_string().contains("Second question"));
                *self.native_messages.lock() += 1;
                let frames = [
                    json!({"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant","model":"claude-test","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"native answer"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
                    json!({"type":"message_stop"}),
                ];
                let body = frames
                    .into_iter()
                    .map(|frame| {
                        format!(
                            "event: {}\ndata: {frame}\n\n",
                            frame["type"].as_str().unwrap()
                        )
                    })
                    .collect::<String>();
                let mut headers = http::HeaderMap::new();
                headers.insert("content-type", "text/event-stream".parse().unwrap());
                return Ok(CopilotHttpResponse::new(
                    200,
                    None,
                    headers,
                    Box::pin(futures::stream::once(async move {
                        Ok(bytes::Bytes::from(body))
                    })),
                ));
            }
            ("POST", "/model/fusion") => {
                let raw: Value = serde_json::from_slice(&req.body).unwrap();
                let reply = match raw["fusion_mode"].as_str() {
                    _ if raw["prompt"] == "malformed" => json!({"steps":[]}),
                    _ if raw["prompt"].as_str().is_some_and(|s| {
                        s.starts_with("budget ") || s.contains("No work has started.")
                    }) =>
                    {
                        let model = if raw["prompt"]
                            .as_str()
                            .is_some_and(|v| v.contains("No work has started."))
                        {
                            FALLBACK
                        } else {
                            REPAIR
                        };
                        let mut plan = json!({
                            "fusion_mode":raw["fusion_mode"],"fusion_pattern":"solo","plan_version":"2",
                            "steps":[{"role":"generation","model_id":model,"reasoning_effort":"high"}],
                            "session":{"token":"offline-test","expires_at":0}
                        });
                        if raw["prompt"] == "budget outside"
                            || (matches!(
                                raw["prompt"].as_str(),
                                Some("budget alternate" | "budget switch failure")
                            ) && raw["fusion_mode"] == "hydrafusion")
                        {
                            plan["fallback_model_id"] = "claude-test".into();
                        }
                        if raw["prompt"] == "budget upgrade" {
                            plan["steps"][0]["model_id"] = JUDGE.into();
                            plan["escalation"] = json!({"available":true,"model_id":DRAFT,"fusion_pattern":"cascade","steps":cascade(REPAIR)["steps"]});
                        }
                        if raw["prompt"] == "budget solo upgrade" {
                            plan["steps"][0]["model_id"] = JUDGE.into();
                            plan["escalation"] = json!({"available":true,"model_id":DRAFT,"fusion_pattern":"solo","steps":[
                                {"role":"generation","model_id":DRAFT,"reasoning_effort":"medium"}]});
                        }
                        plan
                    }
                    Some("hydrafusion-max") => {
                        let mut plan = json!({
                            "fusion_mode":"hydrafusion-max","fusion_pattern":"solo","plan_version":"2",
                            "steps":[{"role":"generation","model_id":if raw["prompt"] == "unsupported" {"claude-test"} else {REPAIR},"reasoning_effort":"high"}],
                            "session":{"token":"offline-max","expires_at":0}
                        });
                        if raw["prompt"] == "unused Claude fallback" {
                            plan["fallback_model_id"] = "claude-test".into();
                        }
                        plan
                    }
                    _ => cascade(match raw["prompt"].as_str() {
                        Some("Check another example.") => DRAFT,
                        _ => REPAIR,
                    }),
                };
                self.routes.lock().push(raw);
                reply
            }
            _ => {
                self.unexpected.lock().push(url.path().into());
                return Err(CopilotRequestError::message("回放禁止其他请求"));
            }
        };
        let mut headers = http::HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        Ok(CopilotHttpResponse::new(
            200,
            None,
            headers,
            Box::pin(futures::stream::once(async move {
                Ok(bytes::Bytes::from(value.to_string()))
            })),
        ))
    }

    async fn open_websocket(
        &self,
        _: &CopilotRequestContext,
        _: CopilotWebSocketResponse,
    ) -> Result<Box<dyn CopilotWebSocketHandler>, CopilotRequestError> {
        Err(CopilotRequestError::message("回放不允许 WebSocket"))
    }
}

async fn session(client: &Client, cwd: &Path, max: bool) -> Result<copilot_sdk::session::Session> {
    create(client, cwd, max, false).await
}

async fn create(
    client: &Client,
    cwd: &Path,
    max: bool,
    fast: bool,
) -> Result<copilot_sdk::session::Session> {
    let mut permissions = crate::permission::Terminal::new(cwd.canonicalize()?, false);
    permissions.interactive = false;
    let capi = CapiSessionOptions::new().with_enable_web_socket_responses(false);
    let capi = if fast {
        capi
    } else if max {
        capi.with_auto_tier(AutoTier::Custom("hydrafusion-max".into()))
    } else {
        capi.with_fusion_tier(FusionTier::High)
    };
    Ok(client
        .create_session(
            CreateSessionOptions::default()
                .with_model(if fast {
                    "hydra-gpt-fusion-fast"
                } else if max {
                    "auto"
                } else {
                    "fusion"
                })
                .with_inference(|i| {
                    if fast {
                        i.with_reasoning_effort(if max { "max" } else { "high" })
                    } else {
                        i
                    }
                })
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_instructions(|i| i.with_skip_custom_instructions(true))
                .with_state(|s| s.with_enable_cross_session_store(false))
                .with_tools(|tools| tools.with_available_tools(["task"]))
                .with_permissions(|p| p.with_on_request(Arc::new(permissions)))
                .with_github(|g| g.with_telemetry_enabled(false).with_capi(capi)),
        )
        .await?)
}

async fn send_turn(
    session: &copilot_sdk::session::Session,
    prompt: &str,
) -> Result<(String, Value)> {
    send_message(session, MessageOptions::new(prompt), None).await
}

async fn send_message(
    session: &copilot_sdk::session::Session,
    message: MessageOptions,
    degraded: Option<&str>,
) -> Result<(String, Value)> {
    let mut rx = session.subscribe();
    let response = session
        .send_and_wait(message.with_wait_timeout(Duration::from_secs(200)))
        .await;
    let mut completed = None;
    let mut resolved = None;
    let mut repair_warning = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await??;
        let v = event.data;
        match event.event_type.as_str() {
            "session.fusion_resolved" => {
                ensure!(v["routeSource"] == "capi_plan" && resolved.is_none());
                eprintln!(
                    "GitHub {} primary={} judge={} repair={} fallback={} followUp={}",
                    v["pattern"],
                    v["primaryModel"],
                    v["judgeModel"],
                    v["repairModel"],
                    v["fallbackModel"],
                    v["followUpModel"]
                );
                resolved = Some(v["fusionId"].clone());
            }
            "assistant.fusion_phase_completed" => eprintln!(
                "{} {} {} verdict={}",
                v["phaseKind"], v["model"], v["status"], v["verdict"]
            ),
            "session.fusion_completed" => {
                let outcome = if degraded.is_some() {
                    "degraded"
                } else {
                    "completed"
                };
                ensure!(
                    resolved.as_ref() == Some(&v["fusionId"])
                        && v["outcome"] == outcome
                        && v["degradedReason"] == json!(degraded),
                    "outcome={} reason={} requests={}",
                    v["outcome"],
                    v["degradedReason"],
                    v["requestCount"]
                );
                eprintln!(
                    "completed model={} requests={} input={} output={}",
                    v["finalSourceModel"], v["requestCount"], v["inputTokens"], v["outputTokens"]
                );
                completed = Some(v);
            }
            "session.fusion_route_failed" => {
                eprintln!("route failure: {}", v["reason"]);
                if response.is_ok() {
                    anyhow::bail!("原生路由失败，不能交付普通回退");
                }
            }
            "session.warning"
                if v["message"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("Hydra · ")) =>
            {
                repair_warning |= v["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("Runtime 已交由"));
                eprintln!("{}", v["message"])
            }
            "tool.execution_start" => anyhow::bail!("意外的工具调用"),
            "session.idle" => break,
            _ => (),
        }
    }
    let text = response?
        .and_then(|e| e.typed_data::<AssistantMessageData>())
        .context("缺少回答")?
        .content;
    ensure!(
        repair_warning == degraded.is_some(),
        "修复提示与完成状态不符"
    );
    Ok((text, completed.context("缺少 Fusion 完成事件")?))
}

async fn offline_runtime(cwd: &tempfile::TempDir) -> Result<(MockServer, tokio::process::Child)> {
    let server = MockServer::start().await;
    let url = server.uri();
    Mock::given(path("/copilot_internal/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "login":"offline-fixture","id":12345,"copilot_plan":"individual_pro",
            "endpoints":{"api":"https://api.githubcopilot.com","telemetry":url}
        })))
        .mount(&server)
        .await;
    let program = runtime::runtime_path()?;
    runtime::verify_runtime(&program)?;
    let mut command = Command::new(program);
    command.env_clear().current_dir(cwd.path());
    for key in [
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATH",
        "PATHEXT",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "GH_CONFIG_DIR",
    ] {
        command.env(key, cwd.path());
    }
    let child = command
        .args([
            "--server",
            "--stdio",
            "--no-auto-update",
            "--no-auto-login",
            "--auth-token-env",
            "COPILOT_SDK_AUTH_TOKEN",
        ])
        .env("COPILOT_SDK_AUTH_TOKEN", "offline-fixture")
        .env("COPILOT_DEBUG_GITHUB_API_URL", &url)
        .env("COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES", "1")
        .env("HTTP_PROXY", &url)
        .env("HTTPS_PROXY", &url)
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    Ok((server, child))
}

async fn plan_replay(
    cwd: &tempfile::TempDir,
    child: &mut tokio::process::Child,
    services: &crate::engine::Services,
    adapter: Arc<crate::adapter::Adapter>,
) -> Result<(Arc<Replay>, Client)> {
    let replay = Arc::new(Replay {
        plan: Some((
            adapter.clone(),
            services.plan_slot().get().unwrap().1.clone(),
        )),
        ..Default::default()
    });
    let client = Client::from_streams(
        ClientMode::CodingAgent,
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        cwd.path().into(),
    )?;
    client.install_model_handler(replay.clone())?;
    client.verify_protocol_version().await?;
    assert!(client.rpc().llm_inference().set_provider().await?.success);
    services.use_plan_fixture(client.clone(), adapter).await?;
    Ok((replay, client))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "本机 Runtime，隔离模拟账号、目录、预算和推理"]
async fn native_budget_replay() -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        permission::Terminal,
        storage::Record,
    };
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        models()?,
        fake.clone(),
        3,
    ));
    let (replay, _) = plan_replay(&cwd, &mut child, &services, Arc::default()).await?;
    let source = Source::ChatGpt;
    let p = services
        .ready(source)
        .unwrap()
        .choose(Some(REPAIR), None, None)?;
    let controls = crate::chat::controls(&Arc::new(Terminal::default()), Default::default());
    let mut c = Conversation::open(
        services.clone(),
        services.new_record(source, &p)?,
        controls.clone(),
    )?;
    c.send(
        "first question",
        vec![],
        crate::events::channel().0,
        CancellationToken::new(),
    )
    .await?;
    let id = c
        .record
        .history
        .native_session
        .clone()
        .context("missing original id")?;
    *replay.reject.lock() = Some(Rejection::Pause);
    let err = c
        .send(
            "rejected question",
            vec![],
            crate::events::channel().0,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.is::<crate::router::QuotaPaused>(), "{err}");
    assert_eq!(fake.log.lock().len(), 1);
    assert_eq!(c.record.requests, 1);
    let saved = Record::load(cwd.path(), &c.record.id, &c.record.account)?;
    drop(c);
    assert_eq!(saved.history.native_session.as_ref(), Some(&id));
    services.router().unwrap().reconnect();
    let mut c = Conversation::open(services.clone(), saved, controls)?;
    c.send(
        "third question",
        vec![],
        crate::events::channel().0,
        CancellationToken::new(),
    )
    .await?;
    assert_eq!(c.record.history.native_session.as_ref(), Some(&id));
    assert_eq!(c.record.requests, 2);
    {
        let log = fake.log.lock();
        assert_eq!(log.len(), 2);
        let input = log[1]["input"].to_string();
        assert!(input.contains("first question") && input.contains("third question"));
        assert!(!input.contains("rejected question"));
    }
    *replay.reject.lock() = Some(Rejection::LastSlot);
    let err = c
        .send(
            "over budget",
            vec![],
            crate::events::channel().0,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.is::<crate::router::BudgetExhausted>(), "{err}");
    assert_eq!(services.router().unwrap().counts(), (3, Some(3)));
    assert_eq!(fake.log.lock().len(), 2);
    let saved = Record::load(cwd.path(), &c.record.id, &c.record.account)?;
    assert_eq!(saved.requests, 2);
    assert_eq!(saved.history.native_session.as_ref(), Some(&id));
    assert_eq!(saved.history.visible.len(), 2);
    assert_eq!(
        serde_json::to_value(&saved.native_usage)?,
        serde_json::to_value(&c.record.native_usage)?
    );
    assert!(replay.unexpected.lock().is_empty());
    c.close().await;
    services.shutdown().await;
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
fn preview_models() -> Result<Vec<Model>> {
    let mut models = models_fixture()?;
    crate::fusion::advertise(
        &mut models,
        &json!({"tiers":[
            {"fusionTier":"high","status":{"enabled":true}},
            {"fusionTier":"max","status":{"enabled":true}}
        ]}),
    );
    Ok(models)
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime，工具结果分片回传遇到明确限流及 Close 1012"]
async fn native_upload_replay() -> Result<()> {
    stopped_tool_followup("rate").await?;
    stopped_tool_followup("nested-rate").await?;
    stopped_tool_followup("close").await
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime，工具完成后用完本地预算"]
async fn native_tool_budget_replay() -> Result<()> {
    stopped_tool_followup("budget").await
}

#[cfg(windows)]
async fn stopped_tool_followup(fault: &'static str) -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
        plan::{Transport, TurnLink},
        router::{Inference, StreamBody},
    };
    use tokio_util::sync::CancellationToken;
    struct Upload(Arc<Fake>, &'static str);
    #[async_trait::async_trait]
    impl Inference for Upload {
        async fn open(&self, body: Value) -> Result<StreamBody> {
            self.0.open(body).await
        }
        async fn open_main(
            &self,
            body: Value,
            link: &TurnLink,
            _: &crate::wire::Prefix,
        ) -> Result<Transport> {
            if self.0.log.lock().len() == 1 {
                assert!(body["input"].to_string().contains("retained-view-result"));
                self.0.log.lock().push(body.clone());
                return Err(link
                    .interrupted_upload(
                        body,
                        match self.1 {
                            "rate"=>Some(json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded"}})),
                            "nested-rate"=>Some(json!({"type":"response.failed","response":{"id":"r","status":"failed","error":{"code":"rate_limit_exceeded"}}})),
                            _=>None,
                        },
                        Some(1012),
                    )
                    .await?);
            }
            self.0.open(body).await.map(Transport::Http)
        }
    }
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("view.txt");
    std::fs::write(&file, "retained-view-result")?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    fake.next([
        Answer::View(file.display().to_string()),
        Answer::Text("continued"),
    ]);
    let limit = if fault == "budget" { 1 } else { 2 };
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        models()?,
        Arc::new(Upload(fake.clone(), fault)),
        limit,
    ));
    let adapter = Arc::new(crate::adapter::Adapter::default());
    let (replay, client) = plan_replay(&cwd, &mut child, &services, adapter.clone()).await?;
    let source = Source::ChatGpt;
    let profile = services
        .ready(source)
        .unwrap()
        .choose(Some(REPAIR), None, None)?;
    let mut terminal = Terminal::new(cwd.path().canonicalize()?, true);
    terminal.interactive = false;
    let controls = crate::chat::controls(
        &Arc::new(terminal),
        crate::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    );
    let mut c = Conversation::open(
        services.clone(),
        services.new_record(source, &profile)?,
        controls.clone(),
    )?;
    let (tx, mut rx) = events::channel();
    let err = c
        .send("read view.txt", vec![], tx, CancellationToken::new())
        .await
        .unwrap_err();
    let id = adapter.test_sessions.lock().iter().next().cloned().unwrap();
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, events::Event::ToolEnd { ok: true, .. }))
    );
    assert_eq!(fake.log.lock().len(), limit);
    assert_eq!(services.router().unwrap().counts(), (limit, Some(limit)));
    let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
    assert_eq!(saved.requests, limit);
    assert_eq!(saved.responses, 1);
    if matches!(fault, "rate" | "nested-rate") {
        assert_eq!(crate::router::upstream_status(&err), Some(429));
        assert!(!err.is::<crate::router::StreamInterrupted>());
        assert!(saved.history.native_session.is_none());
        services.shutdown().await;
        return Ok(());
    }
    if fault == "budget" {
        assert!(err.is::<crate::router::BudgetExhausted>(), "{err:#}");
    } else {
        assert!(err.to_string().contains("1012"), "{err:#}");
    }
    assert_eq!(saved.history.native_session.as_ref(), Some(&id), "{err:#}");
    assert!(
        saved
            .history
            .visible
            .last()
            .is_some_and(|v| v.incomplete && v.prompt == "read view.txt")
    );
    drop(c);
    client.stop().await?;
    let (_next_server, mut next_child) = offline_runtime(&cwd).await?;
    let restarted = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        models()?,
        fake.clone(),
        1,
    ));
    let (next_replay, _) = plan_replay(&cwd, &mut next_child, &restarted, Arc::default()).await?;
    let mut c = Conversation::open(restarted.clone(), saved, controls)?;
    let reply = c
        .send(
            "continue",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(reply.answer, "continued");
    assert_eq!(c.record.history.native_session, Some(id));
    let input = fake.log.lock().last().unwrap()["input"].to_string();
    assert!(input.contains("retained-view-result") && input.contains("read view.txt"));
    assert_eq!(fake.log.lock().len(), limit + 1);
    assert!(replay.unexpected.lock().is_empty() && next_replay.unexpected.lock().is_empty());
    c.close().await;
    restarted.shutdown().await;
    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "仅用隔离 Runtime 和本机只读临时文件验证工具后的中断恢复"]
async fn native_tool_interruption_replay() -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
    };
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("sample.txt");
    std::fs::write(&file, "tool-result-marker")?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        models()?,
        fake.clone(),
        17,
    ));
    let (replay, _) = plan_replay(&cwd, &mut child, &services, Arc::default()).await?;
    let source = Source::ChatGpt;
    let p = services
        .ready(source)
        .unwrap()
        .choose(Some(REPAIR), None, None)?;
    let mut terminal = Terminal::new(cwd.path().canonicalize()?, true);
    terminal.interactive = false;
    let controls = crate::chat::controls(
        &Arc::new(terminal),
        crate::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    );
    for (conflict, repeat) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut c = Conversation::open(
            services.clone(),
            services.new_record(source, &p)?,
            controls.clone(),
        )?;
        let start = fake.log.lock().len();
        let isolated = || {
            Answer::Frames(vec![
                json!({"type":"response.created","response":{"id":"one","status":"in_progress","output":[]}}),
                json!({"type":"response.completed","response":{"id":"other","status":"completed","output":[
                    {"id":"alien","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"unrelated-final"}]}
                ]}}),
            ])
        };
        fake.next([
            Answer::View(file.display().to_string()),
            if conflict { isolated() } else { Answer::Broken },
        ]);
        if repeat && conflict {
            fake.next([Answer::Frames(vec![
                json!({"type":"response.created","response":{"id":"one","output":[]}}),
                json!({"type":"response.output_text.delta","delta":"partial"}),
                json!({"type":"response.completed","response":{"id":"other","status":"completed","output":[]}}),
            ])]);
        } else if repeat {
            fake.next([Answer::Frames(vec![json!({"type":"response.created","response":{"id":"empty","status":"in_progress","output":[]}})]),isolated(), isolated()]);
        }
        if !repeat || !conflict {
            fake.next([Answer::Text("continued")]);
        }
        let error = c
            .send(
                "read sample.txt",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let id = c.record.history.native_session.clone();
        let executed = fake.log.lock()[start + 1]["input"]
            .to_string()
            .contains("tool-result-marker");
        assert_eq!(error.is::<crate::wire::ResponseIdConflict>(), conflict);
        assert!(
            c.record
                .history
                .visible
                .last()
                .is_some_and(|item| item.interrupted && item.incomplete)
        );
        assert!(executed && fake.log.lock().len() == start + 2);
        if repeat && conflict {
            let err = c
                .send(
                    "continue with a non-isolated conflict",
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                err.downcast_ref::<crate::wire::ResponseIdConflict>()
                    .is_some_and(|v| !v.isolated)
            );
            assert!(
                c.record.history.native_session.is_none()
                    && c.record.history.interrupted_tool_session.is_none()
            );
            c.close().await;
            continue;
        }
        if repeat {
            let mut switched =
                crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
            assert_eq!(switched.history.interrupted_tool_session, id);
            let other = services
                .ready(source)
                .unwrap()
                .choose(Some("gpt-test"), None, None)?;
            services.select(&mut switched, source, &other)?;
            assert!(switched.history.interrupted_tool_session.is_none());
        }
        for attempt in 0..if repeat { 3 } else { 0 } {
            c.close().await;
            let prior = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
            drop(c);
            c = Conversation::open(services.clone(), prior, controls.clone())?;
            let e = c
                .send(
                    if attempt == 0 {
                        "continue after transport break"
                    } else {
                        "continue again"
                    },
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            if attempt == 0 {
                assert!(e.is::<crate::router::StreamInterrupted>(), "{e:#}");
            } else {
                assert!(
                    e.downcast_ref::<crate::wire::ResponseIdConflict>()
                        .is_some_and(|v| v.isolated)
                );
            }
            assert_eq!(fake.log.lock().len(), start + 3 + attempt);
            let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
            assert!(saved.last_reports.is_empty());
            assert_eq!(saved.history.native_session, id, "attempt={attempt}");
            assert_eq!(saved.history.interrupted_tool_session, id);
            assert!(
                saved
                    .history
                    .visible
                    .last()
                    .is_some_and(|x| x.interrupted && x.incomplete)
            );
        }
        if repeat {
            let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
            drop(c);
            c = Conversation::open(services.clone(), saved, controls.clone())?;
        }
        let reply = c
            .send(
                "continue",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        let input = fake.log.lock()[start + 2 + 3 * usize::from(repeat)]["input"].to_string();
        assert_eq!(reply.answer, "continued");
        assert!(c.record.history.interrupted_tool_session.is_none());
        assert!(
            id.is_some()
                && id == c.record.history.native_session
                && input.contains("tool-result-marker")
                && !input.contains("unrelated-final")
        );
        if repeat {
            fake.next([Answer::Broken, isolated()]);
            let first = c
                .send(
                    "without a tool",
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(first.is::<crate::router::StreamInterrupted>());
            assert_eq!(c.record.history.native_session, id);
            let next = c
                .send(
                    "continue without tool",
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(next.is::<crate::wire::ResponseIdConflict>());
            assert!(c.record.history.native_session.is_none());
        }
        c.close().await;
    }
    assert!(replay.unexpected.lock().is_empty());
    services.shutdown().await;
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "本机 Runtime，隔离模拟账号、Fusion 路由和推理"]
async fn preview_budget_replay() -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events::{self, Event},
        permission::Terminal,
    };
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let models = preview_models()?;
    let fresh = || {
        Arc::new(Services::offline(
            cwd.path(),
            cwd.path(),
            models.clone(),
            fake.clone(),
            4,
        ))
    };
    let services = fresh();
    let routes = Arc::new(Replay::default());
    let mut adapter = crate::adapter::Adapter::default();
    adapter.route_fixture = Some(routes.clone());
    let adapter = Arc::new(adapter);
    let (replay, client) = plan_replay(&cwd, &mut child, &services, adapter.clone()).await?;
    let source = Source::ChatGpt;
    for model in ["@fusion-gpt", "@fusion-max"] {
        let p = services
            .ready(source)
            .unwrap()
            .choose(Some(model), None, None)?;
        let controls = crate::chat::controls(&Arc::new(Terminal::default()), Default::default());
        let mut c = Conversation::open(
            services.clone(),
            services.new_record(source, &p)?,
            controls.clone(),
        )?;
        c.send(
            "budget first",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let id = c
            .record
            .history
            .native_session
            .clone()
            .context("missing id")?;
        let calls = fake.log.lock().len();
        let (tx, mut rx) = events::channel();
        if model == "@fusion-gpt" {
            *replay.reject.lock() = Some(Rejection::Pause);
        } else {
            c.deny_once = Some(REPAIR.into());
        }
        let send = c.send("budget rejected", vec![], tx, CancellationToken::new());
        let interleave = async {
            while let Some(event) = rx.recv().await {
                if let Event::Activity(msg) = event
                    && msg.contains("正在请求 GitHub 重新编排")
                {
                    services.router().unwrap().reserve().unwrap();
                    return true;
                }
            }
            false
        };
        let (result, replanned) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(send, interleave)
        })
        .await?;
        let error = result.unwrap_err();
        assert_eq!(replanned, model == "@fusion-max");
        assert_eq!(
            c.record.history.native_session.as_ref(),
            Some(&id),
            "{error:#}"
        );
        assert_eq!(fake.log.lock().len(), calls);
        if replanned {
            assert!(error.is::<crate::router::BudgetExhausted>(), "{error:#}");
            assert_eq!(services.router().unwrap().counts(), (4, Some(4)));
            let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
            drop(c);
            // 本进程额度用尽，下一次显式发送使用新的进程预算与同一份 SDK 历史。
            let restarted = fresh();
            restarted
                .use_plan_fixture(client.clone(), adapter.clone())
                .await?;
            c = Conversation::open(restarted, saved, controls)?;
        } else {
            assert!(error.is::<crate::router::QuotaPaused>(), "{error:#}");
            services.router().unwrap().reconnect();
        }
        c.send(
            "budget next",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(c.record.history.native_session.as_ref(), Some(&id));
        assert_eq!(c.record.requests, 2);
        let input = fake.log.lock().last().unwrap()["input"].to_string();
        assert!(
            input.contains("budget first")
                && input.contains("budget next")
                && !input.contains("budget rejected")
        );
        assert!(
            !routes
                .routes
                .lock()
                .last()
                .unwrap()
                .to_string()
                .contains("budget rejected")
        );
        c.close().await;
    }
    assert!(replay.unexpected.lock().is_empty() && routes.unexpected.lock().is_empty());
    services.shutdown().await;
    assert_eq!(routes.routes.lock().len(), 6);
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime 模拟双次拒绝及换档前拒绝"]
async fn preview_replan_replay() -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
    };
    use tokio_util::sync::CancellationToken;
    for (model, question) in [
        ("@fusion-max", "budget unavailable"),
        ("@fusion-gpt", "budget outside"),
    ] {
        let cwd = tempfile::tempdir()?;
        let (_server, mut child) = offline_runtime(&cwd).await?;
        let fake = Arc::new(Fake::default());
        let models = preview_models()?;
        let fresh = || {
            Arc::new(Services::offline(
                cwd.path(),
                cwd.path(),
                models.clone(),
                fake.clone(),
                2,
            ))
        };
        let services = fresh();
        let routes = Arc::new(Replay::default());
        let mut adapter = crate::adapter::Adapter::default();
        adapter.route_fixture = Some(routes.clone());
        let adapter = Arc::new(adapter);
        let (replay, client) = plan_replay(&cwd, &mut child, &services, adapter.clone()).await?;
        let source = Source::ChatGpt;
        let p = services
            .ready(source)
            .unwrap()
            .choose(Some(model), None, None)?;
        let controls = crate::chat::controls(&Arc::new(Terminal::default()), Default::default());
        let mut c = Conversation::open(
            services.clone(),
            services.new_record(source, &p)?,
            controls.clone(),
        )?;
        c.send(
            "budget first",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let original = c.record.history.native_session.clone().unwrap();
        if model == "@fusion-max" {
            c.deny_once = Some(REPAIR.into());
        }
        let error = c
            .send(
                question,
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
        assert!(error.is::<crate::router::BudgetExhausted>(), "{error:#}");
        assert_eq!(saved.history.native_session.as_ref(), Some(&original));
        assert_eq!(saved.history.visible.len(), 1);
        assert_eq!(
            routes.routes.lock().len(),
            if model == "@fusion-max" { 3 } else { 2 }
        );
        assert_eq!(fake.log.lock().len(), 1);
        assert_eq!(services.router().unwrap().counts(), (2, Some(2)));
        c.close().await;
        drop(c);
        let restarted = fresh();
        restarted.use_plan_fixture(client, adapter).await?;
        let mut c = Conversation::open(restarted.clone(), saved, controls)?;
        c.send(
            "budget next",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let clean = |s: String| !s.contains(question) && !s.contains("No work has started.");
        assert_eq!(c.record.history.native_session.as_ref(), Some(&original));
        assert!(clean(fake.log.lock().last().unwrap()["input"].to_string()));
        assert!(clean(routes.routes.lock().last().unwrap().to_string()));
        if model == "@fusion-gpt" {
            let turn = c
                .send(
                    "budget alternate",
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await?;
            assert_eq!(turn.submitted, 1);
            assert_eq!(
                routes.routes.lock().last().unwrap()["fusion_mode"],
                "hydrafusion-max"
            );
            assert_eq!(c.record.history.native_session.as_ref(), Some(&original));
        }
        assert!(replay.unexpected.lock().is_empty() && routes.unexpected.lock().is_empty());
        c.close().await;
        restarted.shutdown().await;
    }
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime 模拟自动升级拒绝、原题已撤回后拒绝切档"]
async fn preview_switch_failure_replay() -> Result<()> {
    for fault in [
        "switch",
        "cancel",
        "list",
        "unconfirmed",
        "warm-current",
        "warm-list",
    ] {
        switch_failure_after_retraction(fault).await?;
    }
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
async fn switch_failure_after_retraction(fault: &'static str) -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
    };
    use futures::StreamExt;
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        preview_models()?,
        fake.clone(),
        8,
    ));
    let routes = Arc::new(Replay::default());
    let mut adapter = crate::adapter::Adapter::default();
    adapter.route_fixture = Some(routes.clone());
    let adapter = Arc::new(adapter);
    let replay = Arc::new(Replay {
        plan: Some((
            adapter.clone(),
            services.plan_slot().get().unwrap().1.clone(),
        )),
        ..Default::default()
    });
    let (host, pipe) = duplex(65536);
    let (up, mut down) = io::split(pipe);
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let token = CancellationToken::new();
    let stop = token.clone();
    let query = fault != "switch";
    let arm = Arc::new(Mutex::new(None::<String>));
    let armed = arm.clone();
    let relay = tokio::spawn(async move {
        let requests = bridge::frames(up);
        let replies = bridge::frames(stdout);
        tokio::pin!(requests, replies);
        let mut truncate = None;
        let mut removed = 0;
        let mut session_id = Value::Null;
        let mut signal = Some(tx);
        let mut allowed = false;
        loop {
            tokio::select! {
                req=requests.next()=>{
                    let Some(bytes)=req.transpose()? else {break};
                    let rpc:Value=serde_json::from_slice(&bytes)?;
                    if fault.starts_with("warm-") && armed.lock().as_deref().is_some_and(|s|rpc["params"]["sessionId"]==s) {
                        assert!(!matches!(rpc["method"].as_str(),Some("session.sendAndWait"|"session.model.switchFusionTier"|"session.history.truncate")));
                        if rpc["method"]=="session.model.setAllowedModels" {allowed=true;}
                        if rpc["method"]==if fault=="warm-list" {"session.model.list"}else{"session.model.getCurrent"} && let Some(tx)=signal.take(){
                            assert!(allowed);
                            let _=tx.send(0);
                            bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"fixture read denied"}}))?).await?;
                            continue;
                        }
                    }
                    if rpc["method"]=="session.history.truncate" {
                        truncate=rpc["id"].as_u64();
                        session_id=rpc["params"]["sessionId"].clone();
                        removed=0;
                    }
                    if fault=="unconfirmed" && signal.is_none() && rpc["method"]=="session.model.getCurrent" && rpc["params"]["sessionId"]==session_id {
                        bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"modelId":"auto"}}))?).await?;
                        continue;
                    }
                    if rpc["method"]==if query {"session.model.list"} else {"session.model.switchFusionTier"} && removed>0 && rpc["params"]["sessionId"]==session_id && let Some(tx)=signal.take(){
                        let _=tx.send(removed);
                        if fault=="cancel" {
                            stop.cancel();
                            continue;
                        }
                        bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"fixture tier denied"}}))?).await?;
                    } else {bridge::write(&mut stdin,&bytes).await?;}
                }
                reply=replies.next()=>{
                    let Some(bytes)=reply.transpose()? else {break};
                    let rpc:Value=serde_json::from_slice(&bytes)?;
                    if truncate.is_some() && rpc["id"].as_u64()==truncate {
                        removed=rpc["result"]["eventsRemoved"].as_u64().unwrap_or_default();
                        truncate=None;
                    }
                    bridge::write(&mut down,&bytes).await?;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    });
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    client.install_model_handler(replay.clone())?;
    client.verify_protocol_version().await?;
    assert!(client.rpc().llm_inference().set_provider().await?.success);
    services.use_plan_fixture(client, adapter).await?;
    let source = Source::ChatGpt;
    let mut terminal = Terminal::new(cwd.path().canonicalize()?, true);
    terminal.interactive = false;
    let controls = crate::chat::controls(
        &Arc::new(terminal),
        crate::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    );
    for (model, prompt) in [
        ("@fusion-high", "budget upgrade"),
        ("@fusion-gpt", "budget switch failure"),
    ] {
        if query && model == "@fusion-high" {
            continue;
        }
        if query {
            let file = cwd.path().join("prior.txt");
            std::fs::write(&file, "strict-prior-tool-result")?;
            fake.next([
                Answer::View(file.display().to_string()),
                Answer::Text("done"),
            ]);
        }
        let p = services
            .ready(source)
            .unwrap()
            .choose(Some(model), None, None)?;
        let mut c = Conversation::open(
            services.clone(),
            services.new_record(source, &p)?,
            controls.clone(),
        )?;
        c.send(
            "budget first",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let original = c.record.history.native_session.clone();
        if fault.starts_with("warm-") {
            *arm.lock() = original.clone();
        }
        if model == "@fusion-high" {
            c.deny_once = Some(JUDGE.into());
            *replay.reject.lock() = Some(Rejection::AfterUnavailable);
        }
        let result = tokio::time::timeout(
            Duration::from_secs(16),
            c.send(prompt, vec![], events::channel().0, token.clone()),
        )
        .await?;
        if model == "@fusion-high" {
            assert_eq!(routes.routes.lock().len(), 2);
            assert_eq!(fake.log.lock().len(), 1);
            assert!(result.unwrap_err().is::<crate::router::QuotaPaused>());
            assert_eq!(c.record.history.native_session, original);
            let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
            assert_eq!(saved.history.visible.len(), 1);
            services.router().unwrap().reconnect();
            c.close().await;
            drop(c);
            let mut c = Conversation::open(services.clone(), saved, controls.clone())?;
            c.send(
                "budget after upgrade",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
            assert_eq!(c.record.history.native_session, original);
            let input = fake.log.lock().last().unwrap()["input"].to_string();
            assert!(
                input.contains("budget first")
                    && input.contains("budget after upgrade")
                    && !input.contains(prompt)
            );
            assert!(
                !routes
                    .routes
                    .lock()
                    .last()
                    .unwrap()
                    .to_string()
                    .contains(prompt)
            );
            c.close().await;
            continue;
        }
        let removed = tokio::time::timeout(Duration::from_secs(2), rx).await??;
        assert_eq!(removed == 0, fault.starts_with("warm-"));
        *arm.lock() = None;
        let error = result.unwrap_err();
        if fault == "cancel" {
            assert!(error.is::<crate::chat::Interrupted>(), "{error}");
        } else if query {
            assert_eq!(
                error
                    .downcast_ref::<copilot_sdk::Error>()
                    .and_then(|e| e.rpc_code()),
                Some(-32603)
            );
        } else {
            assert!(error.is::<crate::fusion::TierRejectedAfterRetraction>());
        }
        assert_eq!(fake.log.lock().len(), if query { 2 } else { 3 });
        let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
        if fault == "unconfirmed" {
            assert!(saved.history.native_session.is_none());
            break;
        }
        assert_eq!(saved.history.native_session, original);
        drop(c);
        let mut c = Conversation::open(services.clone(), saved, controls.clone())?;
        c.send(
            "budget next",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let input = fake.log.lock().last().unwrap()["input"].to_string();
        assert!(input.contains("budget first") && !input.contains(prompt));
        if query {
            assert!(input.contains("strict-prior-tool-result"));
        }
        assert!(
            !routes
                .routes
                .lock()
                .last()
                .unwrap()
                .to_string()
                .contains(prompt)
        );
        assert_eq!(c.record.history.native_session, original);
        c.close().await;
        break;
    }
    assert!(replay.unexpected.lock().is_empty() && routes.unexpected.lock().is_empty());
    services.shutdown().await;
    relay.await??;
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test]
#[ignore = "隔离 Runtime 验证派发前取消或暂停不会消耗复审邀约"]
async fn preview_review_offer_replay() -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
    };
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        preview_models()?,
        fake.clone(),
        12,
    ));
    let routes = Arc::new(Replay::default());
    let mut adapter = crate::adapter::Adapter::default();
    adapter.route_fixture = Some(routes.clone());
    let (replay, _) = plan_replay(&cwd, &mut child, &services, Arc::new(adapter)).await?;
    let source = Source::ChatGpt;
    let p = services
        .ready(source)
        .unwrap()
        .choose(Some("@fusion-high"), None, None)?;
    let mut c = Conversation::open(
        services.clone(),
        services.new_record(source, &p)?,
        crate::chat::controls(&Arc::new(Terminal::default()), Default::default()),
    )?;
    fake.next([
        Answer::Text("first answer"),
        Answer::Text("reviewed answer"),
        Answer::Text(r#"{"score":5,"rationale":"accepted"}"#),
    ]);
    let (tx, mut rx) = events::channel();
    c.send("budget upgrade", vec![], tx, CancellationToken::new())
        .await?;
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e,events::Event::Text(s) if s.contains("/escalate")))
    );
    let router = services.router().unwrap();
    for (prompt, cancel) in [
        ("/escalate", true),
        ("/escalate", false),
        ("ordinary", true),
        ("ordinary", false),
        ("/compact", true),
        ("/compact", false),
    ] {
        let token = CancellationToken::new();
        let task = c.send(prompt, vec![], events::channel().0, token.clone());
        tokio::pin!(task);
        if let std::task::Poll::Ready(r) = futures::poll!(&mut task) {
            anyhow::bail!("prompt={prompt} cancel={cancel} 预检前已经结束: {r:?}");
        }
        if cancel {
            token.cancel();
            assert!(task.await.unwrap_err().is::<crate::chat::Interrupted>());
        } else {
            router.note_failure(crate::metrics::LIMIT);
            assert!(task.await.unwrap_err().is::<crate::router::QuotaPaused>());
            router.reconnect();
        }
        assert_eq!(fake.log.lock().len(), 1);
    }
    let reply = c
        .send(
            "/escalate",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(reply.answer, "reviewed answer");
    assert!(
        c.send(
            "/escalate",
            vec![],
            events::channel().0,
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(fake.log.lock().len(), 3);
    assert_eq!(routes.routes.lock().len(), 1);
    assert!(replay.unexpected.lock().is_empty() && routes.unexpected.lock().is_empty());
    c.close().await;
    for action in ["budget follow up", "/compact", "selection"] {
        let mut c = Conversation::open(
            services.clone(),
            services.new_record(source, &p)?,
            crate::chat::controls(&Arc::new(Terminal::default()), Default::default()),
        )?;
        let (tx, mut rx) = events::channel();
        c.send("budget upgrade", vec![], tx, CancellationToken::new())
            .await?;
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|e| matches!(e,events::Event::Text(s) if s.contains("/escalate")))
        );
        if action == "selection" {
            let other = services
                .ready(source)
                .unwrap()
                .choose(Some("@fusion-max"), None, None)?;
            c.select(source, &other)?;
            c.select(source, &p)?;
        } else {
            c.send(
                action,
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        }
        let count = fake.log.lock().len();
        assert!(
            c.send(
                "/escalate",
                vec![],
                events::channel().0,
                CancellationToken::new()
            )
            .await
            .is_err()
        );
        assert_eq!(fake.log.lock().len(), count);
        c.close().await;
    }
    services.shutdown().await;
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime，成功 Single 后手动复审首个请求被拒绝"]
async fn preview_manual_rejection_replay() -> Result<()> {
    review_rejection(false).await?;
    review_rejection(true).await
}

#[cfg(all(windows, feature = "fusion-preview"))]
async fn review_rejection(solo: bool) -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
    };
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        preview_models()?,
        fake.clone(),
        5,
    ));
    let routes = Arc::new(Replay::default());
    let mut adapter = crate::adapter::Adapter::default();
    adapter.route_fixture = Some(routes.clone());
    let (replay, _) = plan_replay(&cwd, &mut child, &services, Arc::new(adapter)).await?;
    let source = Source::ChatGpt;
    let p = services
        .ready(source)
        .unwrap()
        .choose(Some("@fusion-high"), None, None)?;
    let mut term = Terminal::new(cwd.path().canonicalize()?, true);
    term.interactive = false;
    let controls = crate::chat::controls(
        &Arc::new(term),
        crate::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    );
    let mut c = Conversation::open(
        services.clone(),
        services.new_record(source, &p)?,
        controls.clone(),
    )?;
    let file = cwd.path().join("manual.txt");
    std::fs::write(&file, "prior-manual-tool-result")?;
    fake.next([
        Answer::View(file.display().to_string()),
        Answer::Text("first successful answer"),
    ]);
    let first = c
        .send(
            if solo {
                "budget first"
            } else {
                "budget upgrade"
            },
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(first.answer, "first successful answer");
    let id = c.record.history.native_session.clone();
    if solo {
        c.deny_once = Some(JUDGE.into());
    }
    *replay.reject.lock() = Some(if solo {
        Rejection::AfterUnavailable
    } else {
        Rejection::Pause
    });
    let error = c
        .send(
            if solo {
                "budget solo upgrade"
            } else {
                "/escalate"
            },
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(error.is::<crate::router::QuotaPaused>(), "{error:#}");
    assert_eq!(fake.log.lock().len(), 2);
    let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
    assert_eq!(saved.history.native_session, id);
    assert_eq!(saved.history.visible.len(), 1);
    services.router().unwrap().reconnect();
    assert!(
        c.send(
            "/escalate",
            vec![],
            events::channel().0,
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    drop(c);
    let mut c = Conversation::open(services.clone(), saved, controls)?;
    c.send(
        "budget next",
        vec![],
        events::channel().0,
        CancellationToken::new(),
    )
    .await?;
    assert_eq!(c.record.history.native_session, id);
    let input = fake.log.lock().last().unwrap()["input"].to_string();
    assert!(
        input.contains("prior-manual-tool-result") && input.contains("first successful answer")
    );
    assert!(!input.contains("budget solo upgrade"));
    assert_eq!(fake.log.lock().len(), 3);
    c.close().await;
    services.shutdown().await;
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime，延迟自动压缩回执直至 Single 主请求完成"]
async fn preview_summary_replay() -> Result<()> {
    for broken in [false, true] {
        delayed_summary(broken, false, false).await?;
    }
    delayed_summary(true, true, true).await?;
    delayed_summary(true, true, false).await
}

#[cfg(all(windows, feature = "fusion-preview"))]
async fn delayed_summary(broken: bool, plain: bool, reported: bool) -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events::{self, Event},
        history::Exchange,
        permission::Terminal,
        router::{Inference, StreamBody},
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    #[derive(Default)]
    struct Delayed {
        summary: Mutex<String>,
        main: Fake,
        finished: Notify,
        broken: bool,
        plain: bool,
        reported: bool,
    }
    #[async_trait::async_trait]
    impl Inference for Delayed {
        async fn open(&self, body: Value) -> Result<StreamBody> {
            if body["prompt_cache_key"] == *self.summary.lock() {
                tokio::time::timeout(Duration::from_secs(5), self.finished.notified())
                    .await
                    .context("主请求未在摘要前完成")?;
                if self.broken {
                    if self.plain {
                        let mut response = json!({"id":"summary","status":"incomplete"});
                        if self.reported {
                            response["usage"] = json!({"input_tokens":100,"output_tokens":5,"input_tokens_details":{"cached_tokens":25}});
                        }
                        return Ok(Box::pin(futures::stream::iter([
                            Ok(json!({"type":"response.created","response":{"id":"summary","status":"in_progress","output":[]}}).to_string()),
                            Ok(json!({"type":"response.incomplete","response":response}).to_string()),
                        ])));
                    }
                    return Ok(Box::pin(futures::stream::empty()));
                }
            }
            self.main.open(body).await
        }
    }
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let source = Source::ChatGpt;
    let fake = Arc::new(Delayed {
        broken,
        plain,
        reported,
        ..Default::default()
    });
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        preview_models()?,
        fake.clone(),
        6,
    ));
    let routes = Arc::new(Replay::default());
    let mut adapter = crate::adapter::Adapter::default();
    adapter.route_fixture = Some(routes);
    let (replay, _) = plan_replay(&cwd, &mut child, &services, Arc::new(adapter)).await?;
    let p = services.ready(source).unwrap().choose(
        Some(if plain { REPAIR } else { "@fusion-high" }),
        Some("64k"),
        None,
    )?;
    let mut record = services.new_record(source, &p)?;
    for i in 0..18 {
        record.history.visible.push(Exchange {
            id: uuid::Uuid::new_v4().to_string(),
            prompt: format!("Inspect synthetic example {i}."),
            answer: " sample marker".repeat(930),
            source: "chatgpt".into(),
            model: DRAFT.into(),
            time: 0,
            incomplete: false,
            interrupted: false,
        });
    }
    *fake.summary.lock() = crate::wire::cache_key(&record.account, &record.id, "compaction");
    let file = cwd.path().join("push.txt");
    std::fs::write(&file, " isolated tool result\n".repeat(750))?;
    fake.main.next([
        Answer::View(file.display().to_string()),
        Answer::Text("buffered-final"),
        Answer::Text("summary"),
    ]);
    let mut terminal = Terminal::new(cwd.path().canonicalize()?, true);
    terminal.interactive = false;
    let controls = crate::chat::controls(
        &Arc::new(terminal),
        crate::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    );
    let mut c = Conversation::open(services.clone(), record, controls.clone())?;
    let (tx, mut rx) = events::channel();
    let mut shown = String::new();
    let mut main = false;
    let mut observe = |e| match e {
        Event::Usage {
            main: true, report, ..
        } if report.first_tool_ms.is_none() => {
            main = true;
            if !plain {
                fake.finished.notify_one();
            }
        }
        Event::Text(s) => {
            shown.push_str(&s);
            if plain && shown.contains("buffered-final") {
                fake.finished.notify_one();
            }
        }
        _ => (),
    };
    let result = {
        let task = c.send("budget summary", vec![], tx, CancellationToken::new());
        tokio::pin!(task);
        loop {
            tokio::select! {
                Some(e)=rx.recv()=>observe(e),
                r=&mut task=>break r
            }
        }
    };
    while let Ok(e) = rx.try_recv() {
        observe(e);
    }
    let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
    if plain {
        assert_eq!(shown, "buffered-final");
        if reported {
            assert!(saved.last_reports.last().is_some_and(|r| r.incomplete
                && r.tokens.input == Some(100)
                && r.tokens.cached == Some(25)));
        } else {
            assert_eq!(saved.last_reports.len(), 2);
            assert!(saved.last_reports.iter().all(|r| !r.incomplete));
        }
        assert!(
            saved.history.native_session.is_some()
                && saved.history.visible.last().unwrap().answer == shown,
            "未保留已交付主答"
        );
        assert!(
            result
                .as_ref()
                .is_err_and(|e| e.is::<crate::adapter::IncompleteSummary>())
        );
    }
    assert!(main && saved.history.native_session.is_some());
    assert_eq!(saved.requests, 3);
    assert_eq!(saved.responses, if broken { 2 } else { 3 });
    let last = saved.history.visible.last().unwrap();
    assert_eq!(last.interrupted, broken);
    if broken && !plain {
        assert!(result.unwrap_err().is::<crate::router::StreamInterrupted>());
    } else if !broken {
        assert_eq!(result?.answer, "buffered-final");
    }
    assert_eq!(
        shown,
        if broken && !plain {
            ""
        } else {
            "buffered-final"
        }
    );
    assert_eq!(last.answer, shown);
    assert_eq!(
        saved
            .history
            .import()
            .to_string()
            .contains("buffered-final"),
        !broken || plain
    );
    assert!(replay.unexpected.lock().is_empty());
    c.close().await;
    if plain {
        assert_eq!(
            saved.history.native_session,
            c.record.history.native_session
        );
        drop(c);
        let reopened = Conversation::open(services.clone(), saved, controls)?;
        assert_eq!(
            reopened.record.history.visible.last().unwrap().answer,
            shown
        );
        assert_eq!(
            reopened.record.history.import()["events"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["data"]["content"],
            shown
        );
    }
    services.shutdown().await;
    Ok(())
}

#[cfg(all(windows, feature = "fusion-preview"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime 模拟重排断流和 Single 工具后无终答"]
async fn preview_interrupted_history_replay() -> Result<()> {
    use crate::{
        engine::{Conversation, Services, Source},
        events,
        permission::Terminal,
    };
    use tokio_util::sync::CancellationToken;
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("read.txt");
    std::fs::write(&file, "history-tool-result")?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        cwd.path(),
        cwd.path(),
        preview_models()?,
        fake.clone(),
        12,
    ));
    let routes = Arc::new(Replay::default());
    let mut adapter = crate::adapter::Adapter::default();
    adapter.route_fixture = Some(routes.clone());
    let (replay, _) = plan_replay(&cwd, &mut child, &services, Arc::new(adapter)).await?;
    let source = Source::ChatGpt;
    let p = services
        .ready(source)
        .unwrap()
        .choose(Some("@fusion-max"), None, None)?;
    let mut terminal = Terminal::new(cwd.path().canonicalize()?, true);
    terminal.interactive = false;
    let controls = crate::chat::controls(
        &Arc::new(terminal),
        crate::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    );
    for (tool, partial) in [(false, false), (true, false), (true, true)] {
        let mut c = Conversation::open(
            services.clone(),
            services.new_record(source, &p)?,
            controls.clone(),
        )?;
        c.send(
            "budget first",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let original = c.record.history.native_session.clone();
        let start = fake.log.lock().len();
        if tool {
            let last = if partial {
                let item = json!({"id":"part","type":"message","role":"assistant","phase":"partial_answer",
                    "status":"completed","content":[{"type":"output_text","text":"partial result"}]});
                Answer::Frames(vec![
                    json!({"type":"response.created","response":{"id":"r","status":"in_progress","output":[]}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":"part","role":"assistant","type":"message","phase":"partial_answer","status":"in_progress","content":[]}}),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"part","content_index":0,"delta":"partial result"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[],"end_turn":false,"usage":{"input_tokens":20,"output_tokens":4,"total_tokens":24}}}),
                ])
            } else {
                Answer::Commentary("working only")
            };
            fake.next([Answer::View(file.display().to_string()), last]);
        } else {
            c.deny_once = Some(REPAIR.into());
            fake.next([Answer::Broken]);
        }
        let (tx, mut rx) = events::channel();
        let result = c
            .send(
                if tool { "budget read" } else { "budget replan" },
                vec![],
                tx,
                CancellationToken::new(),
            )
            .await;
        let delivered =
            std::iter::from_fn(|| rx.try_recv().ok()).any(|e| matches!(e, events::Event::Text(_)));
        let saved = crate::storage::Record::load(cwd.path(), &c.record.id, &c.record.account)?;
        let error = result.unwrap_err();
        assert_eq!(error.to_string().contains("empty_turn"), tool, "{error}");
        assert_eq!(fake.log.lock().len() - start, if tool { 2 } else { 1 });
        if partial {
            let report = saved.last_reports.last().unwrap();
            assert_eq!(report.tokens.output, Some(4));
            assert!(!report.incomplete);
        }
        assert!(!delivered);
        assert_eq!(saved.history.native_session, original);
        let last = saved.history.visible.last().unwrap();
        assert!(last.incomplete && last.interrupted != tool && last.answer.is_empty());
        let notices = saved.history.fusion_notices.clone();
        assert_eq!(notices.len(), usize::from(!tool));
        c.close().await;
        drop(c);
        let mut c = Conversation::open(services.clone(), saved, controls.clone())?;
        c.send(
            "budget continue",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let input = fake.log.lock().last().unwrap()["input"].to_string();
        assert_eq!(c.record.history.native_session, original);
        if tool {
            assert!(input.contains("history-tool-result"));
        } else {
            let log = routes.routes.lock();
            let prior = log.last().unwrap()["previous_user_messages"]
                .as_array()
                .context("缺少原生路由历史")?;
            assert!(
                prior
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| crate::wire::digest(s) == notices[0])
            );
        }
        c.close().await;
    }
    services.shutdown().await;
    ensure!(replay.unexpected.lock().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "本地隔离 Runtime，在核销队列期间让已排队模型实际出队"]
async fn native_queue_drain_replay() -> Result<()> {
    for model in ["claude-test", FALLBACK] {
        queue_during_reconciliation(model, false, false).await?;
    }
    queue_during_reconciliation(FALLBACK, true, false).await?;
    queue_during_reconciliation(FALLBACK, false, true).await
}

async fn queue_during_reconciliation(
    model: &'static str,
    unavailable: bool,
    overlap: bool,
) -> Result<()> {
    use futures::StreamExt;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(4)?;
    handler.models = Catalog(models_fixture()?.into());
    let replay = Arc::new(Replay::default());
    handler.forwarder = Some(replay.clone());
    let (pipe, driver) = duplex(65536);
    let (from_child, to_child) = io::split(pipe);
    let relay = tokio::spawn(bridge::run(input, output, from_child, to_child, handler));
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.next([Answer::Gated(gate.clone(), "first")]);
    let release = gate.clone();
    let second = Arc::new(tokio::sync::Notify::new());
    let (ready, waiting) = tokio::sync::oneshot::channel();
    let (confirmed, mut confirmed_rx) = tokio::sync::oneshot::channel();
    if unavailable {
        fake.next([Answer::Gated(second.clone(), "second")]);
    }
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let proxy = tokio::spawn(async move {
        let (up, mut down) = io::split(driver);
        let requests = bridge::frames(up);
        let replies = bridge::frames(stdout);
        tokio::pin!(requests, replies);
        let mut retried = false;
        let mut held = None;
        let mut changed = false;
        let mut snapshot = None;
        let mut empty = false;
        let mut reads = 0;
        let mut ready = Some(ready);
        let mut first = None;
        let mut queries = vec![];
        let mut snapshots = vec![];
        let mut last_reply: Option<Vec<u8>> = None;
        loop {
            tokio::select! {
                ok=&mut confirmed_rx,if last_reply.is_some()=>{
                    ok?;
                    bridge::write(&mut down,&last_reply.take().unwrap()).await?;
                }
                req=requests.next()=>{
                    let Some(bytes)=req.transpose()? else {break};
                    let rpc:Value=serde_json::from_slice(&bytes)?;
                    if rpc["method"]=="session.queue.pendingItems" {reads+=1;}
                    if overlap && rpc["method"]=="session.queue.pendingItems" {
                        if reads==1 {
                            first=Some(rpc["id"].clone());
                            ready.take().unwrap().send(()).unwrap();
                        } else {
                            queries.push(rpc["id"].clone());
                            if reads==2 {
                                bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":first,"error":{"code":-32603,"message":"busy"}}))?).await?;
                                held=Some(bytes);
                            } else {
                                bridge::write(&mut stdin,&held.take().unwrap()).await?;
                                bridge::write(&mut stdin,&bytes).await?;
                            }
                        }
                        continue;
                    }
                    if rpc["method"]=="session.queue.pendingItems" && snapshot.is_none() {
                        if !retried || unavailable {
                            if retried { snapshot = rpc["id"].as_u64(); }
                            retried=true;
                            bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"busy"}}))?).await?;
                        } else {
                            snapshot=rpc["id"].as_u64();
                            held=Some(bytes);
                            gate.notify_one();
                        }
                        continue;
                    }
                    bridge::write(&mut stdin,&bytes).await?;
                }
                reply=replies.next()=>{
                    let Some(bytes)=reply.transpose()? else {break};
                    let rpc:Value=serde_json::from_slice(&bytes)?;
                    let event=&rpc["params"]["event"];
                    if overlap && queries.contains(&rpc["id"]) && rpc["result"]["items"].is_array() {
                        assert_eq!(rpc["id"],queries[snapshots.len()]);
                        snapshots.push(rpc["result"]["items"].clone());
                        if snapshots.len()==2 {
                            last_reply=Some(bytes);
                            continue;
                        }
                    }
                    if snapshot.is_some() && event["type"]=="session.model_change" && event["data"]["newModel"]==model {changed=true;}
                    if snapshot.is_some() && rpc["id"].as_u64()==snapshot {empty=rpc["result"]["items"]==json!([]);}
                    bridge::write(&mut down,&bytes).await?;
                    if changed && event["type"]=="session.idle" && let Some(query)=held.take(){
                        bridge::write(&mut stdin,&query).await?;
                    }
                }
            }
        }
        Ok::<_, anyhow::Error>((changed, empty, reads, snapshots))
    });
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    client.verify_protocol_version().await?;
    let s = session(&client, cwd.path(), true).await?;
    let mut rx = s.subscribe();
    s.send("first question").await?;
    fake.waiting.notified().await;
    let effort = |level| copilot_sdk::SetModelOptions::default().with_reasoning_effort(level);
    let chosen = s
        .switch_model(
            if overlap { "gpt-6.1-sol-fast" } else { model },
            unavailable.then(|| effort("medium")),
            None,
        )
        .await?;
    ensure!(chosen.deferred == Some(true));
    s.send("Second question").await?;
    if unavailable {
        ensure!(s.switch_model(DRAFT, None, None).await?.deferred == Some(true));
        s.send("third question").await?;
    }
    s.send("withdraw").await?;
    if overlap {
        s.send("withdraw again").await?;
        let rpc = s.rpc();
        let queue = rpc.queue();
        let second_remove = async {
            waiting.await?;
            let result = queue.remove_most_recent().await?;
            confirmed.send(()).unwrap();
            Ok::<_, anyhow::Error>(result)
        };
        let (a, b) = tokio::time::timeout(Duration::from_secs(7), async {
            tokio::join!(queue.remove_most_recent(), second_remove)
        })
        .await?;
        assert!(a?.removed && b?.removed);
        release.notify_one();
    } else {
        ensure!(s.rpc().queue().remove_most_recent().await?.removed);
    }
    if unavailable {
        ensure!(
            s.switch_model("gpt-6.1-sol-fast", Some(effort("high")), None)
                .await?
                .deferred
                == Some(true)
        );
        s.send("fourth question").await?;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(6), fake.waiting.notified()).await?;
        second.notify_one();
    }
    let mut error = None;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(6), rx.recv()).await??;
        if event.event_type == "session.error" {
            error = Some(event.data["message"].clone());
        }
        if event.event_type == "session.idle" {
            break;
        }
    }
    client.stop().await?;
    drop(client);
    relay.await??;
    let (changed, empty, reads, snapshots) = proxy.await??;
    if overlap {
        assert_eq!((reads, snapshots.len()), (3, 2));
        let item = chosen.queue_id.unwrap();
        for items in snapshots {
            assert_eq!(items[0]["id"], item);
        }
    } else {
        assert_eq!(
            (changed, empty, reads),
            (true, !unavailable, if unavailable { 3 } else { 2 })
        );
    }
    assert!(error.is_none(), "{error:?}");
    if model == "claude-test" {
        assert_eq!(*replay.native_messages.lock(), 1);
        assert_eq!(fake.log.lock().len(), 1);
    } else {
        let log = fake.log.lock();
        assert_eq!(log.len(), if unavailable { 4 } else { 2 });
        assert_eq!(log[1]["model"], model);
        if unavailable {
            assert!(log[1]["input"].to_string().contains("Second question"));
            assert_eq!(log[2]["model"], DRAFT);
            assert_eq!(log[3]["model"], FALLBACK);
            assert_eq!(log[1]["reasoning"]["effort"], "medium");
            assert_eq!(log[3]["service_tier"], "priority");
            assert_eq!(log[3]["reasoning"]["effort"], "high");
        }
        if overlap {
            assert_eq!(log[1]["service_tier"], "priority");
        } else {
            assert!(log[1].get("service_tier").is_none());
        }
    }
    assert!(replay.unexpected.lock().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "隔离 Runtime，暂停常驻恢复的预算回执并切回 Standard"]
async fn native_resume_order_replay() -> Result<()> {
    for hold_read in [false, true] {
        for accepted in [false, true] {
            resume_during_selection(accepted, hold_read).await?;
        }
    }
    Ok(())
}

async fn resume_during_selection(accepted: bool, hold_read: bool) -> Result<()> {
    use futures::StreamExt;
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(2)?;
    handler.models = Catalog(models_fixture()?.into());
    let limits = handler
        .models
        .find(REPAIR)?
        .profile(if accepted && hold_read { "max" } else { "auto" }, "auto")?
        .prompt();
    let dir = cwd.path().join("picker");
    handler.picker = Arc::new(picker::Picker::persistent(dir.clone()));
    let picker = handler.picker.clone();
    let replay = Arc::new(Replay::default());
    handler.forwarder = Some(replay.clone());
    let (pipe, driver) = duplex(65536);
    let (from_child, to_child) = io::split(pipe);
    let relay = tokio::spawn(bridge::run(input, output, from_child, to_child, handler));
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (release, mut released) = tokio::sync::oneshot::channel();
    let proxy = tokio::spawn(async move {
        let (up, mut down) = io::split(driver);
        let requests = bridge::frames(up);
        let replies = bridge::frames(stdout);
        tokio::pin!(requests, replies);
        let mut update = None;
        let mut held: Option<Vec<u8>> = None;
        let mut ready = Some(tx);
        let mut delayed = false;
        let mut writes = vec![];
        loop {
            tokio::select! {
                req=requests.next()=>{
                    let Some(bytes)=req.transpose()? else {break};
                    let rpc:Value=serde_json::from_slice(&bytes)?;
                    let capture=if hold_read {"session.model.getCurrent"}else{"session.options.update"};
                    if rpc["method"]==capture && rpc["id"].as_u64().is_some_and(|id|id>=1<<40) && ready.is_some() {
                        update=rpc["id"].as_u64();
                    }
                    if rpc["method"]=="session.options.update" && rpc["id"].as_u64().is_some_and(|id|id>=1<<40) {
                        writes.push(rpc["params"]["inference"]["capabilities"]["limits"]["max_prompt_tokens"].clone());
                    }
                    if hold_read && held.is_some() && rpc["method"]=="session.model.switchTo" {
                        assert_eq!(rpc["params"]["contextTier"],"long_context");
                        if accepted { bridge::write(&mut stdin,&bytes).await?; }
                        bridge::write(&mut down,&held.take().unwrap()).await?;
                        if accepted {delayed=true;} else {
                            bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"fixture switch rejected"}}))?).await?;
                        }
                        continue;
                    }
                    if !accepted && held.is_some() && rpc["method"]=="session.model.switchTo" {
                        bridge::write(&mut down,&serde_json::to_vec(&json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"fixture switch rejected"}}))?).await?;
                        continue;
                    }
                    bridge::write(&mut stdin,&bytes).await?;
                }
                _=tokio::time::sleep(Duration::from_millis(75)),if delayed=>delayed=false,
                reply=replies.next(),if !delayed=>{
                    let Some(bytes)=reply.transpose()? else {break};
                    let rpc:Value=serde_json::from_slice(&bytes)?;
                    if update.is_some() && rpc["id"].as_u64()==update {
                        if hold_read {assert_eq!(rpc["result"]["modelId"],REPAIR);}
                        else {assert_eq!(rpc["result"]["success"],true);}
                        held=Some(bytes);
                        update=None;
                        ready.take().unwrap().send(()).unwrap();
                    } else {bridge::write(&mut down,&bytes).await?;}
                }
                r=&mut released,if held.is_some() && !hold_read=>{
                    r?;
                    bridge::write(&mut down,&held.take().unwrap()).await?;
                }
            }
        }
        Ok::<_, anyhow::Error>(writes)
    });
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    client.verify_protocol_version().await?;
    let s = ordinary_session(&client, cwd.path()).await?;
    s.set_model("gpt-6.3-astra-fast", None).await?;
    let id = s.id().clone();
    let file = dir.join(crate::wire::digest(id.as_str()));
    assert!(file.exists());
    let resume = client.resume_session(
        ResumeSessionOptions::new(id.clone())
            .with_working_directory(cwd.path())
            .with_enable_config_discovery(false)
            .with_permissions(|p| {
                p.with_on_request(Arc::new(crate::permission::Terminal::default()))
            })
            .with_github(|g| g.with_telemetry_enabled(false)),
    );
    let change = async {
        rx.await?;
        let other = ordinary_session(&client, cwd.path()).await?;
        assert_ne!(other.id(), &id);
        let options = hold_read.then(|| {
            copilot_sdk::SetModelOptions::default()
                .with_context_tier(copilot_sdk::session_events::ContextTier::LongContext)
        });
        let applied = s.switch_model(REPAIR, options, None).await;
        if accepted {
            assert!(matches!(
                applied?.status.as_deref(),
                Some("applied" | "unchanged")
            ));
        } else {
            assert_eq!(applied.unwrap_err().rpc_code(), Some(-32603));
        }
        assert_eq!(file.exists(), !accepted);
        assert_eq!(picker.current(id.as_str()).unwrap().fast(), !accepted);
        if !hold_read {
            release.send(()).unwrap();
        }
        Ok::<_, anyhow::Error>(())
    };
    let (resumed, switched) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(resume, change)
    })
    .await?;
    switched?;
    let resumed = resumed?;
    let current = resumed.rpc().model().get_current().await?;
    resumed
        .send_and_wait(
            MessageOptions::new("after overlap").with_wait_timeout(Duration::from_secs(8)),
        )
        .await?;
    assert_eq!(
        current.model_id.as_deref(),
        Some(if accepted {
            REPAIR
        } else {
            "gpt-6.3-astra-fast"
        })
    );
    assert_eq!(file.exists(), !accepted);
    assert_eq!(fake.log.lock()[0]["service_tier"] == "priority", !accepted);
    let budget = resumed
        .rpc()
        .metadata()
        .get_context_attribution()
        .await?
        .context_attribution
        .context("缺少实际预算")?
        .prompt_token_limit;
    client.stop().await?;
    drop(client);
    relay.await??;
    let writes = proxy.await??;
    assert_eq!(
        budget,
        i64::from(limits),
        "accepted={accepted} heldRead={hold_read} writes={writes:?} context={:?}",
        current.context_tier
    );
    if hold_read && accepted {
        assert!(writes.is_empty(), "迟到的恢复写入：{writes:?}");
        assert_eq!(
            current.context_tier,
            Some(copilot_sdk::session_events::ContextTier::LongContext)
        );
    } else if hold_read {
        assert_eq!(writes, [json!(limits)]);
    }
    assert!(replay.unexpected.lock().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "本机隔离 Runtime 核验队列移动、选择策略和默认 Auto 复位"]
async fn native_selection_replay() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(21)?;
    let mut models = models_fixture()?;
    models[2].efforts = vec!["low".into(), "high".into()];
    handler.models = Catalog(models.into());
    let picker = handler.picker.clone();
    let replay = Arc::new(Replay {
        selection_policy: true,
        ..Default::default()
    });
    handler.forwarder = Some(replay.clone());
    let relay = tokio::spawn(bridge::run(
        input,
        output,
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        handler,
    ));
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    client.verify_protocol_version().await?;
    let s = ordinary_session(&client, cwd.path()).await?;
    let listed = s.rpc().model().list().await?;
    let row = listed.list.iter().find(|r| r["id"] == REPAIR).unwrap();
    assert_eq!(
        row["capabilities"]["supports"]["reasoning_effort"],
        json!(["low", "high"])
    );
    let policy = s.rpc().model().get_selection_policy().await?;
    let entry = policy
        .models
        .iter()
        .find(|r| r.model_id == REPAIR)
        .context("缺少型号策略")?;
    assert_eq!(entry.reasoning_efforts, ["low", "high"]);
    assert_eq!(entry.default_reasoning_effort.as_deref(), Some("low"));
    assert_eq!(entry.default_context_tier.as_deref(), Some("default"));
    s.rpc()
        .model()
        .set_reasoning_effort(copilot_sdk::rpc::ModelSetReasoningEffortRequest {
            reasoning_effort: entry.reasoning_efforts[0].clone(),
        })
        .await?;
    s.send_and_wait(MessageOptions::new("policy test").with_wait_timeout(Duration::from_secs(8)))
        .await?;
    assert_eq!(fake.log.lock()[0]["reasoning"]["effort"], "low");
    for case in ["valid", "ended"] {
        fake.next([Answer::Frames(compact_progress(case).0)]);
        let final_message = s
            .send_and_wait(
                MessageOptions::new("verified final").with_wait_timeout(Duration::from_secs(10)),
            )
            .await?
            .context("缺少终答")?;
        assert_eq!(final_message.data["content"], "answer");
    }
    for (method, fail) in [
        ("direct", true),
        ("direct", false),
        ("reset", true),
        ("reset", false),
        ("pending", true),
        ("pending", false),
    ] {
        let s = create(&client, cwd.path(), false, true).await?;
        send_turn(&s, "budget high").await?;
        let mut rx = s.subscribe();
        if method == "reset" {
            let result = s
                .switch_model(
                    "auto",
                    Some(copilot_sdk::SetModelOptions::default().with_reset_auto_tier()),
                    None,
                )
                .await?;
            assert!(matches!(
                result.status.as_deref(),
                Some("applied" | "unchanged")
            ));
            assert_eq!(
                result
                    .model_state
                    .unwrap()
                    .auto_tier
                    .as_ref()
                    .map(AutoTier::as_str),
                Some("hydrafusion")
            );
        } else {
            let ack = s.set_auto_tier(None).await?;
            assert_eq!(ack.effective_fusion_tier.as_deref(), Some("high"));
            if method == "pending" {
                let same = s.switch_model("auto", None, None).await?;
                assert!(matches!(
                    same.status.as_deref(),
                    Some("applied" | "unchanged")
                ));
                assert_eq!(
                    same.model_state
                        .unwrap()
                        .auto_tier
                        .as_ref()
                        .map(AutoTier::as_str),
                    Some("hydrafusion")
                );
            }
        }
        assert!(picker.current(s.id().as_str()).is_some_and(|c| c.fast()));
        let offset = fake.log.lock().len();
        s.send_and_wait(
            MessageOptions::new(if fail {
                "budget fail activation"
            } else {
                "budget reset"
            })
            .with_wait_timeout(Duration::from_secs(10)),
        )
        .await?;
        let mut confirmed = false;
        loop {
            let e = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await??;
            if e.event_type == "session.model_change" {
                if method == "pending" && e.data.get("autoTier").is_none() {
                    assert_eq!(e.data["newModel"], "hydra-gpt-fusion-fast");
                    continue;
                }
                assert!(!fail && e.data["newModel"] == "auto");
                assert_eq!(e.data.get("autoTier"), Some(&Value::Null));
                confirmed = true;
            } else if e.event_type == "session.auto_tier_switch_failed" {
                assert!(fail && e.data["effectiveAutoTier"] == "hydrafusion");
                confirmed = true;
            }
            if e.event_type == "session.idle" {
                break;
            }
        }
        let after = s.rpc().model().get_current().await?;
        assert!(confirmed);
        assert_eq!(after.auto_tier.is_some(), fail);
        assert_eq!(
            picker.current(s.id().as_str()).is_some_and(|c| c.fast()),
            fail
        );
        let log = fake.log.lock();
        assert_eq!(log.len(), offset + 1);
        assert_eq!(log[offset]["service_tier"] == "priority", fail);
    }
    for target in ["standard", "message", "missing"] {
        let s = ordinary_session(&client, cwd.path()).await?;
        let mut rx = s.subscribe();
        let offset = fake.log.lock().len();
        let gate = Arc::new(tokio::sync::Notify::new());
        fake.next([Answer::Gated(gate.clone(), "before")]);
        s.send("before").await?;
        tokio::time::timeout(Duration::from_secs(5), fake.waiting.notified()).await?;
        s.send("message after move").await?;
        let a = s
            .switch_model("gpt-6.1-sol-fast", None, None)
            .await?
            .queue_id
            .unwrap();
        let b = s.switch_model(DRAFT, None, None).await?.queue_id.unwrap();
        let last = s
            .switch_model(FALLBACK, None, None)
            .await?
            .queue_id
            .unwrap();
        let queue = s.rpc().queue();
        let before = queue.pending_items().await?.items;
        assert_eq!(before.len(), 4);
        assert_eq!(before[1].id, a);
        assert_eq!(before[2].id, b);
        assert_eq!(before[3].id, last);
        let (id, to_position) = match target {
            "standard" => (last.clone(), 0),
            "message" => (before[0].id.clone(), 1),
            _ => ("missing".to_owned(), 0),
        };
        let moved = queue
            .move_item(copilot_sdk::rpc::QueueMoveItemRequest { id, to_position })
            .await;
        let after = queue.pending_items().await?.items;
        if target == "missing" {
            assert!(moved.is_err());
        } else {
            assert!(moved?.changed);
        }
        let order = match target {
            "standard" => [3, 0, 1, 2],
            "message" => [1, 0, 2, 3],
            _ => [0, 1, 2, 3],
        };
        assert_eq!(
            after.iter().map(|row| &row.id).collect::<Vec<_>>(),
            order.map(|i| &before[i].id)
        );
        gate.notify_one();
        loop {
            let e = tokio::time::timeout(Duration::from_secs(8), rx.recv()).await??;
            ensure!(e.event_type != "session.error", "队列移动后发送失败");
            if e.event_type == "session.idle" {
                break;
            }
        }
        let log = fake.log.lock();
        assert_eq!(log.len(), offset + 2);
        assert_eq!(
            log[offset + 1]["model"],
            if target == "missing" {
                REPAIR
            } else {
                FALLBACK
            }
        );
        assert_eq!(
            log[offset + 1]["service_tier"] == "priority",
            target == "message"
        );
        assert!(!picker.current(s.id().as_str()).unwrap().fast());
    }
    client.stop().await?;
    drop(client);
    relay.await??;
    assert!(replay.unexpected.lock().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "本机 Runtime，隔离模拟 Auto 档位切换和推理"]
async fn native_auto_tier_replay() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(18)?;
    handler.models = Catalog(models_fixture()?.into());
    let dir = cwd.path().join("tier-picker");
    handler.picker = Arc::new(picker::Picker::persistent(dir.clone()));
    let picker = handler.picker.clone();
    let replay = Arc::new(Replay::default());
    handler.forwarder = Some(replay.clone());
    let relay = tokio::spawn(bridge::run(
        input,
        output,
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        handler,
    ));
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    client.verify_protocol_version().await?;
    for (fail, supersede) in [(true, false), (false, false), (true, true), (false, true)] {
        let s = create(&client, cwd.path(), false, true).await?;
        send_turn(&s, "budget high").await?;
        s.rpc().model().list().await?;
        if supersede {
            let max = s.set_fusion_tier(FusionTier::Max).await?;
            assert_eq!(max.pending_fusion_tier.as_deref(), Some("max"));
            assert_eq!(
                s.rpc()
                    .model()
                    .get_current()
                    .await?
                    .reasoning_effort
                    .as_deref(),
                Some("max")
            );
        }
        let ack = s.set_fusion_tier(FusionTier::Standard).await?;
        assert_eq!(ack.pending_auto_tier, Some(AutoTier::Balance));
        if supersede {
            assert_eq!(ack.effective_fusion_tier.as_deref(), Some("high"));
            assert_eq!(
                ack.superseded_auto_tier.as_ref().map(AutoTier::as_str),
                Some("hydrafusion-max")
            );
            let now = s.rpc().model().get_current().await?;
            assert_eq!(now.reasoning_effort.as_deref(), Some("high"), "{ack:?}");
        }
        let id = s.id().clone();
        let file = dir.join(crate::wire::digest(id.as_str()));
        assert!(file.exists());
        let resident = client
            .resume_session(
                ResumeSessionOptions::new(id.clone())
                    .with_working_directory(cwd.path())
                    .with_enable_config_discovery(false)
                    .with_permissions(|p| {
                        p.with_on_request(Arc::new(crate::permission::Terminal::default()))
                    })
                    .with_github(|g| g.with_telemetry_enabled(false)),
            )
            .await?;
        let current = resident.rpc().model().get_current().await?;
        assert_eq!(
            current.auto_tier.as_ref().map(AutoTier::as_str),
            Some("hydrafusion")
        );
        assert_eq!(current.pending_auto_tier, Some(AutoTier::Balance));
        assert!(
            file.exists()
                && picker
                    .current(id.as_str())
                    .is_some_and(|c| c.fast() && c.tier() == Some("high"))
        );
        let start = fake.log.lock().len();
        resident
            .send_and_wait(
                MessageOptions::new(if fail {
                    "budget fail activation"
                } else {
                    "budget switch"
                })
                .with_wait_timeout(Duration::from_secs(8)),
            )
            .await?;
        let after = resident.rpc().model().get_current().await?;
        assert_eq!(
            after.auto_tier.as_ref().map(AutoTier::as_str),
            Some(if fail { "hydrafusion" } else { "balance" })
        );
        assert_eq!(picker.current(id.as_str()).is_some_and(|c| c.fast()), fail);
        assert_eq!(file.exists(), fail);
        let log = fake.log.lock();
        assert_eq!(log.len(), start + 1);
        assert_eq!(log[start]["service_tier"] == "priority", fail);
    }
    for tier in [
        Some(AutoTier::Balance),
        None,
        Some(AutoTier::Intelligence),
        Some(AutoTier::Efficiency),
    ] {
        let standard = tier.is_some();
        let s = create(&client, cwd.path(), false, true).await?;
        send_turn(&s, "budget high").await?;
        s.rpc().model().list().await?;
        let mut rx = s.subscribe();
        let result = if tier == Some(AutoTier::Balance) {
            s.set_fusion_tier(FusionTier::Standard).await?
        } else if standard {
            s.set_auto_tier(tier.clone()).await?
        } else {
            assert_eq!(
                s.set_fusion_tier(FusionTier::Max)
                    .await?
                    .pending_fusion_tier
                    .as_deref(),
                Some("max")
            );
            s.set_auto_tier(Some(AutoTier::Custom("hydrafusion".into())))
                .await?
        };
        assert_eq!(result.effective_fusion_tier.as_deref(), Some("high"));
        if standard {
            assert_eq!(result.pending_auto_tier, tier);
        } else {
            assert!(result.pending_auto_tier.is_none());
            assert_eq!(
                result.superseded_auto_tier.as_ref().map(AutoTier::as_str),
                Some("hydrafusion-max")
            );
        }
        let before = s.rpc().model().get_current().await?;
        assert_eq!(before.model_id.as_deref(), Some("hydra-gpt-fusion-fast"));
        assert_eq!(before.reasoning_effort.as_deref(), Some("high"));
        let calls = fake.log.lock().len();
        let routes = replay.routes.lock().len();
        s.send_and_wait(
            MessageOptions::new("budget switch").with_wait_timeout(Duration::from_secs(8)),
        )
        .await?;
        let mut changed = false;
        loop {
            let e = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await??;
            if e.event_type == "session.model_change" {
                assert_eq!(e.data["newModel"], "auto");
                assert_eq!(e.data["autoTier"], tier.as_ref().unwrap().as_str());
                changed = true;
            }
            if e.event_type == "session.idle" {
                break;
            }
        }
        assert_eq!(changed, standard);
        let state = s.rpc().model().get_current().await?;
        let log = fake.log.lock();
        assert_eq!(log.len(), calls + 1);
        if standard {
            assert_eq!(state.model_id.as_deref(), Some("auto"));
            assert_eq!(state.auto_tier, tier);
            assert_eq!(log[calls]["model"], FALLBACK);
            assert!(log[calls]["service_tier"].is_null());
            assert_eq!(replay.routes.lock().len(), routes);
        } else {
            assert_eq!(replay.routes.lock()[routes]["fusion_mode"], "hydrafusion");
            assert_eq!(log[calls]["service_tier"], "priority");
        }
    }
    client.stop().await?;
    drop(client);
    relay.await??;
    assert!(replay.unexpected.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn fusion_catalog_proxy_is_opt_in_and_scoped_before_session_creation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut handler, fake) = fixture(1)?;
    handler.fusion_proxy = Some(fusion_proxy::FusionProxy::new(root.path().to_owned()));
    handler.forwarder = Some(Arc::new(Replay::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let proxy = format!("http://{}", listener.local_addr()?);
    let fetch = async |url: &str| {
        let (req, ctx) = http_handler_inputs("catalog", "GET", url, http::HeaderMap::new(), b"");
        handler.send_request(req, &ctx).await
    };
    for include_catalog in [false, true, false] {
        configure_fusion_proxy(
            root.path(),
            Some(FusionProxyCommand::Set {
                url: proxy.clone(),
                include_catalog,
            }),
        )?;
        for path in ["meta", "models?version=1"] {
            let url = format!("https://api.githubcopilot.com/{path}");
            if !include_catalog {
                assert_eq!(fetch(&url).await?.status, 200);
                continue;
            }
            let refuse = async {
                let (mut socket, _) = listener.accept().await?;
                let mut line = [0; b"CONNECT api.githubcopilot.com:443 HTTP/1.1\r\n".len()];
                socket.read_exact(&mut line).await?;
                assert_eq!(&line, b"CONNECT api.githubcopilot.com:443 HTTP/1.1\r\n");
                socket.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await?;
                Ok::<_, anyhow::Error>(())
            };
            let (res, peer) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(fetch(&url), refuse)
            })
            .await?;
            peer?;
            assert_eq!(res?.status, 502, "目录连接失败不能回退到 SDK");
        }
        assert_eq!(fetch("https://api.github.com/meta").await?.status, 200);
    }
    assert!(fake.log.lock().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "需要已校验的本机 Runtime；账号、GitHub 路由和模型均为离线模拟"]
async fn native_fusion_replay() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let (_server, mut child) = offline_runtime(&cwd).await?;
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(76)?;
    handler.models = Catalog(models_fixture()?.into());
    handler.fusion_proxy = Some(fusion_proxy::FusionProxy::new(cwd.path().to_owned()));
    handler.identity_path = Some(identity::path(cwd.path()));
    handler.picker = Arc::new(picker::Picker::persistent(cwd.path().join("picker")));
    let replay = Arc::new(Replay::default());
    handler.forwarder = Some(replay.clone());
    let relay = tokio::spawn(bridge::run(
        input,
        output,
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        handler,
    ));
    let (reader, writer) = io::split(host);
    let client = Client::from_streams(ClientMode::CodingAgent, reader, writer, cwd.path().into())?;
    let test = async {
        client.verify_protocol_version().await?;
        let blocked = session(&client, cwd.path(), true).await?;
        storage::atomic(&cwd.path().join("vscode/fusion-proxy.json"), b"{")?;
        let error = send_turn(&blocked, "invalid proxy config")
            .await
            .unwrap_err();
        ensure!(error.to_string().contains("Fusion 分流配置无效"), "{error}");
        assert!(replay.routes.lock().is_empty() && fake.log.lock().is_empty());
        configure_fusion_proxy(cwd.path(), Some(FusionProxyCommand::Off))?;
        configure_identity(cwd.path(), Some(IdentityCommand::Full))?;
        let high = session(&client, cwd.path(), false).await?;
        fake.next([
            Answer::Text("draft-one"),
            Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
            Answer::Text("draft-two"),
            Answer::Text(r#"{"score":1,"rationale":"Missing reversed bounds."}"#),
            Answer::Text("fixed-two"),
            Answer::Text("single-max"),
        ]);
        let (first, done) = send_turn(&high, TASK).await?;
        ensure!(
            first == "draft-one" && done["finalSourceModel"] == DRAFT && done["requestCount"] == 2
        );
        let (second, done) = send_turn(&high, "Recheck the bounds.").await?;
        ensure!(
            second == "fixed-two"
                && done["finalSourceModel"] == REPAIR
                && done["requestCount"] == 3
        );
        let denied = send_turn(&high, "malformed").await.unwrap_err();
        ensure!(
            denied.to_string().contains("方案步骤为空"),
            "错误与拒绝原因不符：{denied}"
        );
        let max = session(&client, cwd.path(), true).await?;
        let (answer, done) = send_turn(&max, "unused Claude fallback").await?;
        ensure!(answer == "single-max" && done["pattern"] == "single" && done["requestCount"] == 1);
        {
            let log = fake.log.lock();
            assert_eq!(
                log.iter()
                    .map(|r| r["model"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                [DRAFT, JUDGE, DRAFT, JUDGE, REPAIR, REPAIR]
            );
            for (call, role) in log
                .iter()
                .zip(["primary", "judge", "primary", "judge", "repair", "single"])
            {
                assert_identity(call, if role == "single" { "Max" } else { "High" }, role);
            }
            assert_eq!(log[0]["reasoning"]["effort"], "medium");
            assert_eq!(log[1]["reasoning"]["effort"], "high");
            assert_ne!(log[0]["prompt_cache_key"], log[1]["prompt_cache_key"]);
            assert!(log[2]["input"].to_string().contains("draft-one"));
            assert!(log[4]["input"].to_string().contains("draft-two"));
            let routes = replay.routes.lock();
            assert_eq!(routes.len(), 4);
            assert_eq!(
                routes[0],
                json!({"prompt":TASK,"fusion_mode":"hydrafusion","plan_version":"2"})
            );
            assert_eq!(routes[1]["prompt"], "Recheck the bounds.");
            assert_eq!(routes[3]["fusion_mode"], "hydrafusion-max");
            assert_eq!(routes[3]["prompt"], "unused Claude fallback");
        }
        speed_round_trip(&client, cwd.path(), &fake, &replay).await?;
        compact_on_switch(&client, cwd.path(), &fake).await?;
        review_with_tools(&client, cwd.path(), &fake, &replay).await?;
        steer_during_review(&client, cwd.path(), &fake, &replay).await?;
        outside_plan_fallback(&max, &fake, &replay).await?;
        parallel_subagents(&max, &fake).await?;
        failed_subagent(&max, &fake).await?;
        let cascade = session(&client, cwd.path(), false).await?;
        repair_after_subagent(&cascade, &fake).await?;
        for (max, switch) in [
            (true, None),
            (true, Some(FALLBACK)),
            (false, None),
            (true, Some("claude-test")),
        ] {
            queued_after_fusion(&client, cwd.path(), &fake, &replay, max, switch).await?;
        }
        assert_eq!(*replay.native_messages.lock(), 1);
        for mode in [Removal::None, Removal::Unknown, Removal::Second] {
            queued_model_changes(&client, cwd.path(), &fake, mode).await?;
        }
        for mode in [
            Interruption::Abort,
            Interruption::Default,
            Interruption::Preserve,
        ] {
            pending_speed_change(&client, cwd.path(), &fake, mode).await?;
        }
        direct_fusion_tier(&client, cwd.path(), &fake, &replay).await?;
        for remove_model in [false, true] {
            remove_recent_speed(&client, cwd.path(), &fake, remove_model).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(100), test).await;
    eprintln!(
        "模拟路由 {}，模拟推理 {}，模拟原生非 GPT {}，其他 {:?}",
        replay.routes.lock().len(),
        fake.log.lock().len(),
        replay.native_messages.lock(),
        replay.unexpected.lock()
    );
    client.stop().await?;
    drop(client);
    tokio::time::timeout(Duration::from_secs(10), relay).await???;
    assert!(
        replay.unexpected.lock().is_empty(),
        "{:?}",
        replay.unexpected.lock()
    );
    result?
}

async fn direct_fusion_tier(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    replay: &Replay,
) -> Result<()> {
    let first = create(client, cwd, false, true).await?;
    send_turn(&first, "budget high").await?;
    let id = first.id().clone();
    first.disconnect().await?;
    let session = client
        .resume_session(
            ResumeSessionOptions::new(id)
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_permissions(|p| {
                    p.with_on_request(Arc::new(crate::permission::Terminal::default()))
                })
                .with_github(|g| g.with_telemetry_enabled(false)),
        )
        .await?;
    session.rpc().model().list().await?;
    let before = session.rpc().model().get_current().await?;
    ensure!(
        before.reasoning_effort.as_deref() == Some("high"),
        "原档位不符: {:?}",
        before.reasoning_effort
    );
    let result = session.set_fusion_tier(FusionTier::Max).await?;
    assert_eq!(result.pending_fusion_tier.as_deref(), Some("max"));
    assert_eq!(result.effective_fusion_tier.as_deref(), Some("high"));
    let calls = fake.log.lock().len();
    let routes = replay.routes.lock().len();
    let (_, done) = send_turn(&session, "budget max").await?;
    ensure!(done["requestCount"] == 1 && replay.routes.lock().len() == routes + 1);
    ensure!(replay.routes.lock()[routes]["fusion_mode"] == "hydrafusion-max");
    ensure!(fake.log.lock().len() == calls + 1);
    assert_eq!(fake.log.lock()[calls]["service_tier"], "priority");
    Ok(())
}

async fn remove_recent_speed(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    remove_model: bool,
) -> Result<()> {
    let session = ordinary_session(client, cwd).await?;
    let mut rx = session.subscribe();
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.next([Answer::Gated(gate.clone(), "before")]);
    session.send("gate").await?;
    fake.waiting.notified().await;
    ensure!(!session.rpc().queue().remove_most_recent().await?.removed);
    let fast = session.switch_model("gpt-6.1-sol-fast", None, None).await?;
    let item = fast.queue_id.context("缺少 Fast 排队标识")?;
    if !remove_model {
        session.send("withdraw me").await?;
    }
    let before = session.rpc().queue().pending_items().await?;
    ensure!(before.items.iter().any(|i| i.id == item));
    ensure!(session.rpc().queue().remove_most_recent().await?.removed);
    let after = session.rpc().queue().pending_items().await?;
    ensure!(
        after.items.len() + 1 == before.items.len()
            && after.items.iter().any(|i| i.id == item) != remove_model
    );
    if remove_model {
        ensure!(session.switch_model(FALLBACK, None, None).await?.deferred == Some(true));
    }
    session.send("after remove").await?;
    gate.notify_one();
    loop {
        let e = rx.recv().await?;
        if e.event_type == "session.error" {
            anyhow::bail!("{}", e.data["message"])
        }
        if e.event_type == "session.idle" {
            break;
        }
    }
    let log = fake.log.lock();
    let last = log.last().unwrap();
    ensure!(last["model"] == FALLBACK && last["input"].to_string().contains("after remove"));
    ensure!(
        (last["service_tier"] == "priority") != remove_model,
        "服务档位不符：{}",
        last["service_tier"]
    );
    Ok(())
}

enum Interruption {
    Abort,
    Default,
    Preserve,
}

async fn ordinary_session(client: &Client, cwd: &Path) -> Result<copilot_sdk::session::Session> {
    Ok(client
        .create_session(
            CreateSessionOptions::default()
                .with_model(REPAIR)
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_state(|s| s.with_enable_cross_session_store(false))
                .with_github(|g| {
                    g.with_telemetry_enabled(false).with_capi(
                        CapiSessionOptions::new().with_enable_web_socket_responses(false),
                    )
                }),
        )
        .await?)
}

async fn pending_speed_change(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    mode: Interruption,
) -> Result<()> {
    use copilot_sdk::{SetModelOptions, rpc::InterruptMainTurnRequest};
    let session = ordinary_session(client, cwd).await?;
    let mut rx = session.subscribe();
    fake.next([Answer::Slow]);
    session.send("block").await?;
    fake.waiting.notified().await;
    let preserve = matches!(mode, Interruption::Preserve);
    let high = || Some(SetModelOptions::default().with_reasoning_effort("high"));
    let switch = session
        .switch_model("gpt-6.1-sol-fast", high(), None)
        .await?;
    ensure!(switch.deferred == Some(true));
    let queued = session.rpc().queue().pending_items().await?;
    ensure!(
        queued
            .items
            .iter()
            .any(|i| Some(&i.id) == switch.queue_id.as_ref())
    );
    if matches!(mode, Interruption::Abort) {
        let result = session.rpc().abort(Default::default()).await?;
        ensure!(result.success);
    } else {
        let result = session
            .rpc()
            .interrupt_main_turn(InterruptMainTurnRequest {
                flush_queued: preserve.then_some(true),
            })
            .await?;
        ensure!(result.interrupted);
    }
    loop {
        let event = rx.recv().await?;
        if event.event_type == "session.idle" {
            break;
        }
    }
    let items = session.rpc().queue().pending_items().await?;
    ensure!(items.items.is_empty());
    if !preserve {
        let gate = Arc::new(tokio::sync::Notify::new());
        fake.next([Answer::Gated(gate.clone(), "second")]);
        session.send("block again").await?;
        fake.waiting.notified().await;
        let switch = session.switch_model(FALLBACK, high(), None).await?;
        ensure!(switch.deferred == Some(true));
        gate.notify_one();
    }
    session.send("final request").await?;
    loop {
        let event = rx.recv().await?;
        if event.event_type == "session.error" {
            anyhow::bail!("{}", event.data["message"])
        }
        if event.event_type == "session.idle"
            && fake
                .log
                .lock()
                .last()
                .is_some_and(|m| m["input"].to_string().contains("final request"))
        {
            break;
        }
    }
    let log = fake.log.lock();
    let last = log.last().unwrap();
    assert_eq!(last["model"], FALLBACK);
    assert_eq!(last["service_tier"] == "priority", preserve);
    Ok(())
}

enum Removal {
    None,
    Unknown,
    Second,
}

async fn queued_model_changes(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    removal: Removal,
) -> Result<()> {
    let session = session(client, cwd, true).await?;
    let mut rx = session.subscribe();
    let start = fake.log.lock().len();
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.next([Answer::Gated(gate.clone(), "before switch")]);
    session.send("before switch").await?;
    fake.waiting.notified().await;
    let a = session.switch_model("gpt-6.1-sol-fast", None, None).await?;
    assert_eq!(a.deferred, Some(true));
    session.send("request after A").await?;
    let b = session.switch_model(DRAFT, None, None).await?;
    assert_eq!(b.deferred, Some(true));
    let b_id = b.queue_id.context("missing B queue id")?;
    assert_ne!(a.queue_id.as_deref(), Some(b_id.as_str()));
    let cancel = matches!(removal, Removal::Second);
    if !matches!(removal, Removal::None) {
        let removed = session
            .rpc()
            .queue()
            .remove_at(copilot_sdk::rpc::QueueRemoveAtRequest {
                id: if cancel { b_id } else { "not-queued".into() },
            })
            .await;
        if cancel {
            assert!(removed?.removed);
        } else {
            assert!(removed.is_err());
        }
    }
    if !cancel {
        session.send("request after B").await?;
    }
    gate.notify_one();
    let mut changes = vec![];
    loop {
        let event = rx.recv().await?;
        match event.event_type.as_str() {
            "session.model_change" => changes.push(event.data["newModel"].clone()),
            "session.error" => anyhow::bail!(
                "队列 cancel={cancel} {changes:?} 失败：{}",
                event.data["message"]
            ),
            "session.idle" => break,
            _ => (),
        }
    }
    let log = fake.log.lock();
    assert_eq!(log.len() - start, if cancel { 2 } else { 3 });
    assert_eq!(changes.len(), if cancel { 1 } else { 2 });
    assert_eq!(changes[0], "gpt-6.1-sol-fast");
    assert_eq!(log[start + 1]["model"], FALLBACK);
    assert_eq!(log[start + 1]["service_tier"], "priority");
    assert!(
        log[start + 1]["input"]
            .to_string()
            .contains("request after A")
    );
    if !cancel {
        assert_eq!(changes[1], DRAFT);
        assert_eq!(log[start + 2]["model"], DRAFT);
        assert!(
            log[start + 2]["input"]
                .to_string()
                .contains("request after B")
        );
    }
    Ok(())
}

async fn queued_after_fusion(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    replay: &Replay,
    max: bool,
    switch: Option<&str>,
) -> Result<()> {
    let session = session(client, cwd, max).await?;
    let mut rx = session.subscribe();
    let routes = replay.routes.lock().len();
    let calls = fake.log.lock().len();
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.next([Answer::Gated(gate.clone(), "first")]);
    if !max {
        fake.next([
            Answer::Text("draft"),
            Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
        ]);
    }
    session.send("First question").await?;
    fake.waiting.notified().await;
    if let Some(model) = switch {
        let change = session.switch_model(model, None, None).await?;
        assert_eq!(change.deferred, Some(true));
    }
    session
        .send(MessageOptions::new("Second question").with_mode(copilot_sdk::DeliveryMode::Enqueue))
        .await?;
    if switch.is_none() {
        let interrupted = session
            .rpc()
            .interrupt_main_turn(serde_json::from_value(json!({"flushQueued":true}))?)
            .await?;
        assert!(interrupted.interrupted);
    } else {
        gate.notify_one();
    }
    let mut sequence = Vec::new();
    loop {
        let e = rx.recv().await?;
        match e.event_type.as_str() {
            "session.fusion_route_started" => sequence.push("route"),
            "assistant.fusion_phase_failed" if e.data["status"] == "cancelled" => {
                sequence.push("cancelled")
            }
            "session.fusion_completed" if e.data["outcome"] == "cancelled" => {
                sequence.push("cancelled")
            }
            "session.fusion_completed" if e.data["outcome"] == "completed" => {
                sequence.push("completed")
            }
            "session.model_change" if e.data["newModel"].as_str() == switch => {
                sequence.push("switch")
            }
            "assistant.message" if e.data["content"] == "native answer" => sequence.push("native"),
            "session.error" => anyhow::bail!("排队消息失败：{}", e.data["message"]),
            "session.fusion_route_failed" => anyhow::bail!("排队路由失败：{}", e.data["reason"]),
            "session.idle" => break,
            _ => (),
        }
    }
    if switch.is_none() {
        assert_eq!(sequence, ["route", "cancelled", "route", "completed"]);
    } else if switch == Some("claude-test") {
        assert_eq!(sequence, ["route", "completed", "switch", "native"]);
        assert_eq!(fake.log.lock().len(), calls + 1);
        assert_eq!(replay.routes.lock().len(), routes + 1);
        return Ok(());
    } else {
        assert_eq!(sequence, ["route", "completed", "switch"]);
    }
    assert_eq!(
        replay.routes.lock().len() - routes,
        if switch.is_none() { 2 } else { 1 }
    );
    let log = fake.log.lock();
    assert_eq!(log.len(), calls + if max { 2 } else { 3 });
    assert_eq!(
        log[calls + 1]["model"],
        switch.unwrap_or(if max { REPAIR } else { DRAFT })
    );
    assert!(
        log[calls + 1]["input"]
            .to_string()
            .contains("Second question")
    );
    Ok(())
}

fn assert_identity(call: &Value, tier: &str, role: &str) {
    let model = call["model"].as_str().unwrap();
    let instructions = call["instructions"].as_str().unwrap();
    assert_eq!(instructions.matches("<execution_identity>").count(), 1);
    assert!(instructions.ends_with(&format!(
        "<execution_identity>\n<model>{model}</model>\n<provider>OpenAI</provider>\n<orchestration>Copilot Fusion</orchestration>\n<tier>{tier}</tier>\n<role>{role}</role>\n</execution_identity>"
    )));
    assert!(!call["input"].to_string().contains("<execution_identity>"));
}

async fn parallel_subagents(session: &copilot_sdk::session::Session, fake: &Fake) -> Result<()> {
    let mut rx = session.subscribe();
    let start = fake.log.lock().len();
    fake.next([Answer::Tasks(5)]);
    fake.next((0..5).map(|_| Answer::Text("checked")));
    fake.next([Answer::Text("root-done")]);
    let reply = session
        .send_and_wait(MessageOptions::new("Delegate the check."))
        .await?
        .and_then(|event| event.typed_data::<AssistantMessageData>())
        .context("缺少主回答")?;
    assert_eq!(reply.content, "root-done");
    let mut active = std::collections::HashSet::new();
    let mut completed = 0;
    let mut done = None;
    loop {
        let event = rx.recv().await?;
        let data = event.data;
        match event.event_type.as_str() {
            "subagent.started" => {
                assert_eq!(data["model"], JUDGE);
                assert!(active.insert(event.agent_id.context("缺少子代理 ID")?));
            }
            "subagent.completed" => {
                assert!(active.remove(&event.agent_id.context("缺少子代理 ID")?));
                completed += 1;
            }
            "subagent.failed" | "session.error" => anyhow::bail!("并行回放失败：{data}"),
            "session.fusion_completed" => done = Some(data),
            "session.idle" if event.agent_id.is_none() => break,
            _ => (),
        }
    }
    assert!(active.is_empty() && completed == 5);
    let done = done.context("未收到主轮回执")?;
    assert_eq!(done["requestCount"], 7);
    assert_eq!(done["finalSourceModel"], REPAIR);
    let log = fake.log.lock();
    let calls = &log[start..];
    assert_eq!(calls.len(), 7);
    for call in &calls[1..6] {
        assert_identity(call, "Max", "subagent");
    }
    assert_identity(&calls[6], "Max", "single");
    assert_eq!(calls[0]["prompt_cache_key"], calls[6]["prompt_cache_key"]);
    assert_eq!(
        calls[..6]
            .iter()
            .map(|r| &r["prompt_cache_key"])
            .collect::<std::collections::HashSet<_>>()
            .len(),
        6
    );
    Ok(())
}

async fn failed_subagent(session: &copilot_sdk::session::Session, fake: &Fake) -> Result<()> {
    let mut rx = session.subscribe();
    fake.next([
        Answer::Tasks(1),
        Answer::Broken,
        Answer::Text("root-after-failure"),
    ]);
    let reply = session
        .send_and_wait(MessageOptions::new("Delegate and handle failure."))
        .await?;
    let mut failed = false;
    let mut requests = None;
    loop {
        let event = rx.recv().await?;
        match event.event_type.as_str() {
            "subagent.failed" => failed = true,
            "session.fusion_completed" => requests = event.data["requestCount"].as_u64(),
            "session.error" if event.agent_id.is_none() => {
                anyhow::bail!("主轮错误：{}，请求数 {requests:?}", event.data["message"])
            }
            "session.idle" if event.agent_id.is_none() => break,
            _ => (),
        }
    }
    assert!(failed);
    assert_eq!(requests, Some(2));
    assert_eq!(
        reply
            .and_then(|e| e.typed_data::<AssistantMessageData>())
            .unwrap()
            .content,
        "root-after-failure"
    );
    Ok(())
}

async fn repair_after_subagent(session: &copilot_sdk::session::Session, fake: &Fake) -> Result<()> {
    let mut rx = session.subscribe();
    fake.next([
        Answer::Tasks(1),
        Answer::Text("checked"),
        Answer::Broken,
        Answer::Text("repaired"),
    ]);
    let reply = session
        .send_and_wait(MessageOptions::new("Handle draft failure."))
        .await?;
    let mut requests = None;
    let mut phase_usage = None;
    loop {
        let event = rx.recv().await?;
        match event.event_type.as_str() {
            "assistant.fusion_phase_failed" => {
                phase_usage = event.data["usage"]["requestCount"].as_u64()
            }
            "session.fusion_completed" => requests = event.data["requestCount"].as_u64(),
            "session.error" | "subagent.failed" => anyhow::bail!(
                "修复失败：{}，阶段 {phase_usage:?} 总计 {requests:?}",
                event.data["message"]
            ),
            "session.idle" if event.agent_id.is_none() => break,
            _ => (),
        }
    }
    assert_eq!(phase_usage, Some(2));
    assert_eq!(requests, Some(3));
    assert_eq!(
        reply
            .and_then(|e| e.typed_data::<AssistantMessageData>())
            .unwrap()
            .content,
        "repaired"
    );
    Ok(())
}

async fn outside_plan_fallback(
    session: &copilot_sdk::session::Session,
    fake: &Fake,
    replay: &Replay,
) -> Result<()> {
    let start = fake.log.lock().len();
    let routes = replay.routes.lock().len();
    fake.next([Answer::Text("fallback-result")]);
    let mut rx = session.subscribe();
    let answer = session
        .send_and_wait(MessageOptions::new("unsupported"))
        .await?
        .and_then(|e| e.typed_data::<AssistantMessageData>())
        .context("缺少回退回答")?;
    assert_eq!(answer.content, "fallback-result");
    let mut fallback = Value::Null;
    let mut warning = None;
    loop {
        let event = rx.recv().await?;
        let data = event.data;
        match event.event_type.as_str() {
            "session.fusion_route_failed" => fallback = data["fallbackModel"].clone(),
            "session.warning" if data["warningType"] == "hook_output" => {
                warning = data["message"].as_str().map(str::to_owned)
            }
            "session.fusion_resolved" | "session.fusion_completed" | "session.error" => {
                anyhow::bail!("回退时意外收到 {}: {data}", event.event_type)
            }
            "session.idle" => break,
            _ => (),
        }
    }
    let warning = warning.context("缺少单模型提示")?;
    assert!(warning.contains("claude-test") && warning.contains("未执行 Fusion 审查"));
    assert!(warning.contains(fallback.as_str().context("缺少 Runtime 回退型号")?));
    assert_eq!(replay.routes.lock().len() - routes, 1);
    let log = fake.log.lock();
    assert_eq!(log.len() - start, 1);
    assert_eq!(log[start]["model"], fallback);
    assert_identity(&log[start], "Max", "fallback");
    Ok(())
}

async fn steer_during_review(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    replay: &Replay,
) -> Result<()> {
    let session = session(client, cwd, false).await?;
    let mut events = session.subscribe();
    let start = replay.routes.lock().len();
    fake.next([
        Answer::Text("draft-before-steering"),
        Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
        Answer::Text("draft-after-steering"),
        Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
    ]);
    session.send(TASK).await?;
    let mut steered = false;
    let mut completed = Vec::new();
    loop {
        let event = events.recv().await?;
        let data = event.data;
        match event.event_type.as_str() {
            "assistant.fusion_phase_started" if !steered && data["phaseKind"] == "judge" => {
                steered = true;
                session
                    .send(
                        MessageOptions::new("Also write release notes.")
                            .with_mode(copilot_sdk::DeliveryMode::Immediate),
                    )
                    .await?;
            }
            "session.fusion_completed" => completed.push(data["fusionId"].clone()),
            "session.fusion_route_failed" | "session.error" => anyhow::bail!("引导后失败：{data}"),
            "session.idle" => break,
            _ => (),
        }
    }
    assert_eq!(completed.len(), 2);
    assert_ne!(completed[0], completed[1]);
    let routes = replay.routes.lock();
    assert_eq!(routes.len() - start, 2);
    assert_eq!(routes[start + 1]["prompt"], "Also write release notes.");
    Ok(())
}

async fn review_with_tools(
    client: &Client,
    cwd: &Path,
    fake: &Fake,
    replay: &Replay,
) -> Result<()> {
    let mut permissions = crate::permission::Terminal::new(cwd.canonicalize()?, true);
    permissions.interactive = false;
    let session = client
        .create_session(
            CreateSessionOptions::default()
                .with_model("hydra-gpt-fusion")
                .with_inference(|i| i.with_reasoning_effort("high"))
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_tools(|t| t.with_available_tools(["view"]))
                .with_permissions(|p| p.with_on_request(Arc::new(permissions)))
                .with_github(|g| g.with_telemetry_enabled(false)),
        )
        .await?;
    let file = cwd.join("bounds.txt");
    std::fs::write(&file, "HYDRA_BOUNDS_EXAMPLE")?;
    let other = cwd.join("examples.txt");
    std::fs::write(&other, "HYDRA_NAN_EXAMPLE")?;
    let start = fake.log.lock().len();
    fake.next([
        Answer::Text("draft-with-image"),
        Answer::View(file.display().to_string()),
        Answer::View(other.display().to_string()),
        Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
    ]);
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let image = copilot_sdk::Attachment::Blob {
        data: png.into(),
        mime_type: "image/png".into(),
        display_name: Some("pixel.png".into()),
    };
    let (text, done) = send_message(
        &session,
        MessageOptions::new(TASK).with_attachments(vec![image]),
        None,
    )
    .await?;
    assert_eq!(text, "draft-with-image");
    assert_eq!(done["requestCount"], 4);
    assert!(
        !replay
            .routes
            .lock()
            .last()
            .unwrap()
            .to_string()
            .contains(png)
    );
    {
        let log = fake.log.lock();
        let sent = &log[start..];
        assert_eq!(sent.len(), 4);
        assert!(
            sent[0]["input"]
                .to_string()
                .contains(&format!("data:image/png;base64,{png}"))
        );
        assert!(sent[1..].iter().all(|req| req["model"] == JUDGE));
        assert!(
            sent[2]["input"]
                .to_string()
                .contains("HYDRA_BOUNDS_EXAMPLE")
        );
        assert!(sent[3]["input"].to_string().contains("HYDRA_NAN_EXAMPLE"));
    }
    let start = fake.log.lock().len();
    fake.next([
        Answer::Text("draft-before-break"),
        Answer::Broken,
        Answer::Text("repair-after-break"),
    ]);
    let (text, done) = send_message(
        &session,
        MessageOptions::new("Check the draft again."),
        Some("judge_call_failed"),
    )
    .await?;
    assert_eq!(text, "repair-after-break");
    assert_eq!(done["finalSourceModel"], REPAIR);
    assert_eq!(done["requestCount"], 2);
    fake.next([Answer::Broken, Answer::Text("repair-after-primary")]);
    let (text, done) = send_message(
        &session,
        MessageOptions::new("Check another example."),
        Some("primary_call_failed"),
    )
    .await?;
    assert_eq!(text, "repair-after-primary");
    assert_eq!(done["finalSourceModel"], DRAFT);
    assert_eq!(done["requestCount"], 1);
    let log = fake.log.lock();
    let sent = &log[start..];
    assert_eq!(
        sent.iter()
            .map(|v| v["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [DRAFT, JUDGE, REPAIR, DRAFT, DRAFT]
    );
    Ok(())
}

async fn compact_on_switch(client: &Client, cwd: &Path, fake: &Fake) -> Result<()> {
    let mut permissions = crate::permission::Terminal::new(cwd.canonicalize()?, false);
    permissions.interactive = false;
    let session = client
        .create_session(
            CreateSessionOptions::default()
                .with_model(REPAIR)
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_inference(|i| i.with_context_tier("long_context"))
                .with_tools(|t| t.with_available_tools(vec!["view".to_owned()]))
                .with_permissions(|p| p.with_on_request(Arc::new(permissions)))
                .with_github(|g| g.with_telemetry_enabled(false)),
        )
        .await?;
    let mut history = crate::history::History::default();
    for i in 0..18 {
        history.visible.push(crate::history::Exchange {
            id: uuid::Uuid::new_v4().to_string(),
            prompt: format!("Inspect synthetic example {i}."),
            answer: " sample marker".repeat(2000),
            source: "chatgpt".into(),
            model: REPAIR.into(),
            time: 0,
            incomplete: false,
            interrupted: false,
        });
    }
    session
        .rpc()
        .history()
        .import_conversation(serde_json::from_value(history.import())?)
        .await?;
    let summary = crate::wire::cache_key("isolated", session.id().as_ref(), "vscode/compaction");
    *fake.summaries.lock() = Some((summary.clone(), "HYDRA_COMPACTED_HISTORY"));
    fake.next([
        Answer::Text("after-switch"),
        Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
    ]);
    let start = fake.log.lock().len();
    let mut events = session.subscribe();
    session
        .set_model(
            "hydra-gpt-fusion-fast",
            Some(copilot_sdk::SetModelOptions::default().with_reasoning_effort("high")),
        )
        .await?;
    let (answer, done) = send_turn(&session, TASK).await?;
    assert_eq!(answer, "after-switch");
    assert_eq!(done["requestCount"], 2);
    loop {
        let event = events.recv().await?;
        let data = event.data;
        match event.event_type.as_str() {
            "session.compaction_complete" => {
                assert_eq!(data["trigger"], "model_switch");
                assert_eq!(data["success"], true);
                break;
            }
            "session.idle" => anyhow::bail!("未发生模型切换压缩"),
            _ => (),
        }
    }
    let log = fake.log.lock();
    let sent = &log[start..];
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["model"], REPAIR);
    assert_eq!(sent[1]["model"], DRAFT);
    assert_eq!(sent[2]["model"], JUDGE);
    assert_eq!(sent[0]["prompt_cache_key"], summary);
    assert_identity(&sent[0], "High", "compaction");
    assert_identity(&sent[1], "High", "primary");
    for field in [
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "service_tier",
    ] {
        assert!(sent[0].get(field).is_none(), "摘要不应包含 {field}");
    }
    assert!(
        sent[1]["input"]
            .to_string()
            .contains("HYDRA_COMPACTED_HISTORY")
    );
    assert!(
        sent[1]["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    assert_eq!(sent[1]["service_tier"], "priority");
    Ok(())
}

async fn speed_round_trip(client: &Client, cwd: &Path, fake: &Fake, replay: &Replay) -> Result<()> {
    configure_identity(cwd, Some(IdentityCommand::Model))?;
    let fast = "hydra-gpt-fusion-fast";
    let catalog = client.list_models().await?;
    let entry = catalog
        .iter()
        .find(|m| m.id == fast)
        .context("全局目录没有 Fusion 速度配对")?;
    assert_eq!(
        serde_json::to_value(entry)?["capabilities"]["supports"]["vision"],
        true
    );
    assert_eq!(
        entry.supported_reasoning_efforts.as_ref().unwrap(),
        &["high", "max"]
    );
    assert!(catalog.iter().any(|m| m.id == "gpt-6.3-astra-fast"));
    let mut permissions = crate::permission::Terminal::new(cwd.canonicalize()?, false);
    permissions.interactive = false;
    let permissions = Arc::new(permissions);
    let session = client
        .create_session(
            CreateSessionOptions::default()
                .with_model(fast)
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_inference(|i| i.with_reasoning_effort("high"))
                .with_tools(|t| t.with_available_tools(Vec::<String>::new()))
                .with_permissions(|p| p.with_on_request(permissions.clone()))
                .with_github(|g| g.with_telemetry_enabled(false)),
        )
        .await?;
    let sid = session.id().clone();
    let list = session.rpc().model().list().await?;
    assert!(
        list.list
            .iter()
            .any(|m| m["id"] == fast && m["capabilities"]["supports"]["vision"] == true)
    );
    let current = session.rpc().model().get_current().await?;
    assert_eq!(current.model_id.as_deref(), Some(fast));
    assert_eq!(current.reasoning_effort.as_deref(), Some("high"));
    fake.next([
        Answer::Text("speed-draft"),
        Answer::Text(r#"{"score":1,"rationale":"Check bounds."}"#),
        Answer::Text("speed-fixed"),
        Answer::Text("speed-max"),
        Answer::Text("standard-max"),
        Answer::Text("ordinary"),
        Answer::Text("quick"),
        Answer::Text("resumed"),
        Answer::Text("normal"),
    ]);
    let mut events = session.subscribe();
    let (text, _) = send_turn(&session, TASK).await?;
    assert_eq!(text, "speed-fixed");
    configure_identity(cwd, Some(IdentityCommand::Full))?;
    let mut warnings = Vec::new();
    loop {
        let event = events.recv().await?;
        match event.event_type.as_str() {
            "session.warning" if event.data["warningType"] == "hook_output" => {
                warnings.push(event.data["message"].clone())
            }
            "session.idle" => break,
            _ => (),
        }
    }
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("审查 gpt-6-luna 不支持 Fast")
    );
    let change = session
        .switch_model(
            fast,
            Some(copilot_sdk::SetModelOptions::default().with_reasoning_effort("max")),
            None,
        )
        .await?;
    eprintln!(
        "Fusion switch status={:?}, model={:?}",
        change.status, change.model_id
    );
    let (text, _) = send_turn(&session, "Compare the new version.").await?;
    assert_eq!(text, "speed-max");
    assert_eq!(replay.routes.lock()[5]["fusion_mode"], "hydrafusion-max");
    session.disconnect().await?;
    let session = client
        .resume_session(
            ResumeSessionOptions::new(sid.clone())
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_permissions(|p| p.with_on_request(permissions.clone()))
                .with_tools(|t| t.with_available_tools(Vec::<String>::new()))
                .with_github(|g| g.with_telemetry_enabled(false)),
        )
        .await?;
    let restored = session.rpc().model().get_current().await?;
    assert_eq!(restored.model_id.as_deref(), Some(fast));
    assert_eq!(restored.reasoning_effort.as_deref(), Some("max"));
    session.set_model("hydra-gpt-fusion", None).await?;
    let current = session.rpc().model().get_current().await?;
    assert_eq!(current.model_id.as_deref(), Some("hydra-gpt-fusion"));
    assert_eq!(current.reasoning_effort.as_deref(), Some("max"));
    let (text, _) = send_turn(&session, "Check the result.").await?;
    assert_eq!(text, "standard-max");
    assert_eq!(replay.routes.lock()[6]["fusion_mode"], "hydrafusion-max");
    session
        .set_model(
            REPAIR,
            Some(
                copilot_sdk::SetModelOptions::default()
                    .with_reasoning_effort("medium")
                    .with_context_tier(copilot_sdk::session_events::ContextTier::LongContext),
            ),
        )
        .await?;
    session
        .send_and_wait(MessageOptions::new("ordinary"))
        .await?;
    session.set_model("gpt-6.3-astra-fast", None).await?;
    let current = session.rpc().model().get_current().await?;
    assert_eq!(current.model_id.as_deref(), Some("gpt-6.3-astra-fast"));
    assert_eq!(current.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(
        current.context_tier,
        Some(copilot_sdk::session_events::ContextTier::LongContext)
    );
    session.send_and_wait(MessageOptions::new("quick")).await?;
    session.disconnect().await?;
    let resumed = client
        .resume_session(
            ResumeSessionOptions::new(sid)
                .with_working_directory(cwd)
                .with_enable_config_discovery(false)
                .with_permissions(|p| p.with_on_request(permissions))
                .with_github(|g| g.with_telemetry_enabled(false)),
        )
        .await?;
    let current = resumed.rpc().model().get_current().await?;
    assert_eq!(current.model_id.as_deref(), Some("gpt-6.3-astra-fast"));
    assert_eq!(
        current.context_tier,
        Some(copilot_sdk::session_events::ContextTier::LongContext)
    );
    resumed
        .send_and_wait(MessageOptions::new("resumed"))
        .await?;
    resumed.set_model(REPAIR, None).await?;
    let after = resumed.rpc().model().get_current().await?;
    assert_eq!(after.reasoning_effort, current.reasoning_effort);
    assert_eq!(after.context_tier, current.context_tier);
    resumed
        .send_and_wait(MessageOptions::new("back to standard"))
        .await?;
    let log = fake.log.lock();
    let sent = &log[6..];
    assert_eq!(sent.len(), 9);
    for call in sent[..3].iter().chain(&sent[5..]) {
        let model = call["model"].as_str().unwrap();
        assert!(call["instructions"].as_str().unwrap().ends_with(&format!(
            "<execution_identity>\n<model>{model}</model>\n</execution_identity>"
        )));
    }
    assert_identity(&sent[3], "Max", "single");
    assert_identity(&sent[4], "Max", "single");
    for (request, fast) in sent
        .iter()
        .zip([true, false, true, true, false, false, true, true, false])
    {
        assert_eq!(
            request.get("service_tier").and_then(Value::as_str),
            fast.then_some("priority")
        );
        assert!(!request["model"].as_str().unwrap().ends_with("-fast"));
    }
    assert_eq!(sent[0]["reasoning"]["effort"], "medium");
    assert_eq!(sent[1]["reasoning"]["effort"], "high");
    assert_eq!(sent[2]["reasoning"]["effort"], "medium");
    assert_eq!(sent[3]["reasoning"]["effort"], "high");
    assert!(sent[7]["input"].to_string().contains("speed-fixed"));
    assert!(
        sent[5..]
            .iter()
            .all(|r| r["reasoning"]["effort"] == "medium")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "需要先构建默认程序及 vscode setup；合成题会请求真实 GitHub 路由并使用 ChatGPT 订阅"]
async fn native_fusion_stdio_live() -> Result<()> {
    let mode = env::var("C3_NATIVE_TEST").unwrap_or_default();
    if !matches!(
        mode.as_str(),
        "fusion-stdio-live" | "fusion-stdio-max" | "fusion-stdio-catalog" | "fusion-stdio-fast"
    ) {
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
    tokio::time::timeout(Duration::from_secs(25), client.verify_protocol_version()).await??;
    let max = mode == "fusion-stdio-max";
    let fast = mode == "fusion-stdio-fast";
    let session = create(&client, cwd.path(), max, fast).await?;
    let test = async {
        let list = session.rpc().model().list().await?;
        let auto = serde_json::to_value(list.auto)?;
        let tiers = auto["tiers"]
            .as_array()
            .context("没有原生档位")?
            .iter()
            .filter(|t| t["status"]["enabled"] == true && t["status"]["pickerVisible"] != false)
            .filter_map(|t| t["fusionTier"].as_str())
            .collect::<Vec<_>>();
        let gpts = list
            .list
            .iter()
            .filter(|m| {
                m["id"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("gpt-") && !s.ends_with("-fast"))
            })
            .count();
        let claude = list
            .list
            .iter()
            .filter(|m| {
                [&m["id"], &m["vendor"], &m["capabilities"]["family"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .any(|s| {
                        let s = s.to_ascii_lowercase();
                        s.contains("claude") || s.contains("anthropic")
                    })
            })
            .count();
        eprintln!("原生入口会话目录：GPT {gpts}，Claude/Anthropic {claude}，档位 {tiers:?}");
        let tier = if max { "max" } else { "high" };
        ensure!(gpts > 0 && tiers.contains(&tier));
        let current = session.rpc().model().get_current().await?;
        ensure!(current.fusion_tier.as_deref() == Some(tier));
        if fast {
            ensure!(
                current.model_id.as_deref() == Some("hydra-gpt-fusion-fast")
                    && current.reasoning_effort.as_deref() == Some(tier)
            );
        }
        if mode != "fusion-stdio-catalog" {
            let (answer, _) = send_turn(&session, TASK).await?;
            let text = answer.to_lowercase();
            ensure!(
                text.contains("clamp")
                    && text.contains("nan")
                    && (text.contains("test") || text.contains("assert") || text.contains("测试")),
                "回答缺少题目要求的内容"
            );
            eprintln!("合成题交付字符数：{}", answer.chars().count());
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let id = session.id().clone();
    session.disconnect().await?;
    client.delete_session(&id).await?;
    client.stop().await?;
    drop(client);
    tokio::time::timeout(Duration::from_secs(12), child.wait()).await??;
    test
}
