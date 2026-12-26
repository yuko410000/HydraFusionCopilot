//! Exercise the actual WebSocket transport and parse the result with
//! Microsoft's official AHP wire types, not an internal shortcut.
use crate::support;
use ahp::ahp_types::{
    actions::ActionEnvelope,
    commands::{InitializeResult, SubscribeResult},
    state::{ChatState, RootState, SessionState},
};
use anyhow::{Context, Result, bail};
use futures::{SinkExt, StreamExt};
use hydra_fusion_copilot::{
    engine::Services,
    host::{Host, listen},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use support::{Answer, Fake, models};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use uuid::Uuid;

type Peer = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
async fn send(ws: &mut Peer, v: Value) -> Result<()> {
    ws.send(Message::Text(v.to_string().into())).await?;
    Ok(())
}
async fn receive(ws: &mut Peer) -> Result<Value> {
    let frame = timeout(Duration::from_secs(80), ws.next())
        .await?
        .context("disconnected")??;
    let message: Value = serde_json::from_str(frame.to_text()?)?;
    if message["method"] == "action" {
        let _: ActionEnvelope =
            serde_json::from_value(message["params"].clone()).context("invalid AHP action")?;
    }
    Ok(message)
}
async fn call(ws: &mut Peer, method: &str, p: Value) -> Result<Value> {
    send(
        ws,
        json!({"jsonrpc":"2.0","method":method,"id":1,"params":p}),
    )
    .await?;
    loop {
        let reply = receive(ws).await?;
        if reply["id"] == 1 {
            if reply.get("error").is_some() {
                bail!("{method} error {}", reply["error"]);
            }
            return Ok(reply["result"].clone());
        }
    }
}
async fn start(ws: &mut Peer, chat: &str, n: u64, context: u32, prompt: &str) -> Result<()> {
    send(ws,json!({"jsonrpc":"2.0","method":"dispatchAction","params":{"channel":chat,"clientSeq":n,"action":{
        "type":"chat/turnStarted","turnId":format!("turn-{n}"),"startedAt":"2026-12-25T11:00:00Z",
        "message":{"origin":{"kind":"user"},"text":prompt,"model":{"id":"chatgpt:gpt-6.3-astra","config":{"contextSize":context,"thinkingLevel":"low"}}}
    }}})).await
}
async fn configure(ws: &mut Peer, channel: &str, op: &str, config: Value) -> Result<()> {
    call(
        ws,
        "dispatchAction",
        json!({"channel":channel,"clientSeq":82,
        "action":{"type":op,"config":config}}),
    )
    .await?;
    Ok(())
}
async fn complete(ws: &mut Peer, chat: &str, approve: Option<bool>) -> Result<Vec<Value>> {
    let mut seen = vec![];
    loop {
        let msg = receive(ws).await?;
        let p = &msg["params"];
        if p["channel"] != chat || msg["method"] != "action" {
            continue;
        }
        if let Some(error) = p["rejectionReason"].as_str() {
            bail!("unexpected rejection {error}")
        }
        let a = p["action"].clone();

        if a["type"] == "chat/toolCallReady" && a["confirmationTitle"].is_string() {
            let ok = approve.context("unexpected permission")?;
            send(ws,json!({"jsonrpc":"2.0","method":"dispatchAction","params":{
                "clientSeq":77,"channel":chat,"action":{"type":"chat/toolCallConfirmed",
                "turnId":a["turnId"],"toolCallId":a["toolCallId"],"approved":ok,"confirmed":"user-action"}}})).await?;
        }
        let end = matches!(
            a["type"].as_str(),
            Some("chat/turnComplete" | "chat/turnCancelled" | "chat/error")
        );
        seen.push(a);
        if end {
            return Ok(seen);
        }
    }
}

#[cfg(feature = "fusion-preview")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FusionCase {
    High,
    Strict,
    Review,
    Reviewed,
}

#[cfg(feature = "fusion-preview")]
pub(crate) async fn fusion_round_trip(
    service: Arc<Services>,
    task: &str,
    case: FusionCase,
) -> Result<()> {
    let strict = case == FusionCase::Strict;
    let review = case == FusionCase::Review;
    let reviewed = case == FusionCase::Reviewed;
    let host = Host::new(
        service,
        hydra_fusion_copilot::agent::Integration {
            available_tools: Some(vec![]),
            ..Default::default()
        },
    )?;
    let socket = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = socket.local_addr()?;
    let key = Uuid::new_v4().simple().to_string();
    let url = format!("ws://{address}/?tkn={key}");
    let listener = tokio::spawn(listen(host.clone(), socket, key.into()));
    let run = async {
        let (mut ws, _) = connect_async(url).await?;
        let init = call(
            &mut ws,
            "initialize",
            json!({
                "clientId":"fusion-fixture","protocolVersions":["1.1.0"],
                "channel":"ahp-root://","initialSubscriptions":["ahp-root://"]
            }),
        )
        .await?;
        let _: InitializeResult = serde_json::from_value(init.clone())?;
        let agent = &init["snapshots"][0]["state"]["agents"][0];
        let selected = if strict {
            "chatgpt:@fusion-gpt"
        } else if reviewed {
            "chatgpt:@fusion-reviewed"
        } else {
            "chatgpt:@fusion-high"
        };
        let model = agent["models"]
            .as_array()
            .context("missing catalog")?
            .iter()
            .find(|m| m["id"] == selected)
            .context("Fusion missing from AHP")?;
        assert!(model["configSchema"]["properties"]["thinkingLevel"].is_null());
        assert_eq!(model["supportsVision"], false);
        let session = format!("ahp-session:/{}", Uuid::new_v4());
        call(
            &mut ws,
            "createSession",
            json!({"channel":session,"provider":agent["provider"],
            "workingDirectories":[init["defaultDirectory"]]}),
        )
        .await?;
        let s = call(&mut ws, "subscribe", json!({"channel":session})).await?;
        let chat = s["snapshot"]["state"]["defaultChat"]
            .as_str()
            .context("missing chat")?;
        let c = call(&mut ws, "subscribe", json!({"channel":chat})).await?;
        let _: ChatState = serde_json::from_value(c["snapshot"]["state"].clone())?;
        let prompts = if review {
            vec![task, "/usage", "/escalate", "/usage"]
        } else {
            vec![task, "/usage"]
        };
        for (seq, prompt) in prompts.iter().enumerate() {
            send(
                &mut ws,
                json!({"jsonrpc":"2.0","method":"dispatchAction","params":{
                "channel":chat,"clientSeq":seq+1,"action":{"type":"chat/turnStarted",
                "turnId":format!("fusion-{seq}"),"startedAt":"2026-12-25T11:00:00Z",
                "message":{"origin":{"kind":"user"},"text":prompt,
                "model":{"id":selected,"config":{"contextSize":272000}}}}}}),
            )
            .await?;
            let seen = complete(&mut ws, chat, None).await?;
            anyhow::ensure!(
                seen.last()
                    .is_some_and(|a| a["type"] == "chat/turnComplete"),
                "AHP did not confirm completion"
            );
            let text = seen
                .iter()
                .filter_map(|a| match a["type"].as_str()? {
                    "chat/responsePart" if a["part"]["kind"] == "markdown" => {
                        a["part"]["content"].as_str()
                    }
                    "chat/delta" => a["content"].as_str(),
                    _ => None,
                })
                .collect::<String>();
            let stages = seen
                .iter()
                .filter_map(|a| a["usage"]["_meta"]["hydraFusionCopilot"]["fusionStage"].as_str())
                .collect::<Vec<_>>();
            let expected: &[&str] = if review && seq < 2 {
                &["Fusion · 生成 · gpt-6-luna"]
            } else if review {
                &[
                    "Fusion 升级 · 起草 · gpt-6.2-sol",
                    "Fusion 升级 · 审查 · gpt-6-luna",
                ]
            } else if strict {
                &["Fusion 仅 GPT · Max · 生成 · gpt-6.3-astra"]
            } else if reviewed {
                &[
                    "Fusion 复核 · 起草 · gpt-6.2-sol",
                    "Fusion 复核 · 审查 · gpt-6-luna",
                ]
            } else {
                &[
                    "Fusion · 起草 · gpt-6.2-sol",
                    "Fusion · 审查 · gpt-6-luna",
                    "Fusion 重排 · 生成 · gpt-6.2-sol · 已带审查意见",
                ]
            };
            if review && seq == 0 {
                assert_eq!(stages, expected);
                assert!(text.contains("/escalate") && text.ends_with("FIRST_RESPONSE"));
            } else if review && seq == 2 {
                assert_eq!(stages, expected);
                assert!(
                    text.contains("预设升级")
                        && text.contains("cascade")
                        && !text.contains("/escalate")
                );
                assert_eq!(text.matches("REVIEWED_RESPONSE").count(), 1);
                assert!(!text.contains("REVIEW_ONLY"));
            } else if seq == 0 {
                assert_eq!(stages, expected);
                assert_eq!(
                    text.matches(if reviewed {
                        "It returns a new array of the callback results."
                    } else {
                        "sample_clamp_v2"
                    })
                    .count(),
                    1
                );
                if strict {
                    assert!(text.contains("仅 GPT · Max") && text.contains("gpt-6.3-astra"));
                } else if reviewed {
                    assert!(
                        text.contains("多模型复核")
                            && text.contains("cascade")
                            && !text.contains("ACCEPT_ONLY")
                    );
                } else {
                    assert!(text.contains("已重新编排并完成") && text.contains("gpt-6.2-sol"));
                    assert!(text.contains("未经再次复核"));
                }
                assert!(!text.contains("sample_clamp_v1") && !text.contains("REVIEW_ONLY"));
            } else {
                assert!(stages.is_empty() && expected.iter().all(|s| text.contains(s)));
            }
        }
        start(
            &mut ws,
            chat,
            if review { 5 } else { 3 },
            272000,
            "Now continue normally.",
        )
        .await?;
        let next = complete(&mut ws, chat, None).await?;
        assert_eq!(
            next.last().context("missing ordinary turn")?["type"],
            "chat/turnComplete"
        );
        assert!(
            next.iter()
                .any(|a| a["part"]["content"] == "REGULAR_OK" || a["content"] == "REGULAR_OK")
        );
        ws.close(None).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    host.stop();
    listener.await??;
    run
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires pinned Copilot runtime"]
async fn websocket_models_permissions_reconnect_and_cancel() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    let service = Arc::new(Services::offline(
        root.path(),
        cwd.path(),
        models()?,
        fake.clone(),
        15,
    ));
    let run = async {
        let host = Host::new(service.clone(), Default::default())?;
        let socket = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = socket.local_addr()?;
        let token = Uuid::new_v4().simple().to_string();
        let url = format!("ws://{address}/?tkn={token}");
        let listener = tokio::spawn(listen(host.clone(), socket, token.into()));
        assert!(
            connect_async(format!("ws://{address}/?tkn=wrong"))
                .await
                .is_err()
        );
        let (mut ws, _) = connect_async(&url).await?;
        let root_uri = "ahp-root://";
        let init = call(
            &mut ws,
            "initialize",
            json!({"clientId":"offline","protocolVersions":["1.1.0","1.0.0"],
        "channel":root_uri,"initialSubscriptions":[root_uri]}),
        )
        .await?;
        let _: InitializeResult = serde_json::from_value(init.clone())?;
        let root_state = &init["snapshots"][0]["state"];
        let _: RootState = serde_json::from_value(root_state.clone())?;
        let agent = &root_state["agents"][0];
        let catalog = agent["models"].as_array().unwrap();
        let windows = catalog[0]["configSchema"]["properties"]["contextSize"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(windows, &vec![json!(272000), json!(872000)]);
        assert_eq!(
            catalog[0]["configSchema"]["properties"]["thinkingLevel"]["enum"],
            json!(["auto", "low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(catalog[0]["id"], "chatgpt:gpt-6.3-astra");
        let config = call(
            &mut ws,
            "resolveSessionConfig",
            json!({"provider":agent["provider"]}),
        )
        .await?;
        assert_eq!(
            config["schema"]["properties"]["autoApprove"]["enum"],
            json!(["default", "autoApprove"])
        );
        assert_eq!(config["values"]["autoApprove"], "default");
        assert_eq!(
            config["schema"]["properties"]["autoApprove"]["chatMutable"],
            true
        );
        assert!(catalog.iter().any(|m| m["id"] == "copilot:@connect"));
        call(
            &mut ws,
            "setClientManagedSettingsPermissions",
            json!({"permissions":{}}),
        )
        .await?;
        send(
            &mut ws,
            json!({"jsonrpc":"2.0","method":"dispatchAction","params":{
        "channel":root_uri,"clientSeq":0,"action":{"type":"root/configChanged",
            "config":{"terminalAutoApproveEnabled":true,"private":"not-shared"}}}}),
        )
        .await?;
        let ack = receive(&mut ws).await?;
        assert_eq!(
            ack["params"]["action"]["config"],
            json!({"terminalAutoApproveEnabled":false})
        );
        assert!(ack["params"]["rejectionReason"].is_null());
        let session = format!("ahp-session:/{}", Uuid::new_v4());
        call(&mut ws,"createSession",json!({"channel":session,"provider":agent["provider"],"workingDirectories":[init["defaultDirectory"]]})).await?;
        let s = call(&mut ws, "subscribe", json!({"channel":session})).await?;
        let _: SubscribeResult = serde_json::from_value(s.clone())?;
        let _: SessionState = serde_json::from_value(s["snapshot"]["state"].clone())?;
        let chat = s["snapshot"]["state"]["defaultChat"]
            .as_str()
            .context("missing chat")?;
        let c = call(&mut ws, "subscribe", json!({"channel":chat})).await?;
        let _: ChatState = serde_json::from_value(c["snapshot"]["state"].clone())?;
        assert_eq!(s["snapshot"]["state"]["config"], config);
        assert_eq!(
            c["snapshot"]["state"]["config"]["values"]["autoApprove"],
            "default"
        );
        assert!(
            call(
                &mut ws,
                "setClientManagedSettingsPermissions",
                json!({"permissions":{"deny":["Shell"]}})
            )
            .await
            .is_err()
        );
        start(&mut ws, chat, 0, 272000, "blocked").await?;
        assert!(
            complete(&mut ws, chat, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("托管权限")
        );
        assert!(fake.log.lock().is_empty());
        call(
            &mut ws,
            "setClientManagedSettingsPermissions",
            json!({"permissions":{}}),
        )
        .await?;
        assert!(
            configure(
                &mut ws,
                chat,
                "chat/configChanged",
                json!({"autoApprove":true})
            )
            .await
            .is_err()
        );
        let c = call(&mut ws, "subscribe", json!({"channel":chat})).await?;
        assert_eq!(
            c["snapshot"]["state"]["config"]["values"]["autoApprove"],
            "default"
        );
        fake.next([Answer::Summarized("你好 🛠️")]);
        start(&mut ws, chat, 1, 128000, "first").await?;
        let seen = complete(&mut ws, chat, None).await?;
        let reasoning = seen
            .iter()
            .find(|v| v["part"]["kind"] == "reasoning")
            .context("expected a reasoning part")?;
        let summary = seen
            .iter()
            .filter(|v| v["type"] == "chat/reasoning" && v["partId"] == reasoning["part"]["id"])
            .collect::<Vec<_>>();
        assert_eq!(
            summary
                .iter()
                .filter_map(|v| v["content"].as_str())
                .collect::<String>(),
            "Checking example"
        );
        assert!(summary.last().is_some_and(|v| v["duration"].is_u64()));
        assert!(!serde_json::to_string(&seen)?.contains("opaque-test-only"));
        assert!(
            seen.iter().any(|v| v["part"]["content"] == "你好 🛠️"),
            "{seen:?}"
        );
        assert!(
        seen.iter()
            .any(|v| v["usage"]["inputTokens"] == 2000 && v["usage"]["cacheReadTokens"] == 1280)
    );
        let patch = |name: &str| {
            Answer::Patch(format!(
                "*** Begin Patch\n*** Add File: {name}\n+host-edit\n*** End Patch"
            ))
        };
        let payload = "sample-0123456789-".repeat(1800);
        fake.next([Answer::Patch(format!("*** Begin Patch\n*** Add File: approved.txt\n+{payload}\n*** End Patch")),
        Answer::SparsePatch(format!("*** Begin Patch\n*** Update File: approved.txt\n@@\n-{payload}\n+confirmed-second-patch\n*** End Patch")),
        Answer::SparseText("confirmed")]);
        let started = std::time::Instant::now();
        start(&mut ws, chat, 2, 872000, "second").await?;
        let seen = complete(&mut ws, chat, Some(true)).await?;
        eprintln!(
            "local Copilot + AHP · {} bytes · ~{} deltas per edit · {} ms total including context switch and approval",
            payload.len(),
            payload.len() / 4,
            started.elapsed().as_millis()
        );
        let streamed = seen.iter().position(|a| {
            a["type"] == "chat/toolCallDelta"
                && a["invocationMessage"]
                    .as_str()
                    .is_some_and(|s| s.contains("KiB"))
        });
        let i = streamed.context("native tool input was invisible to Agent Host")?;
        let tool_id = &seen[i]["toolCallId"];
        assert!(seen[i].get("content").is_none());
        assert_eq!(
            seen.last().unwrap()["type"],
            "chat/turnComplete",
            "terminal action {:?}",
            seen.last().unwrap()["type"]
        );
        let edits = seen
            .iter()
            .filter(|a| a["type"] == "chat/toolCallStart" && a["toolName"] == "apply_patch")
            .collect::<Vec<_>>();
        assert_eq!(edits.len(), 2);
        for edit in edits {
            assert_eq!(
                seen.iter()
                    .filter(|a| a["type"] == "chat/toolCallComplete"
                        && a["toolCallId"] == edit["toolCallId"]
                        && a["result"]["success"] == true)
                    .count(),
                1
            );
        }
        assert_eq!(
            std::fs::read_to_string(cwd.path().join("approved.txt"))?.trim(),
            "confirmed-second-patch"
        );
        assert!(
            seen.iter()
                .any(|a| a["part"]["content"] == "confirmed" || a["content"] == "confirmed")
        );
        eprintln!("two approved edits confirmed on disk · final text received");
        {
            let requests = fake.log.lock();
            let completed = fake.completed.lock();
            for i in [1, 2] {
                let delta =
                    crate::plan::simulated_delta(&requests[i], &completed[i], &requests[i + 1])
                        .context("SDK patch replay was not incremental")?;
                assert_eq!(delta.len(), 1);
                assert_eq!(delta[0]["type"], "custom_tool_call_output");
            }
        }
        let usage = seen
            .iter()
            .rev()
            .find(|v| v["type"] == "chat/usage")
            .context("no usage report")?;
        let latest = &usage["usage"]["_meta"]["vscode.modelCall"];
        assert_eq!(usage["usage"]["inputTokens"], 2000);
        assert_eq!(usage["usage"]["cacheReadTokens"], 1280);
        assert_eq!(usage["usage"]["outputTokens"], 40);
        assert_eq!(latest["schemaVersion"], 1);
        assert_eq!(latest["outputTokens"], 40);
        assert!(latest["durationMs"].as_u64().is_some_and(|x| x > 0));
        assert!(latest["eventId"].is_string() && latest["sdkSessionId"].is_string());
        let totals = &usage["usage"]["_meta"]["turnTokenTotals"][0];
        assert_eq!(totals["inputTokens"], 6000);
        assert_eq!(totals["cachedTokens"], 3840);
        assert_eq!(totals["outputTokens"], 120);
        assert_eq!(
            seen.iter()
                .filter(|a| a["type"] == "chat/toolCallStart" && &a["toolCallId"] == tool_id)
                .count(),
            1
        );
        assert!(
            seen[i + 1..]
                .iter()
                .any(|a| a["type"] == "chat/toolCallReady" && &a["toolCallId"] == tool_id)
        );

        assert_eq!(fake.log.lock().len(), 4);
        assert_eq!(fake.log.lock()[2]["reasoning"]["effort"], "low");
        let keys: Vec<_> = fake
            .log
            .lock()
            .iter()
            .map(|v| v["prompt_cache_key"].clone())
            .collect();
        assert!(keys.iter().all(|k| k == &keys[0]));
        ws.close(None).await?;
        let (mut ws, _) = connect_async(&url).await?;
        let restored=call(&mut ws,"reconnect",json!({"channel":root_uri,"clientId":"offline","subscriptions":[root_uri,session,chat],"lastSeenServerSeq":0})).await?;
        let info = &restored["snapshots"][1]["state"]["_meta"]["copilot.usageInfo"];
        eprintln!("SDK context on reconnect · {info}");
        assert_eq!(info["tokenLimit"], 855616);
        assert!(
            info["currentTokens"]
                .as_u64()
                .is_some_and(|v| v > 0 && v < 855616)
        );
        assert!(info["messagesLength"].as_u64().is_some_and(|v| v > 0));
        let saved = service
            .records()?
            .into_iter()
            .find(|r| r.history.native_session.is_some())
            .context("missing persisted SDK session")?;
        assert_eq!(&serde_json::to_value(saved.native_usage)?, info);
        let restored_usage = &restored["snapshots"][2]["state"]["turns"][1]["usage"];
        assert_eq!(restored_usage["inputTokens"], 2000);
        assert_eq!(
            restored_usage["_meta"]["turnTokenTotals"][0]["inputTokens"],
            6000
        );
        assert_eq!(
            restored["snapshots"][2]["state"]["turns"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        fake.next([patch("denied.txt")]);
        start(&mut ws, chat, 3, 272000, "deny").await?;
        let seen = complete(&mut ws, chat, Some(false)).await?;
        assert!(matches!(
            seen.last().unwrap()["type"].as_str(),
            Some("chat/error" | "chat/turnComplete")
        ));
        assert!(!cwd.path().join("denied.txt").exists());
        assert!((5..=6).contains(&fake.log.lock().len()));
        let other = format!("ahp-session:/{}", Uuid::new_v4());
        call(&mut ws,"createSession",json!({"channel":other,"provider":agent["provider"],"config":{"autoApprove":"autoApprove"}})).await?;
        let other_s = call(&mut ws, "subscribe", json!({"channel":other})).await?;
        let other_chat = other_s["snapshot"]["state"]["defaultChat"]
            .as_str()
            .unwrap();
        call(&mut ws, "subscribe", json!({"channel":other_chat})).await?;
        assert_eq!(
            other_s["snapshot"]["state"]["config"]["values"]["autoApprove"],
            "autoApprove"
        );
        configure(
            &mut ws,
            &other,
            "session/configChanged",
            json!({"sensitiveEditLocations":[{"path":"private.txt","isDirectory":false}]}),
        )
        .await?;
        let synced = call(&mut ws, "subscribe", json!({"channel":other})).await?;
        assert_eq!(
            synced["snapshot"]["state"]["config"]["values"]["autoApprove"],
            "autoApprove"
        );
        assert_eq!(
            synced["snapshot"]["state"]["config"]["values"]["sensitiveEditLocations"][0]["path"],
            "private.txt"
        );
        fake.next([patch("auto.txt"), Answer::Text("auto complete")]);
        start(&mut ws, other_chat, 10, 272000, "automatic").await?;
        assert_eq!(
            complete(&mut ws, other_chat, None).await?.last().unwrap()["type"],
            "chat/turnComplete"
        );
        assert!(cwd.path().join("auto.txt").exists());
        fake.next([patch("separate.txt")]);
        start(&mut ws, chat, 11, 272000, "manual still").await?;
        assert_eq!(
            complete(&mut ws, chat, Some(false)).await?.last().unwrap()["type"],
            "chat/error"
        );
        assert!(!cwd.path().join("separate.txt").exists());
        configure(
            &mut ws,
            chat,
            "chat/configChanged",
            json!({"autoApprove":"autoApprove"}),
        )
        .await?;
        let synced = call(&mut ws, "subscribe", json!({"channel":session})).await?;
        assert_eq!(
            synced["snapshot"]["state"]["config"]["values"]["autoApprove"],
            "autoApprove"
        );
        fake.next([patch("switched.txt"), Answer::Text("written")]);
        start(&mut ws, chat, 12, 272000, "switch").await?;
        assert_eq!(
            complete(&mut ws, chat, None).await?.last().unwrap()["type"],
            "chat/turnComplete"
        );
        assert!(cwd.path().join("switched.txt").exists());
        configure(
            &mut ws,
            &session,
            "session/configChanged",
            json!({"autoApprove":"default"}),
        )
        .await?;
        fake.next([patch("off.txt")]);
        start(&mut ws, chat, 13, 272000, "back to manual").await?;
        assert_eq!(
            complete(&mut ws, chat, Some(false)).await?.last().unwrap()["type"],
            "chat/error"
        );
        assert!(!cwd.path().join("off.txt").exists());
        configure(
            &mut ws,
            root_uri,
            "root/configChanged",
            json!({"autoApprovePolicyRestricted":true}),
        )
        .await?;
        assert!(
            configure(
                &mut ws,
                other_chat,
                "chat/configChanged",
                json!({"autoApprove":"autoApprove"})
            )
            .await
            .is_err()
        );
        let synced = call(&mut ws, "subscribe", json!({"channel":other_chat})).await?;
        assert_eq!(
            synced["snapshot"]["state"]["config"]["values"]["autoApprove"],
            "default"
        );
        let old = service
            .records()?
            .into_iter()
            .find(|r| session.ends_with(&r.id))
            .context("missing persisted turn")?;
        assert_eq!(old.history.visible[0].id, "turn-1");
        let before = fake.log.lock().len();
        fake.next([Answer::Slow]);
        start(&mut ws, chat, 4, 272000, "cancel").await?;
        timeout(Duration::from_secs(20), fake.waiting.notified()).await?;
        send(&mut ws,json!({"jsonrpc":"2.0","method":"dispatchAction","params":{"clientSeq":5,"channel":chat,"action":{
        "type":"chat/turnCancelled","turnId":"turn-4","duration":200}}})).await?;
        let seen = complete(&mut ws, chat, None).await?;
        assert_eq!(seen.last().unwrap()["type"], "chat/turnCancelled");
        assert_eq!(fake.log.lock().len(), before + 1);
        ws.close(None).await?;
        host.stop();
        listener.await??;
        Ok(())
    };
    support::checked(&service, run).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the Microsoft VS Code agent CLI"]
async fn vscode_client() -> Result<()> {
    use hydra_fusion_copilot::engine::Source;
    let Some(cli) = std::env::var_os("C3_VSCODE_CLI") else {
        return Ok(());
    };
    let root = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let catalog = models()?;
    let p = catalog[0].profile("128k", "low")?;
    let fake = Arc::new(Fake::default());
    let service = Arc::new(Services::offline(
        root.path(),
        cwd.path(),
        catalog,
        fake.clone(),
        2,
    ));
    let r = service.new_record(Source::ChatGpt, &p)?;
    r.save(root.path())?;
    let host = Host::new(service.clone(), Default::default())?;
    let socket = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = socket.local_addr()?;
    let token = Uuid::new_v4().simple().to_string();
    let task = tokio::spawn(listen(host.clone(), socket, token.clone().into()));
    let out = timeout(
        Duration::from_secs(25),
        tokio::process::Command::new(cli)
            .current_dir(cwd.path())
            .args(["agent", "ps", "--all", "--json", "--address"])
            .arg(format!("ws://{addr}/?tkn={token}"))
            .arg("--cli-data-dir")
            .arg(root.path().join("client"))
            .arg("--user-data-dir")
            .arg(root.path().join("profile"))
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !out.status.success() {
        bail!(
            "VS Code agent ps failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .replace(&token, "[test]")
                .chars()
                .take(320)
                .collect::<String>()
        )
    }
    let list: Value = serde_json::from_slice(&out.stdout)?;
    anyhow::ensure!(list.to_string().contains(&r.id), "test session missing");
    eprintln!("VS Code agent ps listed the synthetic HydraFusionCopilot session");
    if let Some(base) = std::env::var_os("C3_VSCODE_SMOKE") {
        let base = std::path::PathBuf::from(base).canonicalize()?;
        anyhow::ensure!(
            base.starts_with(std::env::temp_dir().canonicalize()?)
                && base
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.starts_with("vs-smoke-")),
            "use a disposable smoke directory"
        );
        let user = base.join("profile/User");
        std::fs::create_dir_all(&user)?;
        let entries = json!([{"name":"HydraFusionCopilot","address":addr.to_string(),"connectionToken":token}]);
        let settings = json!({"chat.remoteAgentHostsEnabled":true,"chat.remoteAgentHostsAutoConnect":true,
            "chat.remoteAgentHosts":entries,"chat.workspaceRemoteAgentHosts":entries,
            "telemetry.telemetryLevel":"off","update.mode":"none","extensions.autoUpdate":false,
            "extensions.autoCheckUpdates":false,"workbench.startupEditor":"none","window.restoreWindows":"none"});
        let mut settings_file = std::fs::File::create_new(user.join("settings.json"))?;
        serde_json::to_writer(&mut settings_file, &settings)?;
        drop(settings_file);
        std::fs::write(base.join("ready"), b"ready")?;
        for _ in 0..120 {
            if base.join("done").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    host.stop();
    task.await??;
    service.shutdown().await;
    assert!(fake.log.lock().is_empty());
    Ok(())
}
