//! Optional throughput check. Both paths send only the generated text.
use super::*;
use crate::router::{Branch, StreamBody};
use serde_json::json;

fn lines() -> String {
    (0..48)
        .map(|n| format!("tone-{n:03} = background blue, outline green, width 29, height 17."))
        .collect::<Vec<_>>()
        .join("\n")
}
fn request() -> Value {
    let prompt = format!(
        "Return the following 48 lines exactly. This is a text copying benchmark. No tools, no files, no markdown, no explanation.\n{}",
        lines()
    );
    json!({"model":"gpt-6.3-astra","stream":true,"input":[{"role":"user","type":"message","content":[{"type":"input_text","text":prompt}]}]})
}
struct Fixed {
    plan: Arc<Plan>,
    profile: crate::catalog::Profile,
}
#[async_trait::async_trait]
impl Inference for Fixed {
    async fn open(&self, incoming: Value) -> Result<StreamBody> {
        let key = incoming["prompt_cache_key"]
            .as_str()
            .context("missing key")?;
        let body = crate::wire::normalize(request(), &self.profile, key)?;
        ensure!(
            body.get("tools").is_none() && body.get("service_tier").is_none(),
            "request changed"
        );
        self.plan.open(body).await
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires explicitly authorized fixed subscription benchmark"]
async fn standard_speed() -> Result<()> {
    if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("standard-compare") {
        return Ok(());
    }
    let root =
        std::path::PathBuf::from(std::env::var_os("C3_HOME").context("isolated home required")?);
    let net = crate::auth::client()?;
    let plan = Arc::new(Plan::new(Auth::new(&root, "default", net.clone())?, net)?);
    let models = plan.models().await?;
    let p = crate::catalog::find(&models, "gpt-6.3-astra")?.profile("872k", "max")?;
    let account = plan.account().to_string();
    let direct = Router::new(&account, Some(plan.clone()), 1);
    let mut dl = direct
        .prepare(
            &p,
            &uuid::Uuid::new_v4().to_string(),
            request(),
            &Branch {
                name: "main".to_string(),
                ..Default::default()
            },
        )?
        .open()
        .await?;
    let mut direct_answer = String::new();
    let (tx, _rx) = events::channel();
    while let Some(bytes) = dl.read(&tx, true).await? {
        let frame = std::str::from_utf8(&bytes)?;
        if frame.starts_with("event: response.output_text.delta\n") {
            let data = frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .context("missing delta")?;
            let v: Value = serde_json::from_str(data)?;
            direct_answer.push_str(v["delta"].as_str().context("invalid delta")?);
        }
    }
    eprintln!(
        "DIRECT exact={} bytes={} · {}",
        direct_answer.trim() == lines(),
        direct_answer.trim().len(),
        dl.monitor.finish()?
    );
    ensure!(dl.monitor.has_answer(), "no answer");
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let source = Arc::new(Fixed {
        plan,
        profile: p.clone(),
    });
    let router = Arc::new(Router::new(&account, Some(source), 1));
    let mut service = Services::new(home.path(), cwd.path(), None, 1);
    service.plans = OnceCell::new_with(Some((Catalog { account, models }, router)));
    let service = Arc::new(service);
    service.agent(&p.selected.model).await?;
    let controls = Controls {
        interactive: false,
        permissions: Arc::new({
            let mut t = Terminal::new(cwd.path().canonicalize()?, false);
            t.interactive = false;
            t
        }),
        input: None,
        integration: Integration {
            available_tools: Some(vec!["view".into()]),
            ..Default::default()
        },
    };
    let mut c = Conversation::open(
        service.clone(),
        service.new_record(Source::ChatGpt, &p)?,
        controls,
    )?;
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(150),
        c.send(
            "Run the fixed copy test without tools.",
            vec![],
            events::channel().0,
            CancellationToken::new(),
        ),
    )
    .await;
    let total = started.elapsed().as_millis();
    c.close().await;
    service.shutdown().await;
    let r = result??;
    ensure!(r.reports.len() == 1, "expected one agent request");
    eprintln!(
        "VIA SDK exact={} bytes={} turn_ms={total} · {}",
        r.answer.trim() == lines(),
        r.answer.trim().len(),
        r.reports[0]
    );
    Ok(())
}
