use crate::support;
use anyhow::{Context, Result};
use async_trait::async_trait;
use copilot_sdk::{
    Attachment, PermissionRequestData, PermissionRequestKind, RequestId, SessionId,
    handler::{PermissionHandler, PermissionResult},
};
use hydra_fusion_copilot::{
    agent::Controls,
    engine::{Conversation, Services, Source},
    events,
    storage::Record,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::{Answer, Fake, models};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Approvals(AtomicUsize);
#[async_trait]
impl PermissionHandler for Approvals {
    async fn handle(
        &self,
        _: SessionId,
        _: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        if data.kind == Some(PermissionRequestKind::Read) {
            return PermissionResult::approve_once();
        }
        if data.kind == Some(PermissionRequestKind::Write)
            && self.0.fetch_add(1, Ordering::SeqCst) == 0
        {
            return PermissionResult::approve_once();
        }
        PermissionResult::reject(None)
    }
}
async fn send(c: &mut Conversation, p: &str) -> Result<usize> {
    let (tx, mut rx) = events::channel();
    let t = c.send(p, vec![], tx, CancellationToken::new()).await?;
    let mut output = String::new();
    while let Ok(e) = rx.try_recv() {
        if let events::Event::Text(s) = e {
            output.push_str(&s);
        }
    }
    assert_eq!(output, t.answer);
    assert!(!output.is_empty());
    Ok(t.submitted)
}
fn patch(name: &str) -> Answer {
    Answer::Patch(format!(
        "*** Begin Patch\n*** Add File: {name}\n+approved-data\n*** End Patch"
    ))
}
#[tokio::test]
#[ignore = "requires pinned Windows runtime"]
async fn read_permission_only_allows_local_files() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    use hydra_fusion_copilot::permission::Terminal;
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("sample.txt");
    std::fs::write(&file, "marker-read")?;
    let outside = home.path().join("unrelated.txt");
    std::fs::write(&outside, "not permitted")?;
    let terminal = Arc::new({
        let mut t = Terminal::new(cwd.path().canonicalize()?, true);
        t.interactive = false;
        t
    });
    let controls = Controls {
        interactive: false,
        permissions: terminal.clone(),
        input: None,
        integration: hydra_fusion_copilot::agent::Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    };
    let fake = Arc::new(Fake::default());
    let models = models()?;
    let service = Arc::new(Services::offline(
        home.path(),
        cwd.path(),
        models.clone(),
        fake.clone(),
        6,
    ));
    support::checked(&service, async {
        let record = service.new_record(Source::ChatGpt, &models[0].profile("872k", "low")?)?;
        let mut a = Conversation::open(service.clone(), record, controls)?;
        for name in [file.display().to_string(), "sample.txt".to_string()] {
            fake.next([Answer::View(name), Answer::Text("read")]);
            assert_eq!(send(&mut a, "read").await?, 2);
            assert!(
                fake.log.lock().last().unwrap()["input"]
                    .to_string()
                    .contains("marker-read")
            );
            assert!(!terminal.take_denied());
        }
        fake.next([Answer::View(outside.display().to_string())]);
        let _ = send(&mut a, "outside").await;
        assert!(terminal.take_denied());
        let requests = fake.log.lock().len();
        assert!((5..=6).contains(&requests));
        assert!(
            !fake
                .log
                .lock()
                .iter()
                .any(|r| r["input"].to_string().contains("not permitted"))
        );
        a.close().await;
        Ok(())
    })
    .await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires Windows Copilot runtime"]
async fn native_execution_isolation_and_recovery() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let approvals = Arc::new(Approvals::default());
    let fake = Arc::new(Fake::default());
    let models = models()?;
    let service = Arc::new(Services::offline(
        home.path(),
        cwd.path(),
        models.clone(),
        fake.clone(),
        50,
    ));
    let controls = Controls {
        interactive: false,
        permissions: approvals.clone(),
        input: None,
        integration: Default::default(),
    };
    support::checked(&service,async{
    let open = |r| Conversation::open(service.clone(), r, controls.clone());
    let src = Source::ChatGpt;
    let mut a = open(service.new_record(src, &models[0].profile("272k", "low")?)?)?;
    let mut b = open(service.new_record(src, &models[0].profile("128k", "high")?)?)?;
    let id = a.record.id.clone();
    assert!(open(a.record.clone()).is_err());
    tokio::try_join!(send(&mut a, "first-a"), send(&mut b, "first-b"))?;
    assert_eq!(a.record.confirmed_budget, Some(255616));
    assert_eq!(b.record.confirmed_budget, Some(111616));
    let (ak, bk) = {
        let log = fake.log.lock();
        let key = |effort: &str| {
            log.iter()
                .find(|v| v["reasoning"]["effort"] == effort)
                .unwrap()["prompt_cache_key"]
                .clone()
        };
        (key("low"), key("high"))
    };
    assert_ne!(ak, bk);
    for (context, effort, budget) in [
        ("872k", "medium", 855616),
        ("128k", "auto", 111616),
        ("317k", "low", 300616),
        ("272k", "low", 255616),
    ] {
        a.select(src, &models[0].profile(context, effort)?)?;
        send(&mut a, "switch-a").await?;
        let last = fake.log.lock().last().unwrap().clone();
        assert_eq!(last["prompt_cache_key"], ak);
        assert_eq!(last["model"], "gpt-6.3-astra");
        assert_eq!(last["reasoning"].get("effort").is_none(), effort == "auto");
        assert_eq!(last["reasoning"]["summary"], "auto");
        assert_eq!(a.record.confirmed_budget, Some(budget));
        send(&mut b, "check-b").await?;
        assert_eq!(b.record.confirmed_budget, Some(111616));
        assert_eq!(fake.log.lock().last().unwrap()["prompt_cache_key"], bk);
    }
    let file = cwd.path().join("demo.txt");
    std::fs::write(&file, "marker-337")?;
    fake.next([
        Answer::View(file.display().to_string()),
        Answer::Text("read done"),
    ]);
    assert_eq!(send(&mut a, "read").await?, 2);
    let output = fake.log.lock().last().unwrap()["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "function_call_output")
        .cloned()
        .context("工具未回传")?;
    assert!(output.to_string().contains("marker-337"));
    fake.next([patch("approved.txt"), Answer::Text("done")]);
    assert_eq!(send(&mut a, "edit").await?, 2);
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("approved.txt"))?.trim(),
        "approved-data"
    );
    fake.next([patch("denied.txt")]);
    let n = fake.log.lock().len();
    let _=send(&mut a,"decline").await;
    // Depending on the runtime version the denial may produce a tool result.
    assert!((n+1..=n+2).contains(&fake.log.lock().len()));
    assert!(!cwd.path().join("denied.txt").exists());
    assert_eq!(approvals.0.load(Ordering::SeqCst), 2);
    a.close().await;
    drop(a);
    let account = &service.ready(src).unwrap().account;
    assert!(Record::load(home.path(), &id, "another-account").is_err());
    let mut a = open(Record::load(home.path(), &id, account)?)?;
    assert_eq!(
        a.record.total.as_ref().unwrap().cached,
        Some(1280 * a.record.responses as u64)
    );
    send(&mut a, "resume").await?;
    let last = fake.log.lock().last().unwrap().clone();
    assert!(last["input"].to_string().contains("first-a"));
    assert!(!last["input"].to_string().contains("first-b"));
    assert_eq!(last["prompt_cache_key"], ak);
    assert!(
        !a.record
            .last
            .as_ref()
            .unwrap()
            .prefix
            .contains("暂无上一轮")
    );
    use base64::{Engine, engine::general_purpose::STANDARD};
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let sample = cwd.path().join("pixel.png");
    std::fs::write(&sample, STANDARD.decode(png)?)?;
    fake.next([
        Answer::View(sample.display().to_string()),
        Answer::Text("saw image"),
    ]);
    assert_eq!(send(&mut a, "preview pixel.png").await?, 2);
    assert!(
        fake.log.lock().last().unwrap()["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["type"] == "function_call_output"
                    && item["output"]
                        .to_string()
                        .contains("data:image/png;base64,")
            }),
        "Copilot must return local images as input_image"
    );
    let attachment = Attachment::Blob {
        data: png.into(),
        mime_type: "image/png".into(),
        display_name: None,
    };
    a.send(
        "image",
        vec![attachment],
        events::channel().0,
        CancellationToken::new(),
    )
    .await?;
    assert!(
        fake.log.lock().last().unwrap()["input"]
            .to_string()
            .contains("data:image/png;base64,")
    );
    let old = a.record.history.native_session.clone();
    a.select(src, &models[0].profile("272k", "low")?)?;
    assert_eq!(a.record.history.native_session, old);
    assert_eq!(
        Record::load(home.path(), &id, account)?.selection.context,
        272000
    );
    // A completed tool followed by a broken response must not be run
    // again. The next user action should resume the same native session.
    let marker = cwd.path().join("recovery.txt");
    std::fs::write(&marker, "BEFORE-STREAM-BREAK")?;
    fake.next([Answer::View(marker.display().to_string()), Answer::Broken]);
    let n = fake.log.lock().len();
    let failure = send(&mut a, "check-recovery-file").await.unwrap_err();
    assert!(failure.to_string().contains("已保留 Copilot 会话"), "{failure}");
    assert_eq!(fake.log.lock().len(), n + 2);
    a.close().await;
    drop(a);
    let restored = Record::load(home.path(), &id, account)?;
    assert!(restored.history.visible.last().unwrap().interrupted);
    assert_eq!(restored.history.native_session, old);
    std::fs::write(&marker, "MUST-NOT-REREAD")?;
    let mut a = open(restored)?;
    assert_eq!(send(&mut a, "continue now").await?, 1);
    assert_eq!(a.record.history.native_session, old);
    let continued = fake.log.lock().last().unwrap()["input"].to_string();
    assert!(continued.contains("BEFORE-STREAM-BREAK"));
    assert!(!continued.contains("MUST-NOT-REREAD"));
    assert_eq!(continued.matches("check-recovery-file").count(), 1);
    for err in [
        Answer::Error("HTTP 400 · reasoning.effort"),
        Answer::Broken,
        Answer::Error("HTTP 401"),
        Answer::Error("network down"),
    ] {
        fake.next([err]);
        let n = fake.log.lock().len();
        assert!(send(&mut a, "err").await.is_err());
        assert_eq!(fake.log.lock().len(), n + 1);
    }
    fake.next([Answer::Slow]);
    let token = CancellationToken::new();
    let n = fake.log.lock().len();
    let (r, _) = tokio::join!(
        b.send("cancel", vec![], events::channel().0, token.clone()),
        async {
            tokio::time::timeout(Duration::from_secs(20), fake.waiting.notified())
                .await
                .unwrap();
            token.cancel()
        }
    );
    assert!(r.unwrap_err().is::<hydra_fusion_copilot::chat::Interrupted>());
    assert_eq!(fake.log.lock().len(), n + 1);
    fake.next([Answer::Error(
        "HTTP 429 subscription_sharing_usage_limit_exceeded",
    )]);
    assert!(send(&mut a, "quota").await.is_err());
    assert!(send(&mut b, "paused").await.is_err());
    assert_eq!(fake.log.lock().len(), n + 2);
    service.router().unwrap().reconnect();
    assert_eq!(send(&mut b, "manual resume").await?, 1);
    a.close().await;
    b.close().await;
    Ok(())
    }).await
}
