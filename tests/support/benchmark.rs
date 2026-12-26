//! Offline normalization, cache comparison and stream assembly. No network.
use crate::support;
use anyhow::Result;
use hydra_fusion_copilot::{
    events,
    router::{Branch, Router, Turn},
};
use serde_json::json;
use std::{sync::Arc, time::Instant};
use support::{Answer, Fake, models};

#[tokio::test]
#[ignore = "performance sample; run with --release for representative numbers"]
async fn local_transport_75_kib() -> Result<()> {
    let fake = Arc::new(Fake::default());
    let router = Router::new("synthetic", Some(fake.clone()), 62);
    let prompt = "0123456789 abcdefgh ".repeat(75 * 1024 / 20);
    assert_eq!(prompt.len(), 75 * 1024);
    let p = models()?[0].profile("128k", "low")?;
    let mut branch = Branch {
        name: "main".into(),
        prefix: None,
    };
    let (events, _) = events::channel();
    for tool in [false, true] {
        let mut durations = vec![];
        let mut first = vec![];
        for _ in 0..31 {
            let body = json!({"model":p.selected.model,"stream":true,"input":[{"role":"user","content":prompt}]});
            if tool {
                fake.next([Answer::Patch(prompt.clone())]);
            }
            let mut turn = Turn::default();
            let start = Instant::now();
            router
                .sample(&p, "benchmark", body, &mut branch, &mut turn, &events)
                .await?;
            durations.push(start.elapsed().as_micros());
            let report = &turn.reports[0];
            first.push(report.first_delta_ms.unwrap());
            assert_eq!(report.first_text_ms.is_none(), tool);
            fake.log.lock().clear();
        }
        let cold = durations.remove(0);
        first.remove(0);
        durations.sort_unstable();
        first.sort_unstable();
        eprintln!(
            "synthetic {} 75 KiB · first {} us · n=30 p50 {} us p95 {} us · delta p95 {} ms",
            if tool { "tool" } else { "text" },
            cold,
            (durations[14] + durations[15]) / 2,
            durations[28],
            first[28]
        );
    }
    Ok(())
}
