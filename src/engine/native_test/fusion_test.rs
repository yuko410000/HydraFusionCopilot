//! Signed-in Runtime, synthetic input only. The fixtures have no network
//! inference backend. The live canary requires a distinct, explicit opt-in.
use super::*;
use crate::events::Event;
use serde_json::json;

const TASK: &str = "Refactor the clamp helper across math.js, renderer.js and controls.js. Keep the API stable, handle reversed bounds and NaN, add regression tests and review the change for edge cases. Existing code: function clamp(x,lo,hi){return Math.max(hi,Math.min(lo,x))}";
const DRAFT: &str = "// sample_clamp_v1\nfunction clamp(x,lo,hi){return Math.max(lo,Math.min(hi,x))}\nclamp(-1,0,1)===0; clamp(2,0,1)===1;";
const REPAIRED: &str = "// sample_clamp_v2\nfunction clamp(x,lo,hi){if(lo>hi)[lo,hi]=[hi,lo];return Math.max(lo,Math.min(hi,x))}\nclamp(5,9,1)===5; Number.isNaN(clamp(NaN,0,1));";

fn fixtures() -> Result<Vec<crate::catalog::Model>> {
    let mut models = Vec::new();
    for id in ["gpt-6.2-sol", "gpt-6-luna", "gpt-6.3-astra"] {
        let mut m = super::models()?.remove(0);
        m.slug = id.into();
        models.push(m);
    }
    crate::fusion::advertise(
        &mut models,
        &json!({"tiers":[{"fusionTier":"high","status":{"enabled":true}}]}),
    );
    Ok(models)
}

async fn run_case(live: bool, reject: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    ensure!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()?
            .success()
    );
    let fake = Arc::new(Fake::default());
    let services = if live {
        let root =
            PathBuf::from(std::env::var_os("C3_HOME").context("isolated test home required")?);
        ensure!(root.is_absolute());
        let account = Auth::new(&root, "default", crate::auth::client()?)?;
        Services::new(state.path(), dir.path(), Some(account), 3)
    } else {
        fake.next([
            Answer::Text(DRAFT),
            Answer::Text(if reject {
                r#"{"score":1,"rationale":"The reversed bounds case is missing."}"#
            } else {
                r#"{"score":5,"rationale":"Accepted fixture."}"#
            }),
            Answer::Text(REPAIRED),
        ]);
        Services::offline(state.path(), dir.path(), fixtures()?, fake.clone(), 3)
    };
    let services = Arc::new(services);
    let result = check_case(&services, &fake, live, reject).await;
    services.shutdown().await;
    result
}

async fn check_case(services: &Arc<Services>, fake: &Fake, live: bool, reject: bool) -> Result<()> {
    let profile =
        services
            .catalog(Source::ChatGpt)
            .await?
            .choose(Some("@fusion-high"), None, None)?;
    let t = Arc::new(Terminal::new(services.cwd.canonicalize()?, false));
    let controls = Controls {
        interactive: false,
        permissions: t,
        input: None,
        integration: Integration {
            available_tools: Some(vec![]),
            ..Default::default()
        },
    };
    let mut c = Conversation::open(
        services.clone(),
        services.new_record(Source::ChatGpt, &profile)?,
        controls,
    )?;
    let (tx, mut rx) = events::channel();
    let sent = tokio::time::timeout(
        Duration::from_secs(250),
        c.send(TASK, vec![], tx, CancellationToken::new()),
    )
    .await;
    c.close().await;
    let mut lines = String::new();
    let mut usage = 0;
    let mut tools = 0;
    let mut review = false;
    let mut resumed = false;
    while let Ok(e) = rx.try_recv() {
        match e {
            Event::Activity(s) if s.starts_with("Fusion") => {
                eprintln!("{s}");
                review |= s.contains("审查");
            }
            Event::Text(s) => {
                resumed |= s.contains("已重新编排并完成");
                lines.push_str(&s);
            }
            Event::Usage { report, .. } => {
                usage += 1;
                eprintln!("phase {usage}  {report}");
            }
            Event::ToolStart { .. } | Event::ToolInput { .. } => tools += 1,
            _ => (),
        }
    }
    let (count, _) = services.router().context("missing router")?.counts();
    eprintln!(
        "live={live} requests={count} reports={usage} tools={tools} review={review} successor={resumed}"
    );
    let turn = sent??;
    ensure!(review && tools == 0 && (2..=3).contains(&count));
    ensure!(
        count == usage && count == turn.submitted && count == turn.reports.len(),
        "Fusion request accounting mismatch"
    );
    let visible = &c.record.history.visible;
    ensure!(lines.ends_with(&turn.answer) && visible.len() == 1);
    ensure!(
        visible[0].prompt == TASK && visible[0].answer == turn.answer,
        "wrong visible transcript"
    );
    if !live {
        ensure!(
            resumed == reject && turn.answer == if reject { REPAIRED } else { DRAFT },
            "unexpected output"
        );
        let log = fake.log.lock();
        ensure!(
            log.len() == count
                && log[0]["model"] == "gpt-6.2-sol"
                && log[1]["model"] == "gpt-6-luna"
        );
        ensure!(log[1]["input"].to_string().contains("sample_clamp_v1"));
        ensure!(log[0]["prompt_cache_key"] != log[1]["prompt_cache_key"]);
        if reject {
            ensure!(
                !lines.contains("sample_clamp_v1")
                    && count == 3
                    && log[2]["input"].to_string().contains("sample_clamp_v1")
            );
        }
    } else {
        let text = turn.answer.to_lowercase();
        let bounds = text.contains("min") && text.contains("max");
        let tests = text.contains("test") || text.contains("assert") || text.contains("测试");
        eprintln!(
            "live answer chars={} clamp={} minmax={} nan={} tests={}",
            turn.answer.chars().count(),
            text.contains("clamp"),
            bounds,
            text.contains("nan"),
            tests
        );
        ensure!(
            text.contains("clamp") && text.contains("nan") && bounds && tests,
            "incomplete sample answer"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real GitHub routing, simulated GPT responses"]
async fn native_fusion_replan() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    run_case(false, true).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real GitHub routing, simulated GPT responses"]
async fn native_fusion_accept() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    run_case(false, false).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires explicit authorization for up to three subscription requests"]
async fn native_fusion_live() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-live-three") {
        return Ok(());
    }
    run_case(true, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real GitHub routing, local AHP and simulated model responses"]
async fn native_fusion_host() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    fake.next([
        Answer::Text(DRAFT),
        Answer::Text(r#"{"score":1,"rationale":"REVIEW_ONLY"}"#),
        Answer::Text(REPAIRED),
        Answer::Text("REGULAR_OK"),
    ]);
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        fixtures()?,
        fake.clone(),
        4,
    ));
    crate::support::checked(
        &svc,
        crate::support::agent_host::fusion_round_trip(svc.clone(), TASK),
    )
    .await?;
    let log = fake.log.lock();
    ensure!(log.len() == 4 && log[3]["model"] == "gpt-6.3-astra");
    let next = log[3]["input"].to_string();
    ensure!(
        next.contains("sample_clamp_v2")
            && !next.contains("sample_clamp_v1")
            && !next.contains("REVIEW_ONLY")
            && !next.contains("Available alternatives:")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real GitHub routing, local fixture, read-only temporary file"]
async fn native_fusion_tools() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let file = dir.path().join("math.js");
    std::fs::write(&file, "// TOOL_CHECK_5912")?;
    let fake = Arc::new(Fake::default());
    fake.next([
        Answer::View(file.display().to_string()),
        Answer::Text(DRAFT),
        Answer::Text(r#"{"score":1,"rationale":"The reversed bounds case is missing."}"#),
        Answer::Text(REPAIRED),
        Answer::Text("SECOND_OK"),
        Answer::Text(r#"{"score":5,"rationale":"Verified."}"#),
    ]);
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        fixtures()?,
        fake.clone(),
        6,
    ));
    let run = async {
        let p = svc
            .catalog(Source::ChatGpt)
            .await?
            .choose(Some("@fusion-high"), None, None)?;
        let mut permission = Terminal::new(dir.path().canonicalize()?, true);
        permission.interactive = false;
        let controls = Controls {
            interactive: false,
            permissions: Arc::new(permission),
            input: None,
            integration: Integration {
                available_tools: Some(vec!["view".into()]),
                ..Default::default()
            },
        };
        let mut c =
            Conversation::open(svc.clone(), svc.new_record(Source::ChatGpt, &p)?, controls)?;
        let id = c.record.id.clone();
        let mut native = None;
        for (index, prompt) in [TASK, "Which edge case was missed? Answer in one line."]
            .iter()
            .enumerate()
        {
            let (tx, mut rx) = events::channel();
            let res = tokio::time::timeout(
                Duration::from_secs(80),
                c.send(prompt, vec![], tx, CancellationToken::new()),
            )
            .await?;
            let mut reads = std::collections::HashSet::new();
            let mut completed = std::collections::HashSet::new();
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    Event::Activity(s) if s.starts_with("Fusion") => eprintln!("{s}"),
                    Event::ToolStart { id, name } => {
                        ensure!(name == "view" && !id.is_empty());
                        ensure!(reads.insert(id), "duplicate tool start");
                    }
                    Event::ToolEnd { id, ok, .. } => {
                        ensure!(
                            ok && completed.insert(id),
                            "failed or duplicated tool result"
                        );
                    }
                    _ => (),
                }
            }
            let count = reads.len();
            ensure!(reads == completed, "unmatched tool records");
            eprintln!(
                "tool test pass={} tools={count} submitted={}",
                index + 1,
                svc.router().unwrap().counts().0
            );
            let turn = res?;
            if index == 0 {
                ensure!(
                    count == 1 && turn.submitted == 4 && turn.answer == REPAIRED,
                    "expected one read before review and a successful successor"
                );
                let log = fake.log.lock();
                ensure!(
                    log[0]["model"] == log[1]["model"]
                        && log[1]["input"].to_string().contains("TOOL_CHECK_5912")
                );
                ensure!(
                    log[0]["prompt_cache_key"] == log[1]["prompt_cache_key"]
                        && log[1]["prompt_cache_key"] != log[2]["prompt_cache_key"]
                );
                native = c.record.history.native_session.clone();
            } else {
                ensure!(
                    turn.answer == "SECOND_OK"
                        && c.record.history.visible.len() == 2
                        && c.record.history.native_session == native
                        && c.record.id == id,
                    "same-session continuation failed"
                );
            }
        }
        c.close().await;
        Ok(())
    }
    .await;
    svc.shutdown().await;
    run
}
