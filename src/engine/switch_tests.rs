//! Exercise the official SDK client, replacing only its stdio peer with a
//! deterministic in-memory JSON-RPC peer. No GitHub request can leave the test.
use super::*;
use crate::{
    agent::Controls,
    events,
    permission::Terminal,
    support::{Answer, Fake, models},
};
use parking_lot::Mutex;
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
use tokio_util::sync::CancellationToken;

async fn read(stream: &mut DuplexStream) -> Result<Value> {
    let mut header = vec![];
    while !header.ends_with(b"\r\n\r\n") {
        ensure!(header.len() < 1024, "oversized header");
        header.push(stream.read_u8().await?);
    }
    let n = std::str::from_utf8(&header)?
        .trim()
        .strip_prefix("Content-Length: ")
        .context("frame")?
        .parse::<usize>()?;
    ensure!(n <= 1024 * 1024, "oversized frame");
    let mut buf = vec![0; n];
    stream.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}
async fn write(stream: &mut DuplexStream, v: &Value) -> Result<()> {
    let buf = serde_json::to_vec(v)?;
    stream
        .write_all(format!("Content-Length: {}\r\n\r\n", buf.len()).as_bytes())
        .await?;
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}
fn event(s: &str, id: &str, kind: &str, data: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":s,"event":{
        "id":id,"timestamp":"2026-12-25T00:00:00Z","type":kind,"data":data}}})
}
async fn github_peer(
    mut rx: DuplexStream,
    mut tx: DuplexStream,
    log: Arc<Mutex<Vec<Value>>>,
    reject: Option<&str>,
    vision: bool,
) -> Result<()> {
    let mut sid = String::new();
    while let Ok(r) = read(&mut rx).await {
        let method = r["method"].as_str().context("missing method")?;
        let p = &r["params"];
        log.lock().push(r.clone());
        if reject == Some(method) {
            write(&mut tx, &json!({"jsonrpc":"2.0","id":r["id"],"error":{"code":-32603,"message":"fixture rejection"}})).await?;
            continue;
        }
        let mut end = None;
        let data = match method {
            "auth.getStatus" => {
                json!({"isAuthenticated":true,"authType":"user","login":"demo","host":"github.com"})
            }
            "models.list" => {
                let mut data = json!({"models":[
                    {"id":"demo-1","name":"Example","capabilities":{"limits":{"max_context_window_tokens":128000},"supports":{"toolCalls":true}}},
                    {"id":"no-tools","name":"Text only","capabilities":{"supports":{"toolCalls":false}}},
                    {"id":"disabled","name":"Disabled","policy":{"state":"disabled"},"capabilities":{}},
                    {"id":"helper","name":"Helper","utility":true,"capabilities":{}}
                ]});
                if vision {
                    data["models"].as_array_mut().unwrap().push(json!({"id":"demo-vision","name":"Visual","capabilities":{"limits":{"max_context_window_tokens":128000},"supports":{"toolCalls":true,"vision":true}}}));
                }
                data
            }
            "session.create" | "session.resume" => {
                sid = p["sessionId"].as_str().context("session id")?.to_string();
                json!({"sessionId":sid,"workspacePath":"C:\\example"})
            }
            "session.history.importConversation" => {
                json!({"imported":2,"importedCount":2,"eventCount":2})
            }
            "session.sendAndWait" => {
                if p["prompt"] == "cancel after usage" {
                    write(
                        &mut tx,
                        &event(
                            &sid,
                            "usage",
                            "assistant.usage",
                            json!({"inputTokens":65,"outputTokens":4,"maxPromptTokens":110000}),
                        ),
                    )
                    .await?;
                    write(
                        &mut tx,
                        &event(
                            &sid,
                            "snapshot",
                            "session.usage_info",
                            json!({"currentTokens":9876,"tokenLimit":128000,"messagesLength":3}),
                        ),
                    )
                    .await?;
                    continue;
                }
                if p["prompt"] == "wait for cancellation" {
                    continue;
                }
                let msg = json!({"messageId":"reply","content":"visible github reply"});
                write(
                    &mut tx,
                    &event(
                        &sid,
                        "delta",
                        "assistant.message_delta",
                        json!({"messageId":"reply","deltaContent":"visible github reply"}),
                    ),
                )
                .await?;
                write(&mut tx,&event(&sid,"usage","assistant.usage",json!({"inputTokens":65,"outputTokens":4,"cacheReadTokens":0,"maxPromptTokens":110000}))).await?;
                end = Some(event(&sid, "end", "session.idle", json!({})));
                json!({"messageId":"user-request","response":event(&sid,"mid","assistant.message",msg)["params"]["event"],
                    "completionEventId":"end","aborted":false})
            }
            "session.metadata.getContextAttribution" => json!({}),
            "session.disconnect" | "session.detach" | "session.abort" | "$/cancelRequest"
            | "shutdown" => json!({}),
            _ => {
                eprintln!("unexpected RPC {method}");
                json!({})
            }
        };
        if !r["id"].is_null() {
            write(
                &mut tx,
                &json!({"jsonrpc":"2.0","id":r["id"],"result":data}),
            )
            .await?;
        }
        if let Some(v) = end {
            write(&mut tx, &v).await?;
        }
    }
    Ok(())
}

fn controls() -> Controls {
    Controls {
        interactive: false,
        permissions: Arc::new(Terminal::default()),
        input: None,
        integration: Default::default(),
    }
}

fn offline_client(
    root: &Path,
    log: Arc<Mutex<Vec<Value>>>,
) -> Result<(Client, tokio::task::JoinHandle<Result<()>>)> {
    peer_client(root, log, None, false)
}

fn peer_client(
    root: &Path,
    log: Arc<Mutex<Vec<Value>>>,
    reject: Option<&'static str>,
    vision: bool,
) -> Result<(Client, tokio::task::JoinHandle<Result<()>>)> {
    let (write, rx) = duplex(64 * 1024);
    let (tx, read) = duplex(64 * 1024);
    let client = Client::from_streams(
        copilot_sdk::ClientMode::CodingAgent,
        read,
        write,
        root.into(),
    )?;
    Ok((
        client,
        tokio::spawn(github_peer(rx, tx, log, reject, vision)),
    ))
}

impl Services {
    pub(crate) async fn use_plan_fixture(
        &self,
        client: Client,
        adapter: Arc<Adapter>,
    ) -> Result<()> {
        let catalog = Catalog {
            account: github_identity(&client).await?,
            models: models()?,
        };
        assert!(
            self.plan_agent
                .set(PlanAgent {
                    catalog,
                    client,
                    adapter
                })
                .is_ok()
        );
        Ok(())
    }
}

#[cfg(windows)]
impl Services {
    pub(crate) async fn add_github_fixture(&self) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.github_fixture(Arc::default(), false).await
    }

    pub(crate) async fn github_fixture(
        &self,
        log: Arc<Mutex<Vec<Value>>>,
        vision: bool,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        let (client, task) = peer_client(&self.root, log, None, vision)?;
        let github = native_catalog(&client).await?;
        assert!(self.github.set((github, client)).is_ok());
        Ok(task)
    }

    pub(crate) fn github_slot(&self) -> &OnceCell<(Catalog, Client)> {
        &self.github
    }

    pub(crate) fn take_github_fixture(&mut self) -> (Catalog, Client) {
        self.github.take().unwrap()
    }
}

#[cfg(windows)]
#[tokio::test]
async fn failed_model_switch_keeps_previous_native_branch() -> Result<()> {
    for reject in ["session.create", "session.history.importConversation"] {
        let dir = tempfile::tempdir()?;
        let services = Arc::new(Services::new(dir.path(), dir.path(), None, None));
        let log = Arc::new(Mutex::new(Vec::new()));
        let (client, peer) = peer_client(dir.path(), log.clone(), Some(reject), false)?;
        let mut github = native_catalog(&client).await?;
        let mut second = github.models[0].clone();
        second.slug = "demo-2".into();
        github.models.push(second);
        let a = github.choose(Some("demo-1"), None, None)?;
        let b = github.choose(Some("demo-2"), None, None)?;
        assert!(services.github.set((github, client)).is_ok());
        let source = Source::Copilot;
        let mut record = services.new_record(source, &a)?;
        record.history.push(
            crate::history::Exchange {
                id: "first".into(),
                prompt: "hello".into(),
                answer: "prior answer".into(),
                source: source.id().into(),
                model: a.selected.model.clone(),
                time: 1,
                incomplete: false,
                interrupted: false,
            },
            "native-a".into(),
        );
        let mut c = Conversation::open(services.clone(), record.clone(), controls())?;
        c.select(source, &b)?;
        assert!(
            c.send(
                "rejected",
                vec![],
                events::channel().0,
                CancellationToken::new()
            )
            .await
            .is_err()
        );
        assert!(log.lock().iter().any(|r| r["method"] == reject));
        drop(c);
        let saved = Record::load(dir.path(), &record.id, &record.account)?;
        assert_eq!(
            saved.history.native_session.as_deref(),
            Some("native-a"),
            "{reject}"
        );
        let mut c = Conversation::open(services.clone(), saved, controls())?;
        c.select(source, &a)?;
        c.send(
            "continue",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        assert!(
            log.lock()
                .iter()
                .any(|r| r["method"] == "session.resume" && r["params"]["sessionId"] == "native-a")
        );
        assert_eq!(
            log.lock()
                .iter()
                .filter(|r| r["method"] == "session.create")
                .count(),
            1
        );
        c.close().await;
        services.shutdown().await;
        peer.abort();
    }
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn cancelling_before_dispatch_keeps_native_history_but_not_after_send() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let (client, peer) = offline_client(dir.path(), log.clone())?;
    let github = native_catalog(&client).await?;
    let profile = github.choose(None, None, None)?;
    let services = Arc::new(Services::new(dir.path(), dir.path(), None, None));
    assert!(services.github.set((github, client)).is_ok());
    let mut c = Conversation::open(
        services.clone(),
        services.new_record(Source::Copilot, &profile)?,
        controls(),
    )?;
    c.send(
        "first",
        vec![],
        events::channel().0,
        CancellationToken::new(),
    )
    .await?;
    let original = c
        .record
        .history
        .native_session
        .clone()
        .context("missing native id")?;
    c.record.native_context = Some(crate::storage::NativeContext {
        used: 321,
        limit: 128000,
        threshold: 110000,
        compactions: 0,
    });
    c.record.native_usage = Some(serde_json::from_value(
        json!({"currentTokens":321,"tokenLimit":128000,"messagesLength":2}),
    )?);
    c.record.save(dir.path())?;
    log.lock().clear();
    let cancel = CancellationToken::new();
    {
        let send = c.send("not sent", vec![], events::channel().0, cancel.clone());
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending());
        cancel.cancel();
        assert!(send.await.unwrap_err().is::<crate::chat::Interrupted>());
    }
    tokio::task::yield_now().await;
    assert!(
        !log.lock()
            .iter()
            .any(|r| r["method"] == "session.sendAndWait")
    );
    let saved = Record::load(dir.path(), &c.record.id, &c.record.account)?;
    for state in [&c.record, &saved] {
        assert_eq!(state.history.native_session.as_ref(), Some(&original));
        assert_eq!(state.native_context.as_ref().unwrap().used, 321);
        assert!(state.native_usage.is_some());
        assert_eq!(state.history.visible.len(), 1);
    }
    c.close().await;
    drop(c);
    let mut c = Conversation::open(services.clone(), saved, controls())?;
    c.send(
        "continue",
        vec![],
        events::channel().0,
        CancellationToken::new(),
    )
    .await?;
    assert!(
        log.lock()
            .iter()
            .any(|r| r["method"] == "session.resume" && r["params"]["sessionId"] == original)
    );
    log.lock().clear();
    let cancel = CancellationToken::new();
    let interrupt = async {
        while !log
            .lock()
            .iter()
            .any(|r| r["method"] == "session.sendAndWait")
        {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            c.send(
                "wait for cancellation",
                vec![],
                events::channel().0,
                cancel.clone()
            ),
            interrupt
        )
    })
    .await?;
    assert!(result.unwrap_err().is::<crate::chat::Interrupted>());
    assert!(log.lock().iter().any(|r| r["method"] == "session.abort"));
    assert!(c.record.history.native_session.is_none());
    services.shutdown().await;
    peer.abort();
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn preflight_limit_preserves_native_state_in_memory_and_on_disk() -> Result<()> {
    check_limit(false).await
}

#[cfg(windows)]
#[tokio::test]
async fn bind_limit_preserves_native_state_in_memory_and_on_disk() -> Result<()> {
    check_limit(true).await
}

#[cfg(windows)]
async fn check_limit(after_preflight: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    let s = Arc::new(Services::offline(
        home.path(),
        dir.path(),
        models()?,
        fake.clone(),
        1,
    ));
    let src = Source::ChatGpt;
    let profile = s.ready(src).unwrap().choose(None, None, None)?;
    let mut record = s.new_record(src, &profile)?;
    record.history.push(
        crate::history::Exchange {
            id: "first".into(),
            prompt: "hello".into(),
            answer: "world".into(),
            source: src.id().into(),
            model: profile.selected.model.clone(),
            time: 1,
            incomplete: false,
            interrupted: false,
        },
        "native-id".into(),
    );
    record.native_context = Some(crate::storage::NativeContext {
        used: 123,
        limit: 128000,
        threshold: 100000,
        compactions: 0,
    });
    record.native_usage = Some(serde_json::from_value(
        json!({"currentTokens":123,"tokenLimit":128000,"messagesLength":2}),
    )?);
    let mut c = Conversation::open(s.clone(), record.clone(), controls())?;
    let err = if after_preflight {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (client, task) = offline_client(home.path(), log.clone())?;
        s.use_plan_fixture(client, Arc::default()).await?;
        let send = c.send(
            "last slot",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        );
        tokio::pin!(send);
        // 预检通过，等待 SDK 身份响应时另一会话占用最后一个名额。
        assert!(futures::poll!(&mut send).is_pending());
        s.router().unwrap().reserve()?;
        let err = tokio::time::timeout(Duration::from_secs(3), send)
            .await?
            .unwrap_err();
        task.abort();
        let log = log.lock();
        assert!(log.iter().any(|r| r["method"] == "session.resume"));
        assert!(!log.iter().any(|r| matches!(
            r["method"].as_str(),
            Some("session.sendAndWait" | "session.abort")
        )));
        err
    } else {
        s.router().unwrap().reserve()?;
        c.send(
            "over limit",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await
        .unwrap_err()
    };
    assert!(err.to_string().contains("上限"));
    let saved = Record::load(home.path(), &record.id, &record.account)?;
    for state in [&c.record, &saved] {
        assert_eq!(state.history.native_session.as_deref(), Some("native-id"));
        assert_eq!(state.history.agent_owner, record.history.agent_owner);
        assert_eq!(state.history.visible, record.history.visible);
        assert!(state.native_usage.is_some());
        assert_eq!(state.native_context.as_ref().unwrap().used, 123);
    }
    assert!(fake.log.lock().is_empty());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn retired_model_can_be_replaced_and_escaped_commands_are_sent_as_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let (client, task) = offline_client(home.path(), log.clone())?;
    let github = native_catalog(&client).await?;
    assert_eq!(github.models.len(), 1);
    let profile = github.choose(Some("demo-1"), None, None)?;
    let s = Arc::new(Services::new(home.path(), dir.path(), None, None));
    assert!(s.github.set((github, client)).is_ok());
    let src = Source::Copilot;
    let mut record = s.new_record(src, &profile)?;
    record.github_model = Some("retired".into());
    record.github_account = Some("different".into());
    assert!(Conversation::open(s.clone(), record.clone(), controls()).is_err());
    record.github_account = Some(record.account.clone());
    record.save(home.path())?;
    let mut c = Conversation::open(s.clone(), record.clone(), controls())?;
    assert!(c.selected().is_err());
    assert!(c.select_if_changed(src, &profile)?);
    let saved = Record::load(home.path(), &record.id, &record.account)?;
    assert_eq!(s.selected(&saved)?, (src, profile));
    assert!(TurnInput::terminal_text("/compact").is_none());
    for line in ["//compact", "//escalate"] {
        let input = TurnInput::terminal_text(line).context("escaped command")?;
        tokio::time::timeout(
            Duration::from_secs(4),
            c.send_visible(
                line.into(),
                input,
                vec![],
                events::channel().0,
                CancellationToken::new(),
            ),
        )
        .await??;
        assert_eq!(c.record.history.visible.last().unwrap().prompt, &line[1..]);
    }
    {
        let log = log.lock();
        let sent = log
            .iter()
            .filter(|m| m["method"] == "session.sendAndWait")
            .map(|m| &m["params"]["prompt"])
            .collect::<Vec<_>>();
        assert_eq!(sent, [&json!("/compact"), &json!("/escalate")]);
        assert!(!log.iter().any(|m| m["method"] == "session.history.compact"));
    }
    c.close().await;
    s.shutdown().await;
    task.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires pinned Windows Copilot runtime for the local ChatGPT tool pipeline"]
async fn switch_and_resume_visible_only() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    tokio::time::timeout(Duration::from_secs(95), exercise()).await?
}
async fn exercise() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let (client, task) = offline_client(home.path(), log.clone())?;
    let github = native_catalog(&client).await?;
    assert_eq!(github.models.len(), 1);
    let g = github.choose(Some("demo-1"), None, None)?;
    let fake = Arc::new(Fake::default());
    let models = models()?;
    let p = models[0].profile("128k", "low")?;
    let s = Arc::new(Services::offline(
        home.path(),
        dir.path(),
        models,
        fake.clone(),
        8,
    ));
    crate::support::checked(&s, async {
        assert!(s.github.set((github, client)).is_ok());
        let control = controls();
        let chat = Source::ChatGpt;
        let gh = Source::Copilot;
        let r = s.new_record(chat, &p)?;
        let id = r.id.clone();
        let account = r.account.clone();
        let mut c = Conversation::open(s.clone(), r, control.clone())?;
        fake.next([Answer::Text("visible plan reply")]);
        c.send_visible(
            "turn-1".into(),
            TurnInput::parse("visible first", "visible first\nPRIVATE_ATTACHMENT")?,
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        assert!(
            fake.log.lock()[0]["input"]
                .to_string()
                .contains("PRIVATE_ATTACHMENT")
        );
        c.select(gh, &g)?;
        assert_eq!(log.lock().len(), 2);
        let reply = c
            .send(
                "visible second",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(reply.answer, "visible github reply");
        assert_eq!(reply.reports.len(), 1);
        assert_eq!(
            c.record.github_last.as_ref().unwrap().tokens.input,
            Some(65)
        );
        assert_eq!(fake.log.lock().len(), 1);
        {
            let log = log.lock();
            let import = log
                .iter()
                .find(|m| m["method"] == "session.history.importConversation")
                .context("no import")?;
            assert_eq!(
                import["params"]["events"][0]["data"]["content"],
                "visible first"
            );
            assert_eq!(
                import["params"]["events"][1]["data"]["content"],
                "visible plan reply"
            );
            assert!(!serde_json::to_string(&*log)?.contains("PRIVATE_ATTACHMENT"));
            let create = log
                .iter()
                .find(|v| v["method"] == "session.create")
                .unwrap();
            assert!(create["params"]["provider"].is_null());
        }
        c.close().await;
        drop(c);
        let r = Record::load(home.path(), &id, &account)?;
        let mut c = Conversation::open(s.clone(), r, control)?;
        assert_eq!(c.selected()?.0, gh);
        c.select(chat, &p)?;
        c.send(
            "visible last",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        )
        .await?;
        let sent = fake.log.lock().last().unwrap()["input"].clone();
        for text in [
            "visible first",
            "visible plan reply",
            "visible second",
            "visible github reply",
            "visible last",
        ] {
            assert!(sent.to_string().contains(text));
        }
        assert!(!sent.to_string().contains("PRIVATE_ATTACHMENT"));
        assert_eq!(c.record.history.visible.len(), 3);
        assert_eq!(c.record.github_turns, 1);
        c.close().await;
        Ok(())
    })
    .await?;
    task.abort();
    Ok(())
}
