//! Regression for a follow-up edit after a large apply_patch. Only the
//! synthetic task and the SDK's standard apply_patch schema can leave the test.
use super::*;
use crate::router::StreamBody;
use copilot_sdk::{
    PermissionRequestData, PermissionRequestKind, RequestId, SessionId,
    handler::{PermissionHandler, PermissionResult},
};

use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
struct Fixture {
    plan: Plan,
    count: AtomicUsize,
    dir: PathBuf,
    all_live: bool,
}
fn initial() -> String {
    let sample = (0..350)
        .map(|i| {
            format!("+row {i:03} | cyan / gold | blue sky | measurement for local test only\n")
        })
        .collect::<String>();
    format!("*** Begin Patch\n*** Add File: sample.txt\n{sample}+BLUE\n*** End Patch")
}
#[async_trait::async_trait]
impl PermissionHandler for Fixture {
    async fn handle(
        &self,
        _: SessionId,
        _: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        let raw = data.extra.get("permissionRequest").unwrap_or(&data.extra);
        let is_sample = |v: &Value| {
            v.as_str()
                .is_some_and(|p| self.dir.join(p) == self.dir.join("sample.txt"))
        };
        if data.kind == Some(PermissionRequestKind::Write)
            && data.host_auto_approval_allowed()
            && !data.managed_settings_enabled
            && data.managed_approval_required != Some(true)
            && is_sample(&raw["fileName"])
            && (raw["resolvedPath"].is_null() || is_sample(&raw["resolvedPath"]))
            && raw["fileEdits"].as_array().is_none_or(|edits| {
                edits.iter().all(|edit| {
                    ["before", "after"]
                        .iter()
                        .all(|k| edit[*k].is_null() || is_sample(&edit[*k]["path"]))
                })
            })
        {
            return PermissionResult::approve_once();
        }
        eprintln!(
            "denied · write={} name={} resolved={}",
            data.kind == Some(PermissionRequestKind::Write),
            is_sample(&raw["fileName"]),
            is_sample(&raw["resolvedPath"])
        );
        PermissionResult::reject(None)
    }
}
impl Fixture {
    /// Preserve the SDK's call IDs and tool order but never upload a system
    /// prompt, path, attachment, or tool result from the test machine.
    fn sequence(&self, n: usize, mut body: Value) -> Result<Value> {
        ensure!(n <= 2, "unexpected extra request");
        let tools = body["tools"][0]["tools"].as_array().context("no tools")?;
        ensure!(
            tools.len() == 1 && tools[0]["name"] == "apply_patch" && tools[0]["type"] == "custom",
            "wrong tool"
        );
        let mut fixed = vec![
            json!({"type":"message","role":"developer","content":"Perform a synthetic tool integration test on sample.txt. Use only the provided tool. Do not combine calls. Never use more than one tool in a single response."}),
            json!({"type":"message","role":"user","content":"Use apply_patch once to create sample.txt containing just BLUE. After receiving the success result, use apply_patch again with Update File to replace BLUE with GREEN. After the second success result, reply only OK. No comments."}),
        ];
        let mut calls = 0;
        let mut outputs = 0;
        for item in body["input"].as_array().context("missing input")? {
            match item["type"].as_str() {
                Some("custom_tool_call") => {
                    ensure!(
                        item["name"] == "apply_patch" && calls == outputs && calls < n,
                        "unexpected tool"
                    );
                    let patch = item["input"].as_str().context("no patch")?;
                    ensure!(
                        patch.contains("sample.txt")
                            && patch.contains(if calls == 0 { "+BLUE" } else { "+GREEN" }),
                        "wrong patch"
                    );
                    calls += 1;
                    fixed.push(item.clone());
                }
                Some("custom_tool_call_output") => {
                    ensure!(
                        calls == outputs + 1
                            && fixed
                                .last()
                                .is_some_and(|p| p["call_id"] == item["call_id"]),
                        "unexpected result"
                    );
                    outputs += 1;
                    fixed.push(json!({"type":"custom_tool_call_output","call_id":item["call_id"],"output":"Success. Updated sample.txt."}));
                }
                Some("message") | None => (),
                Some("reasoning") => fixed.push(item.clone()),
                _ => bail!("unexpected input type"),
            }
        }
        ensure!(calls == n && outputs == n, "missing tool exchange");
        if n > 0 {
            let actual = std::fs::read_to_string(self.dir.join("sample.txt"))?;
            ensure!(
                actual.trim() == if n == 1 { "BLUE" } else { "GREEN" },
                "edit not confirmed"
            );
        }
        body["input"] = Value::Array(fixed);
        body.as_object_mut().unwrap().remove("instructions");
        Ok(body)
    }
}

#[async_trait::async_trait]
impl Inference for Fixture {
    async fn open_main(
        &self,
        body: Value,
        link: &crate::plan::TurnLink,
        _: &crate::wire::Prefix,
    ) -> Result<crate::plan::Transport> {
        if !self.all_live {
            return self.open(body).await.map(crate::plan::Transport::Http);
        }
        let index = self.count.fetch_add(1, Ordering::SeqCst);
        let fixed = self.sequence(index, body)?;
        let prefix = crate::wire::Prefix::new(&fixed);
        self.plan.open_main(fixed, link, &prefix).await
    }
    async fn open(&self, mut body: Value) -> Result<StreamBody> {
        let n = self.count.fetch_add(1, Ordering::SeqCst);
        if self.all_live {
            return self.plan.open(self.sequence(n, body)?).await;
        }
        let fake = Fake::default();
        if n == 0 {
            fake.next([Answer::Patch(initial())]);
            return fake.open(body).await;
        }
        let text = std::fs::read_to_string(self.dir.join("sample.txt"))?;
        if n == 2 {
            ensure!(
                text.trim_end().ends_with("GREEN"),
                "second edit not on disk"
            );
            return fake.open(body).await;
        }
        ensure!(
            n == 1 && text.trim_end().ends_with("BLUE"),
            "initial edit missing"
        );
        let tools = body["tools"][0]["tools"].as_array().context("tools")?;
        ensure!(
            tools.len() == 1 && tools[0]["name"] == "apply_patch",
            "unexpected tool set"
        );
        eprintln!(
            "custom={} grammar={} tools={}",
            tools[0]["type"] == "custom",
            tools[0]["format"]["type"] == "grammar",
            tools.len()
        );
        let tool = tools[0].clone();
        let p = crate::catalog::find(&models()?, "gpt-6.3-astra")?.profile("872k", "max")?;
        let key = body["prompt_cache_key"].as_str().context("cache key")?;
        let padding = (0..1520)
            .map(|i| format!("color-{i:04} background blue, outline green, width 29, height 17.\n"))
            .collect::<String>();
        let updates = (0..170)
            .map(|i| {
                format!("+fixture-{i:04} = background blue, outline green, width 29, height 17.\n")
            })
            .collect::<String>();
        let change = format!(
            "Here is an unrelated table of test data. Do not change these rows:\n{padding}\nCreate the example file. Then in a separate apply_patch call change only the last line BLUE to the following exact lines. Keep all previous rows and insert every new line as shown. The literal plus marks are patch syntax. Use this patch exactly, do not use shortcuts.\n*** Begin Patch\n*** Update File: sample.txt\n@@\n-BLUE\n{updates}+GREEN\n*** End Patch"
        );
        let raw = json!({"model":"gpt-6.3-astra","stream":true,"tools":[tool],"input":[
            {"type":"message","role":"developer","content":"You are testing the apply_patch tool in a temporary local directory. Only modify sample.txt."},
            {"type":"message","role":"user","content":change},
            {"type":"custom_tool_call","call_id":"call_test_example_a","name":"apply_patch","input":initial()},
            {"type":"custom_tool_call_output","call_id":"call_test_example_a","output":"Success. Added sample.txt."}
        ]});
        body = crate::wire::normalize(raw, &p, key)?;
        self.plan.open(body).await
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "one authorized synthetic plan edit and read-only GitHub model metadata"]
async fn live_followup_patch() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("patch-only") {
        return Ok(());
    }
    run(false).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "three authorized synthetic ChatGPT requests for two edits and the final answer"]
async fn live_patch_sequence() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("patch-sequence") {
        return Ok(());
    }
    run(true).await
}
async fn run(all_live: bool) -> Result<()> {
    let root = PathBuf::from(std::env::var_os("C3_HOME").context("isolated home")?);
    let net = crate::auth::client()?;
    let plan = Plan::new(Auth::new(&root, "default", net.clone())?, net)?;
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let f = Arc::new(Fixture {
        plan,
        all_live,
        count: AtomicUsize::new(0),
        dir: cwd.path().to_owned(),
    });
    let models = f.plan.models().await?;
    let p = crate::catalog::find(&models, "gpt-6.3-astra")?
        .profile("872k", if all_live { "low" } else { "max" })?;
    let s = Arc::new(Services::offline(
        home.path(),
        cwd.path(),
        models,
        f.clone(),
        3,
    ));
    let controls = Controls {
        interactive: true,
        permissions: f.clone(),
        input: None,
        integration: Integration {
            available_tools: Some(vec!["apply_patch".into()]),
            ..Default::default()
        },
    };
    let run = async {
        s.agent(&p.selected.model).await?;
        let mut c = Conversation::open(s.clone(), s.new_record(Source::ChatGpt, &p)?, controls)?;
        let (tx, mut rx) = events::channel();
        let result = c
            .send(
                "Test edits to sample.txt",
                vec![],
                tx,
                CancellationToken::new(),
            )
            .await;
        c.close().await;
        let mut edits = 0;
        while let Ok(e) = rx.try_recv() {
            match e {
                events::Event::ToolEnd { ok, ms, .. } => {
                    eprintln!("SDK edit ok={ok} ms={ms}");
                    edits += usize::from(ok)
                }
                events::Event::Usage { report, .. } => eprintln!("usage · {report}"),
                _ => (),
            }
        }
        let r = result?;
        if all_live {
            ensure!(
                r.reports.len() == 3
                    && r.reports.iter().enumerate().all(|(i, r)| r
                        .transfer
                        .as_ref()
                        .is_some_and(|x| x.incremental == (i > 0)
                            && x.sent_items == if i == 0 { 2 } else { 1 })),
                "expected one full and two incremental Codex requests"
            );
        }
        ensure!(
            r.answer.trim() == "OK" && edits == 2 && f.count.load(Ordering::SeqCst) == 3,
            "unexpected edit sequence"
        );
        Ok(())
    };
    crate::support::checked(&s, run).await
}
