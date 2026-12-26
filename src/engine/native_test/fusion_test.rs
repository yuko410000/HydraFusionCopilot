//! Signed-in Runtime, synthetic input only. The fixtures have no network
//! inference backend. The live canary requires a distinct, explicit opt-in.
use super::*;
use crate::events::Event;
use crate::support::agent_host::{FusionCase, fusion_round_trip};
use serde_json::json;

const TASK: &str = "Refactor the clamp helper across math.js, renderer.js and controls.js. Keep the API stable, handle reversed bounds and NaN, add regression tests and review the change for edge cases. Existing code: function clamp(x,lo,hi){return Math.max(hi,Math.min(lo,x))}";
const DRAFT: &str = "// sample_clamp_v1\nfunction clamp(x,lo,hi){return Math.max(lo,Math.min(hi,x))}\nclamp(-1,0,1)===0; clamp(2,0,1)===1;";
const REPAIRED: &str = "// sample_clamp_v2\nfunction clamp(x,lo,hi){if(lo>hi)[lo,hi]=[hi,lo];return Math.max(lo,Math.min(hi,x))}\nclamp(5,9,1)===5; Number.isNaN(clamp(NaN,0,1));";

fn fixtures() -> Result<Vec<crate::catalog::Model>> {
    let mut models = Vec::new();
    for id in ["gpt-6.2-sol", "gpt-6-luna", "gpt-6.3-astra"] {
        let mut m = super::models()?.remove(0);
        m.slug = id.into();
        m.supports_verbosity = true;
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
            let review = "The reversed bounds case is missing.";
            ensure!(
                !lines.contains("sample_clamp_v1")
                    && count == 3
                    && log[2]["input"].to_string().contains("sample_clamp_v1")
                    && log[2]["input"].to_string().matches(review).count() == 1
                    && !lines.contains(review)
                    && !c.record.history.import().to_string().contains(review)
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
    host_case(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "agent host must publish only the independently reviewed answer"]
async fn native_fusion_reviewed_host() -> Result<()> {
    host_case(true).await
}

async fn host_case(reviewed: bool) -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    if reviewed {
        fake.next([
            Answer::Text(ANSWER),
            Answer::Text(r#"{"score":5,"rationale":"ACCEPT_ONLY"}"#),
        ]);
    } else {
        fake.next([
            Answer::Text(DRAFT),
            Answer::Text(r#"{"score":1,"rationale":"REVIEW_ONLY"}"#),
            Answer::Text(REPAIRED),
        ]);
    }
    fake.next([Answer::Text("REGULAR_OK")]);
    let count = if reviewed { 3 } else { 4 };
    let mode = if reviewed {
        FusionCase::Reviewed
    } else {
        FusionCase::High
    };
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        fixtures()?,
        fake.clone(),
        count,
    ));
    crate::support::checked(
        &svc,
        fusion_round_trip(svc.clone(), if reviewed { MAP } else { TASK }, mode),
    )
    .await?;
    let log = fake.log.lock();
    ensure!(log.len() == count && log[count - 1]["model"] == "gpt-6.3-astra");
    if reviewed {
        ensure!(
            log[0]["model"] == "gpt-6.2-sol"
                && log[1]["model"] == "gpt-6-luna"
                && log[1]["input"].to_string().contains(ANSWER)
        );
    } else {
        ensure!(log[2]["input"].to_string().matches("REVIEW_ONLY").count() == 1);
    }
    let next = log[count - 1]["input"].to_string();
    ensure!(
        next.contains(if reviewed { ANSWER } else { "sample_clamp_v2" })
            && !next.contains("sample_clamp_v1")
            && !next.contains("REVIEW_ONLY")
            && !next.contains("ACCEPT_ONLY")
            && !next.contains("Available alternatives:")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real GitHub routing, local fixture, read-only temporary file"]
async fn native_fusion_tools() -> Result<()> {
    check_tools(false).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "native reviewed turn with synthetic responses and a temporary file"]
async fn native_fusion_reviewed_tools() -> Result<()> {
    check_tools(true).await
}
async fn check_tools(reviewed: bool) -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let file = dir.path().join("math.js");
    std::fs::write(&file, "// TOOL_CHECK_5912")?;
    let fake = Arc::new(Fake::default());
    fake.next([Answer::View(file.display().to_string())]);
    if reviewed {
        fake.next([
            Answer::Text(REPAIRED),
            Answer::Text(r#"{"score":5,"rationale":"Verified."}"#),
        ]);
    } else {
        fake.next([
            Answer::Text(DRAFT),
            Answer::Text(r#"{"score":1,"rationale":"The reversed bounds case is missing."}"#),
            Answer::Text(REPAIRED),
        ]);
    }
    fake.next([
        Answer::Text("SECOND_OK"),
        Answer::Text(r#"{"score":5,"rationale":"Verified."}"#),
    ]);
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        fixtures()?,
        fake.clone(),
        6 - usize::from(reviewed),
    ));
    let run = async {
        let p = svc.catalog(Source::ChatGpt).await?.choose(
            Some(if reviewed {
                "@fusion-reviewed"
            } else {
                "@fusion-high"
            }),
            None,
            None,
        )?;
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
                    count == 1
                        && turn.submitted == 4 - usize::from(reviewed)
                        && turn.answer == REPAIRED,
                    "expected one read and one final response"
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
                if reviewed {
                    ensure!(
                        log[2]["model"] == "gpt-6-luna"
                            && log[2]["input"].to_string().contains("sample_clamp_v2")
                    );
                } else {
                    ensure!(
                        log[3]["input"]
                            .to_string()
                            .matches("The reversed bounds case is missing.")
                            .count()
                            == 1
                    );
                }
                native = c.record.history.native_session.clone();
            } else {
                ensure!(
                    turn.answer == "SECOND_OK"
                        && count == 0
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

const MAP: &str =
    "What does the JavaScript Array.map() method return? Answer in a single sentence.";
const ILLUSTRATION: &str = "做一个 HTML，用内联 SVG 绘制一只小企鹅骑独轮车的 2D 动画。脚要踩踏板，车轮要转动，身体要保持平衡。网页可以直接打开，不用外部资源。";
const ANSWER: &str = "It returns a new array of the callback results.";

#[tokio::test]
#[ignore = "read only the authorized subscription model catalog, no inference"]
async fn native_fusion_catalog() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-catalog-only") {
        return Ok(());
    }
    let home =
        PathBuf::from(std::env::var_os("C3_HOME").context("isolated authorization required")?);
    ensure!(home.is_absolute());
    let account = Auth::new(&home, "default", crate::auth::client()?)?;
    let models = crate::plan::Plan::new(account, crate::auth::client()?)?
        .models()
        .await?;
    for id in ["gpt-6-luna", "gpt-6.2-sol", "gpt-6.3-astra"] {
        if let Some(model) = models.iter().find(|m| m.slug == id) {
            eprintln!(
                "{id} support_verbosity={} summary={}",
                model.supports_verbosity, model.supports_summary
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "AHP native escalation after a completed Single, simulated replies"]
async fn native_fusion_review_host() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    fake.next([
        Answer::Text("FIRST_RESPONSE"),
        Answer::Text("REVIEWED_RESPONSE"),
        Answer::Text(r#"{"score":5,"rationale":"REVIEW_ONLY"}"#),
        Answer::Text("REGULAR_OK"),
    ]);
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        pool_fixture()?,
        fake.clone(),
        4,
    ));
    crate::support::checked(
        &svc,
        fusion_round_trip(svc.clone(), MAP, FusionCase::Review),
    )
    .await?;
    let log = fake.log.lock();
    ensure!(
        log.len() == 4
            && log[0]["model"] == "gpt-6-luna"
            && log[1]["model"] == "gpt-6.2-sol"
            && log[2]["model"] == "gpt-6-luna"
            && log[3]["model"] == "gpt-6.3-astra"
    );
    ensure!(log[..3].iter().all(|r| r["text"]["verbosity"] == "low"));
    let next = log[3]["input"].to_string();
    ensure!(
        next.contains("FIRST_RESPONSE")
            && next.contains("REVIEWED_RESPONSE")
            && !next.contains("REVIEW_ONLY")
    );
    Ok(())
}

async fn manual_review(reject: bool, live: bool) -> Result<()> {
    let mode = std::env::var("C3_NATIVE_TEST").unwrap_or_default();
    let repair = matches!(
        mode.as_str(),
        "fusion-review-four" | "fusion-review-repair-dry"
    );
    let cap = if repair { 4 } else { 3 };
    if (live && !matches!(mode.as_str(), "fusion-review-three" | "fusion-review-four"))
        || (!live
            && !matches!(
                mode.as_str(),
                "fusion-fixture" | "fusion-review-dry" | "fusion-review-repair-dry"
            ))
    {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    let initial = "The result is an array.";
    fake.next([
        Answer::Text(initial),
        Answer::Text(if reject {
            "It changes the input array."
        } else {
            ANSWER
        }),
        Answer::Text(if reject {
            r#"{"score":1,"rationale":"Return a new array. REVIEW-021.\nCheck \"a.map(x => x)\" and a.length > 0 && b < 2. Literal &gt;."}"#
        } else {
            r#"{"score":5,"rationale":"Verified."}"#
        }),
    ]);
    if reject {
        fake.next([Answer::Text(ANSWER)]);
    }
    let svc = Arc::new(if live {
        let home =
            PathBuf::from(std::env::var_os("C3_HOME").context("isolated authorization required")?);
        ensure!(home.is_absolute() && !reject);
        let auth = Auth::new(&home, "default", crate::auth::client()?)?;
        Services::new(state.path(), dir.path(), Some(auth), cap)
    } else {
        Services::offline(
            state.path(),
            dir.path(),
            pool_fixture()?,
            fake.clone(),
            if mode == "fusion-fixture" { 6 } else { cap },
        )
    });
    let run = async {
        let p = svc
            .catalog(Source::ChatGpt)
            .await?
            .choose(Some("@fusion-high"), None, None)?;
        let controls = Controls {
            interactive: false,
            permissions: Arc::new(Terminal::new(dir.path().canonicalize()?, false)),
            input: None,
            integration: Integration {
                available_tools: Some(vec![]),
                ..Default::default()
            },
        };
        let mut c =
            Conversation::open(svc.clone(), svc.new_record(Source::ChatGpt, &p)?, controls)?;
        let mut prior = None;
        for (n, q) in [MAP, "/escalate"].into_iter().enumerate() {
            let (tx, mut rx) = events::channel();
            let res = tokio::time::timeout(
                Duration::from_secs(70),
                c.send(q, vec![], tx, CancellationToken::new()),
            )
            .await?;
            let (mut routed, mut usages) = (0usize, 0usize);
            let mut shown = String::new();
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    Event::Activity(s) if s.contains("Fusion") => {
                        routed += usize::from(s.contains("请求 GitHub Fusion 分配模型"));
                        eprintln!("{s}");
                    }
                    Event::Usage { report, .. } => {
                        usages += 1;
                        if live {
                            eprintln!("{report}");
                        }
                    }
                    Event::Text(t) => shown.push_str(&t),
                    Event::ToolStart { .. } | Event::ToolInput { .. } => {
                        anyhow::bail!("unexpected tool")
                    }
                    _ => (),
                }
            }
            eprintln!(
                "manual turn={n} routes={routed} calls={usages} offer={}",
                shown.contains("/escalate")
            );
            let turn = res?;
            ensure!(turn.submitted == usages && turn.reports.len() == usages);
            if live {
                let output = turn.answer.to_lowercase();
                let array = output.contains("array") || output.contains("数组");
                eprintln!(
                    "live review turn={n} answer chars={} array={array} usage={:?}",
                    output.chars().count(),
                    svc.router().unwrap().counts()
                );
                ensure!(array && shown.ends_with(&turn.answer));
                if n == 0 {
                    ensure!(routed == 1 && usages == 1 && shown.contains("/escalate"));
                    prior = c.record.history.native_session.clone();
                } else {
                    let accepted = routed == 0
                        && usages == 2
                        && shown.contains("cascade")
                        && shown.contains("预设升级");
                    let repaired = repair
                        && routed == 1
                        && usages == 3
                        && shown.contains("single")
                        && shown.contains("重新编排")
                        && turn
                            .reports
                            .last()
                            .and_then(|report| report.fusion_stage.as_deref())
                            .is_some_and(|s| s.contains("已带审查意见"));
                    eprintln!(
                        "native cascade completed={accepted} verified replan completed={repaired}"
                    );
                    ensure!(
                        prior.is_some()
                            && c.record.history.native_session == prior
                            && (accepted || repaired)
                            && c.record.history.visible.len() == 2
                            && svc.router().unwrap().counts() == (1 + usages, Some(cap))
                    );
                }
                continue;
            }
            let log = fake.log.lock();
            if n == 0 {
                ensure!(
                    routed == 1
                        && usages == 1
                        && log[0]["model"] == "gpt-6-luna"
                        && turn.answer == initial
                );
                ensure!(shown.contains("/escalate"), "no genuine multi-model offer");
                prior = c.record.history.native_session.clone();
            } else {
                ensure!(prior.is_some() && c.record.history.native_session == prior);
                ensure!(routed == usize::from(reject) && usages == 2 + usize::from(reject));
                ensure!(log[1]["model"] == "gpt-6.2-sol" && log[2]["model"] == "gpt-6-luna");
                let request = log[1]["input"].to_string();
                ensure!(
                    request.contains(MAP)
                        && request.contains(initial)
                        && !request.contains("/escalate")
                );
                ensure!(log[1]["prompt_cache_key"] != log[2]["prompt_cache_key"]);
                if reject {
                    ensure!(log[3]["input"].to_string().contains("REVIEW-021"));
                }
                ensure!(
                    turn.answer == ANSWER
                        && shown.matches(ANSWER).count() == 1
                        && !shown.contains("REVIEW-021")
                );
                ensure!(
                    c.record.history.visible.len() == 2
                        && c.record.history.visible[1].prompt == "/escalate"
                );
                ensure!(
                    !shown.contains("/escalate"),
                    "a completed review must not prompt another review"
                );
            }
        }
        if mode == "fusion-fixture" {
            let before = svc.router().unwrap().counts().0;
            let replay = c
                .send(
                    "/escalate",
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await;
            ensure!(
                replay.is_err()
                    && svc.router().unwrap().counts().0 == before
                    && c.record.history.native_session == prior
            );
            fake.next([
                Answer::Text("FOLLOW_UP_OK"),
                Answer::Text(r#"{"score":5,"rationale":"Verified."}"#),
            ]);
            let follow = c
                .send(
                    "What about an empty input? Answer in one sentence.",
                    vec![],
                    events::channel().0,
                    CancellationToken::new(),
                )
                .await?;
            let log = fake.log.lock();
            ensure!(
                c.record.history.native_session == prior
                    && follow.answer == "FOLLOW_UP_OK"
                    && log[before]["input"].to_string().contains(ANSWER)
            );
        }
        c.close().await;
        Ok(())
    };
    crate::support::checked(&svc, run).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "signed-in native escalation after a successful Single, simulated replies"]
async fn native_fusion_review() -> Result<()> {
    manual_review(false, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "signed-in escalation after Single and conditional repair, simulated replies"]
async fn native_fusion_review_fix() -> Result<()> {
    manual_review(true, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires explicit authorization for three requests or four with verified judge handoff"]
async fn native_fusion_review_live() -> Result<()> {
    manual_review(false, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "one pre-minted native pair, two simulated answers, no retries"]
async fn native_fusion_pair_fixture() -> Result<()> {
    first_pair(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires explicit authorization for up to two ChatGPT calls, no repair or retries"]
async fn native_fusion_pair_live() -> Result<()> {
    first_pair(true).await
}

async fn first_pair(live: bool) -> Result<()> {
    let flag = if live {
        "fusion-first-pair"
    } else {
        "fusion-first-pair-dry"
    };
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok(flag) {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let svc = Arc::new(if live {
        let home =
            PathBuf::from(std::env::var_os("C3_HOME").context("isolated test home required")?);
        ensure!(home.is_absolute());
        let auth = Auth::new(&home, "default", crate::auth::client()?)?;
        Services::new(state.path(), dir.path(), Some(auth), 2)
    } else {
        let fake = Arc::new(Fake::default());
        fake.next([
            Answer::Text(ANSWER),
            Answer::Text(r#"{"score":5,"rationale":"Correct."}"#),
        ]);
        Services::offline(state.path(), dir.path(), pool_fixture()?, fake, 2)
    });
    let run = async {
        let p = svc
            .catalog(Source::ChatGpt)
            .await?
            .choose(Some("@fusion-reviewed"), None, None)?;
        let controls = Controls {
            interactive: false,
            permissions: Arc::new(Terminal::new(dir.path().canonicalize()?, false)),
            input: None,
            integration: Integration {
                available_tools: Some(vec![]),
                ..Default::default()
            },
        };
        let mut c =
            Conversation::open(svc.clone(), svc.new_record(Source::ChatGpt, &p)?, controls)?;
        let (tx, mut rx) = events::channel();
        let sent = tokio::time::timeout(
            Duration::from_secs(150),
            c.send(MAP, vec![], tx, CancellationToken::new()),
        )
        .await;
        c.close().await;
        let (mut routes, mut upgrades, mut reports) = (0, 0, 0);
        let mut shown = String::new();
        while let Ok(e) = rx.try_recv() {
            match e {
                Event::Activity(s) if s.contains("Fusion") => {
                    routes += usize::from(s.contains("请求 GitHub Fusion 分配模型"));
                    upgrades += usize::from(s.contains("跳过 Single"));
                    eprintln!("{s}");
                }
                Event::Usage { report, .. } => {
                    reports += 1;
                    eprintln!("{report}");
                }
                Event::Text(s) => shown.push_str(&s),
                Event::ToolInput { .. } | Event::ToolStart { .. } => {
                    anyhow::bail!("unexpected tool")
                }
                _ => (),
            }
        }
        let count = svc.router().context("router unavailable")?.counts();
        eprintln!(
            "live={live} routes={routes} upgrades={upgrades} subscription={count:?} reports={reports} visible={}",
            c.record.history.visible.len()
        );
        let turn = sent??;
        ensure!(routes == 1 && upgrades == 1 && reports == 2 && count == (2, Some(2)));
        ensure!(
            turn.submitted == 2
                && turn.reports.len() == 2
                && c.record.history.visible.len() == 1
                && c.record.history.visible[0].prompt == MAP
                && c.record.history.visible[0].answer == turn.answer
                && shown.contains("多模型复核")
                && shown.contains("cascade")
                && shown.ends_with(&turn.answer)
        );
        let text = turn.answer.to_lowercase();
        ensure!(text.contains("array") || text.contains("数组"));
        eprintln!(
            "Native cascade delivered, answer chars={} new={} callback={}",
            text.chars().count(),
            text.contains("new") || text.contains('新'),
            text.contains("callback") || text.contains("回调")
        );
        Ok(())
    };
    crate::support::checked(&svc, run).await
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Case {
    Reviewed,
    ReviewedFailure,
    Escalate,
    RepairAfterEscalation,
    NoJudge,
    Max,
    Strict,
}

fn pool_fixture() -> Result<Vec<crate::catalog::Model>> {
    let mut models = fixtures()?;
    for name in [
        "gpt-6-sol",
        "gpt-6.1-sol",
        "gpt-6-astra",
        "gpt-6.2-astra",
        "gpt-6.1-terra",
        "gpt-5.6-luna",
    ] {
        let mut extra = models[0].clone();
        extra.slug = name.into();
        models.push(extra);
    }
    crate::fusion::advertise(
        &mut models,
        &json!({"tiers":[{"fusionTier":"max","status":{"enabled":true}}]}),
    );
    Ok(models)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "signed-in routing only, identical synthetic question, local summaries"]
async fn native_fusion_compact() -> Result<()> {
    compact_case(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "signed-in routing only, synthetic history and local summaries"]
async fn native_fusion_automatic() -> Result<()> {
    compact_case(true).await
}

async fn compact_case(automatic: bool) -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        pool_fixture()?,
        fake.clone(),
        10,
    ));
    let run = async {
        let p =
            svc.catalog(Source::ChatGpt)
                .await?
                .choose(Some("@fusion-high"), Some("32k"), None)?;
        let controls = Controls {
            interactive: false,
            permissions: Arc::new(Terminal::new(dir.path().canonicalize()?, false)),
            input: None,
            integration: Integration {
                available_tools: Some(vec![]),
                ..Default::default()
            },
        };
        let mut record = svc.new_record(Source::ChatGpt, &p)?;
        if automatic {
            for i in 0..12 {
                record.history.visible.push(crate::history::Exchange {
                    id: uuid::Uuid::new_v4().to_string(),
                    prompt: format!("Inspect synthetic clamp example {i}."),
                    answer: " sample marker".repeat(930),
                    source: "chatgpt".into(),
                    model: "gpt-6.2-sol".into(),
                    time: 0,
                    incomplete: false,
                    interrupted: false,
                });
            }
        }
        let mut c = Conversation::open(svc.clone(), record, controls)?;
        let prefix = |k: &str| crate::wire::cache_key(&c.record.account, &c.record.id, k);
        let (main, summary) = (prefix("main"), prefix("compaction"));
        *fake.summaries.lock() = Some((summary.clone(), "COMPACTED_SAMPLE_MATH"));
        let mut native = None;
        let mut summaries = 0;
        for (n, q) in [
            TASK,
            "/compact",
            "Which edge case was missed? Answer in one line.",
        ]
        .into_iter()
        .enumerate()
        {
            if automatic && n == 1 {
                continue;
            }
            if q != "/compact" {
                fake.next([
                    Answer::Text(DRAFT),
                    Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#),
                ]);
            }
            let (tx, mut rx) = events::channel();
            let result = c.send(q, vec![], tx, CancellationToken::new()).await;
            let mut shown = String::new();
            let mut routed = false;
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    Event::Activity(s) if s.contains("Fusion") || s.contains("压缩") => {
                        routed |= s.contains("请求 GitHub");
                        eprintln!("{s}");
                    }
                    Event::Text(s) => shown.push_str(&s),
                    Event::ToolStart { .. } => anyhow::bail!("unexpected tool"),
                    _ => (),
                }
            }
            let turn = result?;
            if n == 0 {
                native = c.record.history.native_session.clone();
            }
            ensure!(native.is_some() && native == c.record.history.native_session);
            ensure!(shown == turn.answer && !shown.contains("COMPACTED_SAMPLE_MATH"));
            let log = fake.log.lock();
            ensure!(c.record.requests == log.len() && turn.reports.len() == turn.submitted);
            let contexts = c.record.native_context.as_ref().context("no usage")?;
            summaries = log
                .iter()
                .filter(|r| r["prompt_cache_key"] == summary)
                .count();
            eprintln!(
                "turn {n} {contexts} summaries={summaries} requests={}",
                log.len()
            );
            if let Some(r) = log.iter().find(|r| r["prompt_cache_key"] == summary) {
                eprintln!(
                    "summary model={} effort={}",
                    r["model"], r["reasoning"]["effort"]
                );
                ensure!(r["tools"].is_null());
            }
            ensure!(
                log.iter()
                    .all(|r| r["model"].as_str().is_some_and(|s| s.starts_with("gpt-")))
            );
            if q == "/compact" {
                ensure!(
                    !routed
                        && turn.answer.contains("已压缩")
                        && turn.submitted == 1
                        && c.record.history.visible.len() == 1
                );
                ensure!(summaries == 1 && log.last().unwrap()["prompt_cache_key"] == summary);
            } else {
                ensure!(routed && turn.answer == DRAFT);
                if n == 2 {
                    let last = log
                        .iter()
                        .rev()
                        .find(|r| r["prompt_cache_key"] == main)
                        .context("main request")?;
                    let input = last["input"].to_string();
                    ensure!(
                        input.contains(q) && input.contains("COMPACTED_SAMPLE_MATH"),
                        "summary missing on continuation"
                    );
                }
            }
        }
        ensure!(summaries > 0, "no summary");
        c.close().await;
        Ok(())
    };
    crate::support::checked(&svc, run).await
}

async fn primary_case(case: Case) -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let mut models = pool_fixture()?;
    // The first case simulates only a temporary denial. The missing-judge
    // fixture instead has a catalog in which Luna never becomes available.
    let escalate = matches!(case, Case::Escalate | Case::RepairAfterEscalation);
    let (tier, task, answer) = match case {
        Case::Reviewed => ("@fusion-reviewed", MAP, ANSWER),
        Case::ReviewedFailure => ("@fusion-reviewed", TASK, REPAIRED),
        Case::Strict => ("@fusion-gpt", TASK, REPAIRED),
        Case::Max => ("@fusion-max", ILLUSTRATION, "SYNTHETIC_ART"),
        _ => ("@fusion-high", MAP, ANSWER),
    };
    if case == Case::NoJudge {
        models.retain(|m| m.slug != "gpt-6-luna");
    }
    let fake = Arc::new(Fake::default());
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        models,
        fake.clone(),
        6,
    ));
    let run = async {
        let p = svc
            .catalog(Source::ChatGpt)
            .await?
            .choose(Some(tier), None, None)?;
        let controls = Controls {
            interactive: false,
            permissions: Arc::new(Terminal::new(dir.path().canonicalize()?, false)),
            input: None,
            integration: Integration {
                available_tools: Some(vec![]),
                ..Default::default()
            },
        };
        let mut c =
            Conversation::open(svc.clone(), svc.new_record(Source::ChatGpt, &p)?, controls)?;
        if escalate {
            c.deny_once = Some("gpt-6-luna".into());
        }
        let mut native = None;
        let follow = if case == Case::Strict {
            "Debug this intermittent failure: two callers share a Promise in a cache. Cancelling either aborts both, and after invalidation the previous request sometimes replaces a newer result. Design a minimal fix, explain the invariant, and include a deterministic concurrency test. Review the fix independently before returning it."
        } else {
            "What about an empty input? Answer in one sentence."
        };
        for (n, question) in [task, follow].into_iter().enumerate() {
            let expected = if n == 0 { answer } else { "SECOND_OK" };
            if case == Case::ReviewedFailure && n == 0 {
                fake.next([
                    Answer::Text(DRAFT),
                    Answer::Text(
                        r#"{"score":1,"rationale":"Review missing reverse bounds. REVIEW_PAIR."}"#,
                    ),
                ]);
            } else if case == Case::RepairAfterEscalation && n == 0 {
                fake.next([
                    Answer::Text("It changes the input array."),
                    Answer::Text(r#"{"score":1,"rationale":"It returns a new array."}"#),
                    Answer::Text(expected),
                ]);
            } else {
                fake.next([Answer::Text(expected)]);
                if escalate || n == 1 || case == Case::Max || case == Case::Reviewed {
                    fake.next([Answer::Text(r#"{"score":5,"rationale":"Accepted."}"#)]);
                }
            }
            let (tx, mut rx) = events::channel();
            let sent = tokio::time::timeout(
                Duration::from_secs(65),
                c.send(question, vec![], tx, CancellationToken::new()),
            )
            .await?;
            let mut shown = String::new();
            let (mut routes, mut usage) = (0, 0);
            while let Ok(e) = rx.try_recv() {
                match e {
                    Event::Activity(s) if s.contains("Fusion") => {
                        routes += usize::from(s.contains("请求 GitHub Fusion 分配模型"));
                        eprintln!("{s}");
                    }
                    Event::Text(s) => shown.push_str(&s),
                    Event::Usage { .. } => usage += 1,
                    Event::ToolStart { .. } => anyhow::bail!("unexpected tool"),
                    _ => (),
                }
            }
            eprintln!("turn {n} routes={routes} model requests={usage}");
            if case == Case::ReviewedFailure {
                ensure!(sent.is_err_and(|e| e.to_string().contains("claude-opus-5.5")));
                ensure!(usage == 2 && fake.log.lock().len() == 2 && routes == 1);
                ensure!(shown.is_empty() && c.record.history.visible.is_empty());
                break;
            }
            if case == Case::Max
                && let Err(e) = &sent
            {
                ensure!(
                    e.to_string().contains("重排后仍要求")
                        && usage == 0
                        && routes == 2
                        && shown.is_empty()
                        && c.record.history.visible.is_empty()
                );
                eprintln!(
                    "task failed as expected: Max chose another ineligible plan, no inference"
                );
                break;
            }
            let turn = sent?;
            ensure!(turn.submitted == usage && turn.reports.len() == usage && usage > 0);
            ensure!(
                turn.answer == expected
                    && shown.ends_with(expected)
                    && c.record.history.visible.len() == n + 1
            );
            ensure!(
                c.record.history.visible[n].prompt == question
                    && c.record.history.visible[n].answer == expected
            );
            let log = fake.log.lock();
            if case == Case::Strict {
                let input = log[log.len() - usage]["input"].to_string();
                let copies = input.matches(question).count();
                eprintln!("turn {n} copies of current question={copies}");
                if n > 0 {
                    ensure!(
                        routes == 1 && shown.contains("仅 GPT · Max"),
                        "expected a direct Max follow-up"
                    );
                }
                ensure!(
                    copies == 1 && input.matches(task).count() == 1,
                    "duplicate or missing input"
                );
            }
            ensure!(
                log.iter()
                    .all(|r| r["model"].as_str().is_some_and(|s| s.starts_with("gpt-")))
            );
            if n == 0 {
                native = c.record.history.native_session.clone();
                ensure!(native.is_some() && log[0]["input"].to_string().contains(task));
                if escalate {
                    ensure!(
                        log.len() >= 2
                            && log[0]["model"] == "gpt-6.2-sol"
                            && log[1]["model"] == "gpt-6-luna"
                    );
                }
                match case {
                    Case::Reviewed => {
                        ensure!(usage == 2 && routes == 1 && log.len() == 2);
                        ensure!(shown.contains("多模型复核") && !shown.contains("REVIEW_PAIR"));
                        ensure!(
                            log[0]["model"] == "gpt-6.2-sol" && log[1]["model"] == "gpt-6-luna"
                        );
                        ensure!(log[1]["input"].to_string().contains(ANSWER));
                    }
                    Case::Strict => ensure!(
                        usage == 1
                            && routes == 2
                            && shown.contains("仅 GPT · Max")
                            && log[0]["model"] == "gpt-6.3-astra"
                    ),
                    Case::NoJudge => ensure!(
                        shown.contains("重新编排")
                            && log.iter().all(|r| r["model"] != "gpt-6-luna")
                    ),
                    Case::Escalate => {
                        ensure!(shown.contains("预设升级") && usage == 2 && routes == 1)
                    }
                    Case::RepairAfterEscalation => ensure!(
                        shown.contains("重新编排")
                            && usage == 3
                            && routes == 2
                            && log[2]["input"]
                                .to_string()
                                .contains("It changes the input array.")
                    ),
                    Case::Max | Case::ReviewedFailure => break,
                }
            } else {
                ensure!(native == c.record.history.native_session);
                // Compare against the encoded string, including newlines
                // and quotes in a multi-line answer.
                let quoted = serde_json::to_string(answer)?;
                ensure!(
                    log[log.len() - usage]["input"]
                        .to_string()
                        .contains(&quoted[1..quoted.len() - 1]),
                    "previous answer missing on follow-up"
                );
            }
        }
        c.close().await;
        Ok(())
    };
    crate::support::checked(&svc, run).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real routing after a temporary primary denial with synthetic replies"]
async fn native_fusion_primary() -> Result<()> {
    primary_case(Case::Escalate).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "native in-flight upgrade, signed routing with only local synthetic answers"]
async fn native_fusion_reviewed() -> Result<()> {
    primary_case(Case::Reviewed).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "missing native repair must not trigger a second route or a Single"]
async fn native_fusion_reviewed_failure() -> Result<()> {
    primary_case(Case::ReviewedFailure).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real routing with unavailable primary and judge, synthetic replies"]
async fn native_fusion_reroute() -> Result<()> {
    primary_case(Case::NoJudge).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real Max route with synthetic replies, require terminal failure on another incompatible plan"]
async fn native_fusion_max() -> Result<()> {
    primary_case(Case::Max).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "upgrade and repair replan with synthetic replies"]
async fn native_fusion_rescue() -> Result<()> {
    primary_case(Case::RepairAfterEscalation).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "strict native policy across tiers with synthetic replies"]
async fn native_fusion_limited() -> Result<()> {
    primary_case(Case::Strict).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "strict native Fusion in local AHP with synthetic replies"]
async fn native_fusion_hybrid() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-fixture") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    fake.next([Answer::Text(REPAIRED), Answer::Text("REGULAR_OK")]);
    let svc = Arc::new(Services::offline(
        state.path(),
        dir.path(),
        pool_fixture()?,
        fake.clone(),
        2,
    ));
    crate::support::checked(
        &svc,
        fusion_round_trip(svc.clone(), TASK, FusionCase::Strict),
    )
    .await?;
    let log = fake.log.lock();
    ensure!(log.len() == 2 && log.iter().all(|r| r["model"] == "gpt-6.3-astra"));
    ensure!(log[1]["input"].to_string().contains("sample_clamp_v2"));
    Ok(())
}

/// No tools, no real project, a single invocation of the fixed synthetic
/// fixture. The independent test-only admission gate checks the chosen role.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires explicit authorization for one subscription Astra response"]
async fn native_fusion_astra_once() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("fusion-live-astra-once") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let home =
        PathBuf::from(std::env::var_os("C3_HOME").context("isolated authorization required")?);
    ensure!(home.is_absolute());
    let auth = Auth::new(&home, "default", crate::auth::client()?)?;
    let svc = Arc::new(Services::new(state.path(), dir.path(), Some(auth), 1));
    let run = async {
        let p = svc
            .catalog(Source::ChatGpt)
            .await?
            .choose(Some("@fusion-gpt"), None, None)?;
        let ctrl = Controls {
            interactive: false,
            permissions: Arc::new(Terminal::new(dir.path().canonicalize()?, false)),
            input: None,
            integration: Integration {
                available_tools: Some(vec![]),
                ..Default::default()
            },
        };
        let mut c = Conversation::open(svc.clone(), svc.new_record(Source::ChatGpt, &p)?, ctrl)?;
        let (tx, mut rx) = events::channel();
        let response = c.send(TASK, vec![], tx, CancellationToken::new()).await;
        c.close().await;
        let mut routes = 0;
        let mut tools = 0;
        let mut visible = false;
        let mut reports = 0;
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Activity(s) if s.contains("Fusion") => {
                    if s.contains("请求 GitHub Fusion 分配模型") {
                        routes += 1;
                    }
                    eprintln!("{s}");
                }
                Event::ToolStart { .. } | Event::ToolInput { .. } => tools += 1,
                Event::Usage { report, .. } => {
                    reports += 1;
                    eprintln!("{report}");
                }
                Event::Text(s) if s.starts_with("*GitHub Fusion") => {
                    visible =
                        s.contains("仅 GPT") && s.contains("single") && s.contains("gpt-6.3-astra");
                }
                _ => (),
            }
        }
        let count = svc.router().unwrap().counts();
        eprintln!(
            "routes={routes} live={} reports={reports} tools={tools} caption={visible}",
            count.0
        );
        let turn = response?;
        ensure!(
            (1..=2).contains(&routes)
                && tools == 0
                && reports == 1
                && count == (1, Some(1))
                && visible
        );
        ensure!(
            turn.submitted == 1 && turn.reports.len() == 1 && c.record.history.visible.len() == 1
        );
        let answer = turn.answer.to_lowercase();
        let code = answer.contains("clamp") && answer.contains("min") && answer.contains("max");
        let tests = answer.contains("test") || answer.contains("assert") || answer.contains("测试");
        eprintln!(
            "final chars={} clamp={code} tests={tests} nan={}",
            answer.chars().count(),
            answer.contains("nan")
        );
        ensure!(code && tests && answer.contains("nan"));
        Ok(())
    };
    crate::support::checked(&svc, run).await
}
