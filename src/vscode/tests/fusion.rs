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
    routes: Mutex<Vec<Value>>,
    unexpected: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CopilotRequestHandler for Replay {
    async fn send_request(
        &self,
        req: CopilotHttpRequest,
        _: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        let url = url::Url::parse(&req.url).unwrap();
        let value = match (req.method.as_str(), url.path()) {
            ("GET", "/meta") => metadata(),
            ("GET", "/models") => metadata()["models"].take(),
            ("POST", "/model/fusion") => {
                let raw: Value = serde_json::from_slice(&req.body).unwrap();
                let reply = match raw["fusion_mode"].as_str() {
                    Some("hydrafusion-max") => json!({
                        "fusion_mode":"hydrafusion-max","fusion_pattern":"solo","plan_version":"2",
                        "steps":[{"role":"generation","model_id":REPAIR,"reasoning_effort":"high"}],
                        "session":{"token":"offline-max","expires_at":0}
                    }),
                    _ => cascade(match raw["prompt"].as_str() {
                        Some("unsupported") => "claude-test",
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
                .with_tools(|tools| tools.with_available_tools(Vec::<String>::new()))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "需要已校验的本机 Runtime；账号、GitHub 路由和模型均为离线模拟"]
async fn native_fusion_replay() -> Result<()> {
    let cwd = tempfile::tempdir()?;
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
    let mut child = command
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
    let (host, pipe) = duplex(65536);
    let (input, output) = io::split(pipe);
    let (mut handler, fake) = fixture(27)?;
    handler.models = Catalog(models_fixture()?.into());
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
        let denied = send_turn(&high, "unsupported").await.unwrap_err();
        ensure!(
            denied.to_string().contains("claude-test"),
            "错误与拒绝原因不符：{denied}"
        );
        let max = session(&client, cwd.path(), true).await?;
        let (answer, done) = send_turn(&max, TASK).await?;
        ensure!(answer == "single-max" && done["pattern"] == "single" && done["requestCount"] == 1);
        {
            let log = fake.log.lock();
            assert_eq!(
                log.iter()
                    .map(|r| r["model"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                [DRAFT, JUDGE, DRAFT, JUDGE, REPAIR, REPAIR]
            );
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
        }
        speed_round_trip(&client, cwd.path(), &fake, &replay).await?;
        compact_on_switch(&client, cwd.path(), &fake).await?;
        review_with_tools(&client, cwd.path(), &fake, &replay).await?;
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(100), test).await;
    eprintln!(
        "模拟路由 {}，模拟推理 {}，其他 {:?}",
        replay.routes.lock().len(),
        fake.log.lock().len(),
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
        .join("HydraFusionCopilot.exe");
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
