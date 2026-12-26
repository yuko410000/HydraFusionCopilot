//! Exercise Copilot's own extension points against disposable local fixtures.
use anyhow::{Result, ensure};
use copilot_sdk::{
    PermissionRequestData, PermissionRequestKind, RequestId, SessionId,
    handler::{PermissionHandler, PermissionResult},
};
use hydra_fusion_copilot::{
    agent::{Controls, Integration, Mode},
    runtime,
};
use serde_json::json;
use std::{fs, sync::Arc, time::Duration};
use uuid::Uuid;
struct MarkerOnly;
#[async_trait::async_trait]
impl PermissionHandler for MarkerOnly {
    async fn handle(
        &self,
        _: SessionId,
        _: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        let info = serde_json::Value::from(&data);
        let marker = info["toolName"] == "marker" || info["toolName"] == "sample-marker";
        if data.kind == Some(PermissionRequestKind::Mcp) && info["serverName"] == "sample" && marker
        {
            PermissionResult::approve_once()
        } else {
            eprintln!(
                "MCP fixture permission fields {:?}",
                info.as_object().map(|v| v.keys().collect::<Vec<_>>())
            );
            PermissionResult::reject(None)
        }
    }
}

#[tokio::test]
#[ignore = "requires pinned Copilot runtime and node on PATH"]
async fn explicit_mcp_skill_and_agent() -> Result<()> {
    let home = tempfile::tempdir()?;
    let work = tempfile::tempdir()?;
    let cwd = work.path();
    let skills = cwd.join("skills");
    let agents = cwd.join("agents");
    let entry = skills.join("sample-skill");
    fs::create_dir_all(&entry)?;
    fs::create_dir(&agents)?;
    fs::write(
        entry.join("SKILL.md"),
        "---\nname: sample-skill\ndescription: An offline test skill\n---\nReport only the provided marker.\n",
    )?;
    fs::write(
        agents.join("sample-agent.agent.md"),
        "---\nname: sample-agent\ndescription: A local test agent\n---\nReport only the supplied marker.\n",
    )?;
    let program = cwd.join("mcp.cjs");
    fs::write(&program, include_str!("fixtures/mcp.cjs"))?;
    let config = cwd.join("mcp.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({"mcpServers":{
            "sample":{"type":"stdio","command":"node","args":[program],"tools":["marker"]}
        }}))?,
    )?;
    let controls = Controls {
        interactive: false,
        permissions: Arc::new(MarkerOnly),
        input: None,
        integration: Integration {
            mcp: Some(config),
            skills: vec![skills],
            agents: vec![agents],
            agent: Some("sample-agent".into()),
            available_tools: None,
        },
    };
    let client = runtime::tools(home.path(), cwd).await?;
    let exercise = async {
        let p=hydra_fusion_copilot::catalog::catalog(&json!({"models":[{"slug":"gpt-6.3-astra","visibility":"list","context_window":272000}]}))?[0].profile("272k","auto")?;
        let s = controls
            .open(
                &client,
                cwd,
                &Uuid::new_v4().to_string(),
                &p,
                Mode::Plan,
                false,
            )
            .await?;
        s.rpc().tools().initialize_and_validate().await?;
        let agent = s.rpc().agent().list().await?;
        let skills = s.rpc().skills().list().await?;
        let configured = s.rpc().mcp().list_configured().await?;
        ensure!(
            agent.agents.iter().any(|a| a.name == "sample-agent"),
            "local agent undiscovered"
        );
        ensure!(
            serde_json::to_string(&skills)?.contains("sample-skill"),
            "skill missing"
        );
        ensure!(
            serde_json::to_string(&configured)?.contains("sample"),
            "MCP missing"
        );
        let result = s
            .rpc()
            .mcp()
            .call_tool(serde_json::from_value(json!({
                "serverName":"sample","toolName":"marker","arguments":{}
            }))?)
            .await?;
        ensure!(
            serde_json::to_string(&result)?.contains("ORCHID-814"),
            "MCP fixture failed"
        );
        ensure!(
            s.rpc()
                .agent()
                .get_current()
                .await?
                .agent
                .is_some_and(|a| a.name == "sample-agent"),
            "agent missing"
        );
        s.disconnect().await?;
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(70), exercise).await;
    let _ = client.stop().await;
    result?
}
