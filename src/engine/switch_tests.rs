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
) -> Result<()> {
    let mut sid = String::new();
    while let Ok(r) = read(&mut rx).await {
        let method = r["method"].as_str().context("missing method")?;
        let p = &r["params"];
        log.lock().push(r.clone());
        let mut end = None;
        let data = match method {
            "auth.getStatus" => {
                json!({"isAuthenticated":true,"authType":"user","login":"demo","host":"github.com"})
            }
            "models.list" => json!({"models":[
                {"id":"demo-1","name":"Example","capabilities":{"limits":{"max_context_window_tokens":128000},"supports":{"tool_calls":true}}},
                {"id":"disabled","name":"Disabled","policy":{"state":"disabled"},"capabilities":{}},
                {"id":"helper","name":"Helper","utility":true,"capabilities":{}}
            ]}),
            "session.create" | "session.resume" => {
                sid = p["sessionId"].as_str().context("session id")?.to_string();
                json!({"sessionId":sid,"workspacePath":"C:\\example"})
            }
            "session.history.importConversation" => {
                json!({"imported":2,"importedCount":2,"eventCount":2})
            }
            "session.sendAndWait" => {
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
            "session.disconnect" | "session.detach" | "session.abort" | "shutdown" => json!({}),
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
    let (write, rx) = duplex(64 * 1024);
    let (tx, read) = duplex(64 * 1024);
    let client = Client::from_streams(
        copilot_sdk::ClientMode::CodingAgent,
        read,
        write,
        home.path().into(),
    )?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let task = tokio::spawn(github_peer(rx, tx, log.clone()));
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
        let terminal = Arc::new(Terminal::default());
        let control = Controls {
            interactive: false,
            permissions: terminal,
            input: None,
            integration: Default::default(),
        };
        let chat = Source::ChatGpt;
        let gh = Source::Copilot;
        let r = s.new_record(chat, &p)?;
        let id = r.id.clone();
        let account = r.account.clone();
        let mut c = Conversation::open(s.clone(), r, control.clone())?;
        fake.next([Answer::Text("visible plan reply")]);
        c.send_visible(
            "turn-1".into(),
            "visible first",
            "visible first\nPRIVATE_ATTACHMENT",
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
