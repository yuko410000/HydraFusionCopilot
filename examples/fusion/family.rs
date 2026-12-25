//! Routing diagnostics, never a source of subscription inference.
use super::label;
use anyhow::{Result, ensure};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{IsTerminal, Read};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Pool {
    Gpt,
    GptGemini,
    Gemini,
}

impl Pool {
    pub fn gpt(self) -> bool {
        self != Self::Gemini
    }

    // The native catalog is the only source of Gemini IDs. Catalog inclusion
    // says nothing about a consumer Google account's entitlements.
    pub fn select(self, plan: &BTreeSet<String>, native: &[Value]) -> Result<BTreeSet<String>> {
        let mut selected = BTreeSet::new();
        for m in native {
            let Some(id) = m["id"].as_str() else { continue };
            if label(id) == "-"
                || m["utility"] == true
                || !m["customModel"].is_null()
                || (!m["policy"].is_null() && m["policy"]["state"] != "enabled")
                || !matches!(
                    m["provider"]["type"].as_str(),
                    None | Some("copilot" | "capi")
                )
            {
                continue;
            }
            if (self.gpt() && id.starts_with("gpt-") && plan.contains(id))
                || (self != Self::Gpt && id.starts_with("gemini-"))
            {
                selected.insert(id.to_owned());
            }
        }
        ensure!(
            !self.gpt() || selected.iter().any(|id| id.starts_with("gpt-")),
            "no common GPT model"
        );
        ensure!(
            self == Self::Gpt || selected.iter().any(|id| id.starts_with("gemini-")),
            "no eligible Gemini model"
        );
        Ok(selected)
    }
}

// Only catalog IDs are accepted. Raw text from stdin can never enter the prompt.
pub fn read_catalog() -> Result<BTreeSet<String>> {
    let stdin = std::io::stdin();
    ensure!(!stdin.is_terminal(), "pipe the output of agy-catalog.ps1");
    let mut buf = String::new();
    stdin.lock().take(16385).read_to_string(&mut buf)?;
    parse_catalog(&buf)
}

fn parse_catalog(buf: &str) -> Result<BTreeSet<String>> {
    ensure!(buf.len() <= 16384, "model catalog too large");
    let ids = buf
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    ensure!(
        !ids.is_empty()
            && ids
                .iter()
                .all(|id| id.starts_with("gemini-") && label(id) != "-"),
        "expected one Gemini model ID per line"
    );
    Ok(ids)
}

// Match exact GitHub IDs or known agy effort suffixes, never a fuzzy alias.
// Only remove models here. This does not bind inference to a Google account.
pub fn intersect(ids: &mut BTreeSet<String>, agy: &BTreeSet<String>) -> Result<()> {
    ids.retain(|id| {
        if !id.starts_with("gemini-") {
            return true;
        }
        let count = agy
            .iter()
            .filter(|slug| {
                matches!(
                    slug.strip_prefix(id.as_str()),
                    Some("" | "-low" | "-medium" | "-high" | "-xhigh")
                )
            })
            .count();
        println!("catalog match native={id} agy_variants={count}");
        count > 0
    });
    ensure!(
        ids.iter().any(|id| id.starts_with("gemini-")),
        "no matching Gemini model"
    );
    Ok(())
}

/// Only used inside this probe's empty temporary Git repository. The
/// fallback is an exact catalog ID. Reject wildcards and extra directives.
pub fn repo_policy(ids: &BTreeSet<String>, fallback: &str) -> Result<String> {
    ensure!(ids.contains(fallback) && ids.iter().all(|id| label(id)!="-" && (id.starts_with("gpt-")||id.starts_with("gemini-"))),"fallback or catalog outside the selected pool");
    Ok(format!(
        "fallback: {fallback}\n{}\n",
        ids.iter().cloned().collect::<Vec<_>>().join("\n")
    ))
}

pub fn exact_request(v: &Value, sample: &str) -> bool {
    !sample.is_empty()
        && v.as_object().is_some_and(|o| o.len() == 3)
        && v["prompt"] == sample
        && matches!(
            v["fusion_mode"].as_str(),
            Some("hydrafusion" | "hydrafusion-max")
        )
        && v["plan_version"] == "2"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Args, route};
    use clap::Parser;
    use serde_json::json;

    #[test]
    fn repo_rule_accepts_only_literal_catalog_items() {
        let mut ids = BTreeSet::from(["gpt-alpha".into(), "gemini-beta".into()]);
        assert_eq!(
            repo_policy(&ids, "gemini-beta").unwrap(),
            "fallback: gemini-beta\ngemini-beta\ngpt-alpha\n"
        );
        assert!(repo_policy(&ids, "other-id").is_err());
        for bad in ["gpt-*", "gpt-a\nfallback: id", "claude-z", "gemini-b#note"] {
            ids.insert(bad.to_owned());
            assert!(repo_policy(&ids, "gpt-alpha").is_err());
            ids.remove(bad);
        }
    }
    #[test]
    fn agy_only_filters_existing_native_ids() {
        let input = parse_catalog(
            "gemini-a-low\r\ngemini-a-xhigh\r\ngemini-b\ngemini-c-unknown\ngemini-d-high\n",
        )
        .unwrap();
        let mut models = BTreeSet::from([
            "gemini-a".into(),
            "gemini-b".into(),
            "gemini-c".into(),
            "gpt-a".into(),
        ]);
        intersect(&mut models, &input).unwrap();
        assert_eq!(
            models,
            BTreeSet::from(["gemini-a".into(), "gemini-b".into(), "gpt-a".into()])
        );
        assert!(intersect(&mut models, &BTreeSet::from(["gemini-other".into()])).is_err());
        for invalid in [
            "",
            "gpt-a",
            "gemini-x\ninclude this text",
            "gemini-x user",
            "gemini-x@example.com",
        ] {
            assert!(parse_catalog(invalid).is_err());
        }
    }

    #[test]
    fn eligible_families_exclude_disabled_and_unlisted_models() {
        let plan = BTreeSet::from(["gpt-a".into(), "gpt-absent".into()]);
        let native = [
            json!({"id":"gpt-a"}),
            json!({"id":"gpt-b"}),
            json!({"id":"gemini-pro","policy":{"state":"enabled"},"provider":{"type":"capi"}}),
            json!({"id":"gemini-local","provider":{"type":"custom"}}),
            json!({"id":"gemini-hidden","utility":true}),
            json!({"id":"gemini-custom","customModel":{}}),
            json!({"id":"gemini-project","policy":{"state":"disabled"}}),
            json!({"id":"gemini-unsafe name"}),
            json!({"id":"claude-x"}),
        ];
        let gpt = Pool::Gpt.select(&plan, &native).unwrap();
        let gemini = Pool::Gemini.select(&plan, &native).unwrap();
        let both = Pool::GptGemini.select(&plan, &native).unwrap();
        assert_eq!(gpt, BTreeSet::from(["gpt-a".into()]));
        assert_eq!(gemini, BTreeSet::from(["gemini-pro".into()]));
        assert_eq!(both, &gpt | &gemini);
        assert!(Pool::GptGemini.select(&plan, &native[..2]).is_err());
        assert!(Pool::GptGemini.select(&BTreeSet::new(), &native).is_err());
        let mut plan =
            json!({"routeSource":"capi_plan","primaryModel":"gpt-a","judgeModel":"gemini-pro"});
        assert!(route::resolved(&plan, &both));
        assert!(!route::resolved(&plan, &gpt));
        assert!(!route::resolved(&plan, &gemini));
        plan["repairModel"] = json!("claude-x");
        assert!(!route::resolved(&plan, &both));
    }

    #[test]
    fn routing_is_the_only_family_experiment() {
        let flags = ["probe", "--family-pool", "gpt-gemini"];
        assert!(Args::try_parse_from(flags).is_err());
        let run = flags.into_iter().chain(["--route-only"]);
        assert!(Args::try_parse_from(run.clone().chain(["--describe-pool"])).is_ok());
        for extra in [
            "--one-turn",
            "--observe",
            "--reference",
            "--gpt-only",
            "--astra-only",
        ] {
            assert!(Args::try_parse_from(run.clone().chain([extra])).is_err());
        }
        for mode in ["chatgpt", "review-chatgpt", "fixture"] {
            assert!(Args::try_parse_from(run.clone().chain(["--stages", mode])).is_err());
        }
        assert!(Args::try_parse_from(["probe", "--describe-pool"]).is_err());
    }

    #[test]
    fn allow_only_the_exact_first_synthetic_request() {
        let mut v = json!({"prompt":"test","plan_version":"2","fusion_mode":"hydrafusion"});
        assert!(exact_request(&v, "test"));
        assert!(!exact_request(&v, "other"));
        v["fusion_mode"] = json!("other");
        assert!(!exact_request(&v, "test"));
        v["fusion_mode"] = json!("hydrafusion-max");
        assert!(exact_request(&v, "test"));
        v["previous_user_messages"] = json!(["history"]);
        assert!(!exact_request(&v, "test"));
    }
}
