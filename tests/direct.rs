use anyhow::{Context, Result};
use copilot_sdk::{
    CreateSessionOptions, PermissionRequestData, PermissionRequestKind, RequestId, SessionId,
    handler::{PermissionHandler, PermissionResult},
};
use hydra_fusion_copilot::runtime;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
#[derive(Default)]
struct Approve(AtomicUsize);

/// Deliberately does not create an agent session or submit a message.
#[tokio::test]
#[ignore = "requires explicit access to the local GitHub Copilot catalog"]
async fn read_only_github_catalog() -> Result<()> {
    if std::env::var("C3_CATALOG_TEST").as_deref() != Ok("models-only") {
        return Ok(());
    }
    let cwd = tempfile::tempdir()?;
    let client = runtime::github(cwd.path()).await?;
    let status = client.get_auth_status().await?;
    eprintln!(
        "GitHub signed in: {}, has identity: {}",
        status.is_authenticated,
        status.login.is_some()
    );
    if status.is_authenticated {
        let catalog = client.list_models().await?;
        let eligible = catalog
            .iter()
            .filter(|m| m.custom_model.is_none() && m.utility != Some(true))
            .collect::<Vec<_>>();
        let names = eligible
            .iter()
            .filter(|m| m.id.starts_with("gpt-"))
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>();
        eprintln!(
            "{} native models; OpenAI model IDs: {names:?}",
            eligible.len()
        );
        let attr = eligible
            .iter()
            .find(|m| m.id.starts_with("gpt-"))
            .map(serde_json::to_value)
            .transpose()?;
        if let Some(v) = attr {
            eprintln!(
                "provider kind {} policy {} capabilities {}",
                v["provider"]["type"],
                v["policy"]["state"],
                v["capabilities"]["limits"]["max_context_window_tokens"]
            );
        }
    }
    let _ = client.stop().await;
    Ok(())
}
#[async_trait::async_trait]
impl PermissionHandler for Approve {
    async fn handle(
        &self,
        _: SessionId,
        _: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        self.0.fetch_add(1, Ordering::Relaxed);
        if matches!(
            data.kind,
            Some(PermissionRequestKind::Read | PermissionRequestKind::Write)
        ) {
            PermissionResult::approve_once()
        } else {
            PermissionResult::reject(None)
        }
    }
}
#[tokio::test]
#[ignore = "requires pinned Copilot runtime"]
async fn native_tools_no_provider() -> Result<()> {
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let client = runtime::tools(home.path(), cwd.path()).await?;
    let permissions = Arc::new(Approve::default());
    let options = CreateSessionOptions::default()
        .with_working_directory(cwd.path())
        .with_model("gpt-6.3-astra")
        .with_enable_config_discovery(false)
        .with_permissions(|p| p.with_on_request(permissions.clone()));
    let session = client.create_session(options).await?;
    let tools = session.rpc().tools();
    tools.initialize_and_validate().await?;
    let result = tools
        .get_builtin_descriptors(Default::default())
        .await
        .context("builtin query")?;
    let descriptors = serde_json::to_value(result)?;
    let patch = descriptors["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == "apply_patch")
        .context("missing patch")?;
    eprintln!(
        "patch type={} input={} format={}",
        patch["type"],
        patch["input_schema"]
            .to_string()
            .chars()
            .take(140)
            .collect::<String>(),
        patch["format"]
            .to_string()
            .chars()
            .take(105)
            .collect::<String>()
    );
    let metadata = serde_json::to_value(tools.get_current_metadata().await?)?;
    let offered = metadata["tools"].as_array().unwrap();
    let edit = offered
        .iter()
        .find(|t| t["name"] == "apply_patch")
        .context("missing offered apply_patch")?;
    eprintln!(
        "offered schema {}",
        edit["input_schema"]
            .to_string()
            .chars()
            .take(200)
            .collect::<String>()
    );
    std::fs::write(cwd.path().join("marker.txt"), "tool marker")?;
    let read=tools.execute(serde_json::from_value(json!({"name":"view","arguments":{"path":cwd.path().join("marker.txt")},"toolCallId":"call_example"}))?).await?;
    let v = serde_json::to_value(read)?;
    assert!(
        v["textResultForLlm"]
            .as_str()
            .is_some_and(|s| s.contains("tool marker"))
    );
    let input = "*** Begin Patch\n*** Add File: approved.txt\n+patch-marker\n*** End Patch";
    let out = tools
        .execute(serde_json::from_value(
            json!({"name":"apply_patch","arguments":input,"toolCallId":"call_patch"}),
        )?)
        .await?;
    let v = serde_json::to_value(out)?;
    eprintln!(
        "patch result {}",
        v.to_string().chars().take(230).collect::<String>()
    );
    let events = json!({"events":[{"type":"user.message","data":{"content":"hello"}},{"type":"assistant.message","data":{"messageId":uuid::Uuid::new_v4().to_string(),"content":"visible reply"}}]});
    session
        .rpc()
        .history()
        .import_conversation(serde_json::from_value(events)?)
        .await?;
    assert!(
        session
            .get_events()
            .await?
            .iter()
            .any(|v| v.data["content"] == "visible reply")
    );
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("approved.txt"))?.trim(),
        "patch-marker"
    );
    assert_eq!(permissions.0.load(Ordering::Relaxed), 2);
    session.disconnect().await?;
    let _ = client.stop().await;
    Ok(())
}

#[tokio::test]
#[ignore = "checks the pinned runtime with no account, no provider and all network model calls rejected"]
async fn native_agent_boundary() -> Result<()> {
    let home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let client = runtime::tools(home.path(), cwd.path()).await?;
    assert!(!client.get_auth_status().await?.is_authenticated);
    let mut options = CreateSessionOptions::default()
        .with_working_directory(cwd.path())
        .with_model("gpt-6.3-astra")
        .with_enable_config_discovery(false);
    options.inference.capabilities = Some(serde_json::from_value(json!({
        "limits":{"max_context_window_tokens":272000,"max_prompt_tokens":255616,"max_output_tokens":16384},
        "supports":{"tool_calls":true}
    }))?);
    let session = client.create_session(options).await?;
    let meta = session.rpc().metadata();
    let info = meta
        .context_info(serde_json::from_value(json!({
            "selectedModel":"gpt-6.3-astra","promptTokenLimit":255616,"outputTokenLimit":16384
        }))?)
        .await;
    match info {
        Ok(v) => eprintln!(
            "SDK context: {}",
            serde_json::to_value(v)?
                .to_string()
                .chars()
                .take(510)
                .collect::<String>()
        ),
        Err(e) => eprintln!(
            "SDK context unavailable: {}",
            e.to_string().chars().take(160).collect::<String>()
        ),
    }
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(45),
        session.send_and_wait("Reply only OK. No tools."),
    )
    .await?;
    match result {
        Err(e) => eprintln!(
            "native boundary: {}",
            e.to_string().chars().take(250).collect::<String>()
        ),
        Ok(_) => anyhow::bail!("unexpected agent reply in an isolated no-inference process"),
    }
    session.disconnect().await?;
    let _ = client.stop().await;
    Ok(())
}
