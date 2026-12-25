//! Production routing with the installed GitHub catalog. Only the subscription
//! inference transport is replaced with deterministic data, never the agent.
use super::*;
use crate::{
    agent::{Controls, Integration},
    events,
    permission::Terminal,
    router::Inference,
    support::{Answer, Fake, models},
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
#[cfg(feature = "fusion-preview")]
mod fusion_test;
mod patch_test;
mod standard_test;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires authorized read-only model catalog, all model calls are simulated"]
async fn authenticated_runtime_offline_inference() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("sample.txt");
    std::fs::write(&file, "marker-501")?;
    let fake = Arc::new(Fake::default());
    let models = models()?;
    let m = &models[0];
    let service = Services::offline(home.path(), cwd.path(), models.clone(), fake.clone(), 10);
    let s = Arc::new(service);
    let src = Source::ChatGpt;
    s.agent(&m.slug).await?;
    let t = Arc::new({
        let mut t = Terminal::new(cwd.path().canonicalize()?, true);
        t.interactive = false;
        t
    });
    let controls = Controls {
        interactive: true,
        permissions: t.clone(),
        input: Some(t),
        integration: Integration::default(),
    };
    let open = |r| Conversation::open(s.clone(), r, controls.clone());
    let account = &s.ready(src).unwrap().account;
    let run = async {
        let mut c = open(s.new_record(src, &m.profile("128k", "low")?)?)?;
        let id = c.record.id.clone();
        fake.next([
            Answer::View(file.display().to_string()),
            Answer::Text("NATIVE-OK"),
        ]);
        let a = c
            .send(
                "Use view to read sample.txt",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            a.answer == "NATIVE-OK" && a.submitted == 2 && a.reports.len() == 2,
            "incorrect native tool round-trip"
        );
        let key = {
            let log = fake.log.lock();
            ensure!(
                log.len() == 2 && log[1]["input"].to_string().contains("marker-501"),
                "missing tool output"
            );
            ensure!(
                log[0]["input"][0]["role"] == "developer",
                "system role not canonicalized"
            );
            let tools = log[0]["tools"][0]["tools"]
                .as_array()
                .context("missing native tools")?;
            ensure!(
                tools.len() > 1 && tools.iter().any(|v| v["name"] == "view"),
                "incomplete default catalog"
            );
            eprintln!(
                "SDK default tools {} · completion functions {:?}",
                tools.len(),
                tools
                    .iter()
                    .filter_map(|t| t["name"].as_str())
                    .filter(|n| n.contains("complete")
                        || n.contains("answer")
                        || n.contains("final")
                        || n.contains("intent"))
                    .collect::<Vec<_>>()
            );
            ensure!(
                log[0]["prompt_cache_key"] == log[1]["prompt_cache_key"],
                "unstable key"
            );
            log[0]["prompt_cache_key"].clone()
        };
        eprintln!(
            "SDK first budget {:?}, prefix {}",
            c.record.confirmed_budget, a.reports[1].prefix
        );
        ensure!(
            c.record.confirmed_budget == Some(111616),
            "unexpected initial budget"
        );
        c.select(src, &m.profile("272k", "medium")?)?;
        let b = c
            .send(
                "Follow-up",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        ensure!(b.answer == "OK" && b.submitted == 1, "follow-up failed");
        eprintln!(
            "SDK switched budget {:?}, prefix {}",
            c.record.confirmed_budget, b.reports[0].prefix
        );
        ensure!(
            c.record.confirmed_budget == Some(255616),
            "budget switch not applied"
        );
        c.close().await;
        drop(c);
        let mut c = open(Record::load(home.path(), &id, account)?)?;
        c.select(src, &m.profile("872k", "medium")?)?;
        let reply = c
            .send(
                "Resume",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        eprintln!(
            "SDK restored budget {:?}, prefix {}",
            c.record.confirmed_budget, reply.reports[0].prefix
        );
        ensure!(
            c.record.confirmed_budget == Some(855616),
            "resume lost budget"
        );
        {
            let log = fake.log.lock();
            ensure!(
                log.len() == 4 && log[2]["reasoning"]["effort"] == "medium",
                "incorrect request count or effort"
            );
            ensure!(
                log[3]["input"].to_string().contains("Follow-up"),
                "conversation not restored"
            );
            ensure!(
                log.iter().all(|v| v["prompt_cache_key"] == key),
                "cache key changed on resume"
            );
        }
        ensure!(
            c.record
                .native_context
                .as_ref()
                .is_some_and(|ctx| ctx.limit == 855616),
            "no native attribution after switching"
        );
        let original = c.record.history.native_session.clone();
        fake.next([Answer::Commentary("Working on example")]);
        let error = c
            .send(
                "test incomplete",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        ensure!(
            error.to_string().contains("empty_turn"),
            "no final was marked as a success"
        );
        ensure!(
            c.record.history.native_session == original
                && c.record
                    .history
                    .visible
                    .last()
                    .is_some_and(|x| x.incomplete),
            "lost native session after commentary"
        );
        let r = c
            .send(
                "continue example",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            r.answer == "OK" && c.record.history.native_session == original,
            "failed to continue the native session"
        );
        ensure!(
            fake.log.lock()[5]["input"]
                .to_string()
                .contains("test incomplete"),
            "lost tool context"
        );
        fake.next([Answer::Error(
            "HTTP 429 subscription_sharing_usage_limit_exceeded",
        )]);
        let error = c
            .send(
                "Test stop",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        ensure!(
            error
                .to_string()
                .contains("subscription_sharing_usage_limit_exceeded"),
            "quota failure was hidden"
        );
        ensure!(fake.log.lock().len() == 7, "unexpected retry");
        c.close().await;
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(120), run).await;
    s.shutdown().await;
    result?
}

/// Observe the official SDK's treatment of local tool images without sending
/// any image, prompt or file to a remote model.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires only SDK account metadata, model requests intercepted in memory"]
async fn native_image_history() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    use base64::Engine;
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let image = cwd.path().join("pixel.png");
    let text = cwd.path().join("marker.txt");
    std::fs::write(&image,base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")?)?;
    std::fs::write(&text, "ONLY-TOOL-READ")?;
    std::fs::write(cwd.path().join("unopened.txt"), "NEVER-SUBMIT-THIS-MARKER")?;
    let fake = Arc::new(Fake::default());
    let models = models()?;
    let profile = models[0].profile("872k", "low")?;
    let s = Arc::new(Services::offline(
        home.path(),
        cwd.path(),
        models,
        fake.clone(),
        8,
    ));
    let mut t = Terminal::new(cwd.path().canonicalize()?, true);
    t.interactive = false;
    let mut c = Conversation::open(
        s.clone(),
        s.new_record(Source::ChatGpt, &profile)?,
        Controls {
            interactive: true,
            permissions: Arc::new(t),
            input: None,
            integration: Integration {
                available_tools: Some(vec!["view".into()]),
                ..Default::default()
            },
        },
    )?;
    let run = async {
        fake.next([
            Answer::NarratedView(image.display().to_string()),
            Answer::View(text.display().to_string()),
            Answer::Text("CHECKED"),
            Answer::Text("DONE"),
        ]);
        for prompt in ["check pixel.png and marker.txt", "finish"] {
            c.send(
                prompt,
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        }
        c.close().await;
        let bodies = fake.log.lock();
        ensure!(bodies.len() == 4, "expected four calls");
        let outputs = fake.completed.lock();
        for i in [0, 1] {
            let delta = crate::plan::simulated_delta(&bodies[i], &outputs[i], &bodies[i + 1])
                .context("SDK image replay was not incremental")?;
            ensure!(
                delta.len() == 1 && delta[0]["type"] == "function_call_output",
                "expected only the latest tool result"
            );
            ensure!(
                delta[0].to_string().contains("data:image/") == (i == 0),
                "image should be sent only on the first tool result"
            );
        }
        for (index, b) in bodies.iter().enumerate() {
            let input = &b["input"];
            let raw = input.to_string();
            ensure!(
                !raw.contains("NEVER-SUBMIT-THIS-MARKER"),
                "unrequested file read"
            );
            let images = raw.matches("data:image/").count();
            let marker = raw.matches("ONLY-TOOL-READ").count();
            eprintln!(
                "SDK call {} · images {images} · read results {marker} · body {} B",
                index + 1,
                b.to_string().len()
            );
            for item in input
                .as_array()
                .into_iter()
                .flatten()
                .filter(|i| i.to_string().contains("data:image/"))
            {
                eprintln!(
                    "image carrier {} · role {} · id present {}",
                    item["type"],
                    item["role"],
                    item["call_id"].is_string()
                );
            }
            ensure!(
                images == usize::from(index > 0) && marker == usize::from(index > 1),
                "SDK tool history has changed"
            );
        }
        Ok(())
    };
    let result = tokio::time::timeout(Duration::from_secs(110), run).await;
    s.shutdown().await;
    result?
}

/// Preserve the native tool protocol and sequencing, replacing any auto-added
/// machine or editor context with a fixed synthetic test before transmission.
struct SampleOnly {
    plan: Plan,
    sample: String,
    hits: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl Inference for SampleOnly {
    async fn open(&self, mut body: Value) -> Result<crate::router::StreamBody> {
        use serde_json::json;
        let n = self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ensure!(n < 2, "unexpected request");
        ensure!(
            body["model"] == "gpt-6.3-astra" && body["reasoning"]["effort"] == "low",
            "wrong live profile"
        );
        let tools = body["tools"][0]["tools"]
            .as_array()
            .context("no tool set")?;
        ensure!(
            tools.len() == 1 && tools[0]["name"] == "view",
            "expected only view"
        );
        let prefix = (0..150)
            .map(|n| format!("Row {n} - fictional blue glass, paper stars, orange leaves.\n"))
            .collect::<String>();
        let task = format!(
            "Synthetic table for a test:\n{prefix}\nRead this temporary file using view exactly once: {}\nReply with the marker from that file and nothing else. Never access any other file.",
            self.sample
        );
        let input = body["input"].as_array_mut().context("missing input")?;
        let mut messages = 0;
        let last_user = input
            .iter()
            .rposition(|v| v["role"] == "user")
            .context("missing user")?;
        for (idx, item) in input.iter_mut().enumerate() {
            if item["type"] != "message" {
                continue;
            }
            let keys = item
                .as_object()
                .context("bad message")?
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            eprintln!("native message fields: {keys:?}");
            ensure!(
                keys.iter().all(|k| matches!(
                    k.as_str(),
                    "role" | "content" | "type" | "status" | "phase" | "id"
                )),
                "unrecognized native fields"
            );
            let sample = if idx == last_user {
                &task
            } else {
                "This is a synthetic test. Use only the provided view tool as requested."
            };
            if let Some(parts) = item["content"].as_array_mut() {
                for (i, part) in parts.iter_mut().enumerate() {
                    let keys = part
                        .as_object()
                        .context("bad part")?
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>();
                    if i == 0 {
                        eprintln!("native content fields: {keys:?}");
                    }
                    ensure!(
                        keys.iter().all(|k| matches!(k.as_str(), "type" | "text"))
                            && part["type"] == "input_text",
                        "unrecognized content fields"
                    );
                    part["text"] = json!(if i == 0 { sample } else { "Synthetic." });
                }
            } else {
                ensure!(item["content"].is_string(), "unknown content");
                item["content"] = json!(sample);
            }
            messages += 1;
        }
        ensure!(
            messages > 0 && input.len() == messages + n * 2,
            "unexpected extra item"
        );
        if n == 1 {
            let call = input
                .iter()
                .find(|v| v["type"] == "function_call")
                .context("missing call")?;
            ensure!(call["name"] == "view", "unexpected tool");
            let args: Value =
                serde_json::from_str(call["arguments"].as_str().context("missing arguments")?)?;
            ensure!(args["path"] == self.sample, "not the isolated file");
            let reply = input
                .iter()
                .find(|v| v["type"] == "function_call_output")
                .context("missing result")?;
            ensure!(
                reply["call_id"] == call["call_id"]
                    && reply["output"].to_string().contains("AMBER-842"),
                "wrong result"
            );
            let reply = input
                .iter_mut()
                .find(|v| v["type"] == "function_call_output")
                .unwrap();
            if let Some(parts) = reply["output"].as_array_mut() {
                for part in parts {
                    *part = json!({"type":"input_text","text":"AMBER-842"});
                }
            } else {
                reply["output"] = json!("AMBER-842");
            }
        }
        body.as_object_mut().unwrap().remove("instructions");
        self.plan.open(body).await
    }
}

/// No Copilot session, project files or local tools. Observe only counts and
/// timings; an upstream model is allowed to return no summary at all.
#[tokio::test]
#[ignore = "explicit authorization required for one ChatGPT request"]
async fn live_summary() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("one-summary-request") {
        return Ok(());
    }
    let root =
        std::path::PathBuf::from(std::env::var_os("C3_HOME").context("missing isolated account")?);
    ensure!(root.is_absolute(), "absolute account path required");
    let net = crate::auth::client()?;
    let plan = Plan::new(Auth::new(&root, "default", net.clone())?, net)?;
    let models = plan.models().await?;
    let p = crate::catalog::find(&models, "gpt-6.3-astra")?.profile("272k", "medium")?;
    eprintln!("public summary enabled: {}", p.supports_summary);
    let account = plan.account().to_owned();
    struct Detailed(Plan);
    #[async_trait::async_trait]
    impl Inference for Detailed {
        async fn open(&self, mut body: Value) -> Result<crate::router::StreamBody> {
            ensure!(
                body["reasoning"]["summary"].is_string(),
                "summary unsupported"
            );
            body["reasoning"]["summary"] = "detailed".into();
            self.0.open(body).await
        }
    }
    let router = Router::new(&account, Some(Arc::new(Detailed(plan))), 1);
    let req = serde_json::json!({"model":p.selected.model,"stream":true,"input":[
        {"role":"developer","type":"message","content":[{"type":"input_text","text":crate::agent::PUBLIC_PROGRESS}]},
        {"role":"user","type":"message","content":[{"type":"input_text","text":
            "虚构车间里有三台相同的打印机，各个打印任务需要 28、26、24、22、19、17、15、12、10、8、6、4 分钟，每个任务不可拆分，每台机器同时只能执行一个任务。找出最短总工期，验证方案与下界。最终只回复分钟数和三台机器的任务列表。"}]}]});
    let prepared = router.prepare(
        &p,
        &uuid::Uuid::new_v4().to_string(),
        req,
        &crate::router::Branch {
            name: "main".into(),
            ..Default::default()
        },
    )?;
    router.reserve()?;
    let mut dl = prepared.open().await?;
    let (tx, mut rx) = events::channel();
    let (mut periods, mut bytes, mut stamp) = (0, 0, None);
    let mut chinese = 0;
    let start = std::time::Instant::now();
    while dl.read(&tx, true).await?.is_some() {
        while let Ok(event) = rx.try_recv() {
            match event {
                events::Event::Thinking => periods += 1,
                events::Event::Summary(s) => {
                    bytes += s.len();
                    chinese += s
                        .chars()
                        .filter(|c| matches!(*c, '\u{3400}'..='\u{9fff}'))
                        .count();
                    stamp.get_or_insert(start.elapsed().as_millis());
                }
                _ => (),
            }
        }
    }
    let report = dl.monitor.finish()?;
    eprintln!(
        "thinking intervals {periods}, public summary bytes {bytes}, Han characters {chinese}, first summary ms {stamp:?}\n{report}"
    );
    ensure!(dl.monitor.has_answer(), "missing final response");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "explicit ChatGPT subscription authorization required for two synthetic requests"]
async fn live_native_agent() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("two-chatgpt-requests") {
        return Ok(());
    }
    let root =
        std::path::PathBuf::from(std::env::var_os("C3_HOME").context("missing isolated account")?);
    ensure!(root.is_absolute(), "absolute account path required");
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("sample.txt");
    std::fs::write(&file, "AMBER-842")?;
    let net = crate::auth::client()?;
    let auth = Auth::new(&root, "default", net.clone())?;
    let plan = Plan::new(auth, net)?;
    let account = plan.account().to_owned();
    let models = plan.models().await?;
    let profile = crate::catalog::find(&models, "gpt-6.3-astra")?.profile("272k", "low")?;
    let sample = Arc::new(SampleOnly {
        plan,
        sample: file.to_string_lossy().into_owned(),
        hits: Default::default(),
    });
    let router = Arc::new(Router::new(&account, Some(sample), 2));
    let mut service = Services::new(home.path(), cwd.path(), None, 2);
    service.plans = OnceCell::new_with(Some((Catalog { account, models }, router)));
    let service = Arc::new(service);
    service.agent(&profile.selected.model).await?;
    let t = Arc::new({
        let mut t = Terminal::new(cwd.path().canonicalize()?, true);
        t.interactive = false;
        t
    });
    let controls = Controls {
        interactive: true,
        permissions: t.clone(),
        input: Some(t),
        integration: Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    };
    let mut c = Conversation::open(
        service.clone(),
        service.new_record(Source::ChatGpt, &profile)?,
        controls,
    )?;
    let (tx, mut rx) = events::channel();
    let result = tokio::time::timeout(
        Duration::from_secs(120),
        c.send(
            "Read the file sample.txt using view once and report its marker.",
            vec![],
            tx,
            CancellationToken::new(),
        ),
    )
    .await;
    c.close().await;
    service.shutdown().await;
    let mut streamed = [0usize; 3];
    while let Ok(event) = rx.try_recv() {
        match event {
            events::Event::Thinking => streamed[0] += 1,
            events::Event::Summary(s) => streamed[1] += s.len(),
            events::Event::ToolInput { .. } => streamed[2] += 1,
            _ => (),
        }
    }
    eprintln!("thinking intervals / public summary bytes / tool updates: {streamed:?}");
    let turn = result??;
    ensure!(turn.answer.trim() == "AMBER-842", "incorrect final marker");
    ensure!(
        turn.submitted == 2 && turn.reports.len() == 2,
        "unexpected tool count"
    );
    eprintln!(
        "live success · native Copilot · tools {} ms · SDK budget {:?}",
        turn.tool_ms, c.record.confirmed_budget
    );
    for r in turn.reports {
        eprintln!("{r}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires read-only official SDK model metadata, no remote model traffic"]
async fn native_compaction() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("metadata-only") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let file = cwd.path().join("sample.txt");
    std::fs::write(&file, "marker-814")?;
    let fake = Arc::new(Fake::default());
    let models = models()?;
    let p = models[0].profile("32k", "low")?;
    let s = Arc::new(Services::offline(
        home.path(),
        cwd.path(),
        models,
        fake.clone(),
        30,
    ));
    let mut t = Terminal::new(cwd.path().canonicalize()?, true);
    t.interactive = false;
    let controls = Controls {
        interactive: true,
        permissions: Arc::new(t),
        input: None,
        integration: Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    };
    let mut c = Conversation::open(s.clone(), s.new_record(Source::ChatGpt, &p)?, controls)?;
    let run = async {
        let mut count = 0;
        for i in 0..9 {
            let prompt = format!("Example {i} {}", " sample marker".repeat(1600));
            c.send(
                &prompt,
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
            let details = c
                .record
                .native_context
                .as_ref()
                .context("no context data")?;
            count = details.compactions;
            eprintln!("turn {i} · {details} · requests {}", fake.log.lock().len());
            ensure!(
                c.record.requests == fake.log.lock().len(),
                "missed background model request"
            );
            if count > 0 {
                break;
            }
        }
        ensure!(count > 0, "no automatic compaction");
        fake.next([
            Answer::View(file.display().to_string()),
            Answer::Text("AFTER-COMPACTION"),
        ]);
        let result = c
            .send(
                "Read sample.txt",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            result.answer == "AFTER-COMPACTION",
            "tool continuation failed"
        );
        ensure!(
            fake.log.lock().last().unwrap()["input"]
                .to_string()
                .contains("marker-814"),
            "tool result missing"
        );
        let n = c.record.history.visible.len();
        let old = c.record.history.native_session.clone();
        let report = c
            .send(
                "/compact",
                vec![],
                events::channel().0,
                CancellationToken::new(),
            )
            .await?;
        eprintln!("{}", report.answer);
        ensure!(
            old == c.record.history.native_session && n == c.record.history.visible.len(),
            "compression reset the history"
        );
        ensure!(
            report.answer.contains("已压缩"),
            "manual compression did not complete"
        );
        let log = fake.log.lock();
        let main = crate::wire::cache_key(&c.record.account, &c.record.id, "main");
        let summary = crate::wire::cache_key(&c.record.account, &c.record.id, "compaction");
        ensure!(
            log.iter()
                .filter(|v| v["prompt_cache_key"] == summary)
                .count()
                >= 2,
            "missing summary request"
        );
        ensure!(
            log.iter()
                .all(|v| v["prompt_cache_key"] == main || v["prompt_cache_key"] == summary),
            "unexpected cache branch"
        );
        ensure!(c.record.requests == log.len(), "missed compression request");
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(110), run).await;
    c.close().await;
    s.shutdown().await;
    result?
}
