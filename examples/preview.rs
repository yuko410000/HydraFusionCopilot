//! Trial VS Code Agents window with a disposable local key and profile.
use anyhow::{Context, Result, ensure};
use hydra_fusion_copilot::{
    auth::{self, Auth},
    engine::{Services, Source},
    host::{Host, listen},
    storage,
};
use serde_json::json;
use std::{fs, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
use uuid::Uuid;

// Only reuse the installed translation data. Keep the trial's settings,
// account, extension list and global state independent of the main window.
fn chinese_ui(profile: &std::path::Path) -> Result<bool> {
    let Some(roaming) = std::env::var_os("APPDATA") else {
        return Ok(false);
    };
    let Some(home) = std::env::var_os("USERPROFILE") else {
        return Ok(false);
    };
    let Ok(packs) = fs::read(PathBuf::from(roaming).join("Code/languagepacks.json")) else {
        return Ok(false);
    };
    let all: serde_json::Value = serde_json::from_slice(&packs)?;
    let pack = &all["zh-cn"];
    let source = &pack["extensions"][0];
    let official = "ms-ceintl.vscode-language-pack-zh-hans";
    if source["extensionIdentifier"]["id"] != official {
        return Ok(false);
    }
    let Some(version) = source["version"]
        .as_str()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
    else {
        return Ok(false);
    };
    let expected = PathBuf::from(home)
        .join(".vscode/extensions")
        .join(format!("{official}-{version}"))
        .join("translations/main.i18n.json");
    if !expected.is_file() {
        return Ok(false);
    }
    let Some(hash) = pack["hash"]
        .as_str()
        .filter(|s| s.len() <= 128 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return Ok(false);
    };
    let language = json!({"zh-cn":{"hash":hash, "label":"简体中文",
        "extensions":[{"extensionIdentifier":{"id":official},"version":version}],
        "translations":{"vscode":expected}}});
    serde_json::to_writer(
        fs::File::create_new(profile.join("languagepacks.json"))?,
        &language,
    )?;
    Ok(true)
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let code = PathBuf::from(args.next().context("expected path to Code.exe")?);
    let dir = PathBuf::from(args.next().context("expected a new temporary folder")?);
    if code.as_os_str() == "--stats" {
        ensure!(dir.is_absolute(), "use an absolute trial folder");
        let auth = Auth::new(&storage::home()?, "default", auth::client()?)?;
        for r in storage::list(&dir.join("state"), &auth.account()?)? {
            println!(
                "turns={} native={} requests={} complete={} · {}",
                r.history.visible.len(),
                r.history.native_session.is_some(),
                r.requests,
                r.responses,
                r.timing()
            );
            if let Some(last) = r.last {
                println!(
                    "last: {} input={} output={} reasoning={} cached={} first_ms={:?} text_ms={:?} total_ms={}",
                    last.bytes,
                    last.tokens.input.unwrap_or_default(),
                    last.tokens.output.unwrap_or_default(),
                    last.tokens.reasoning.unwrap_or_default(),
                    last.tokens.cached.unwrap_or_default(),
                    last.first_delta_ms,
                    last.first_text_ms,
                    last.total_ms
                );
            }
        }
        return Ok(());
    }
    ensure!(
        code.is_absolute() && code.is_file() && dir.is_absolute(),
        "use absolute paths"
    );
    let auth = Auth::new(&storage::home()?, "default", auth::client()?)?;
    ensure!(auth.signed_in()?, "请先在终端会话中登录 ChatGPT");
    fs::create_dir(&dir)?;
    let workspace = dir.join("work");
    let profile = dir.join("profile");
    let ext = dir.join("extensions");
    let state = dir.join("state");
    for path in [&workspace, &profile.join("User"), &ext, &state] {
        fs::create_dir_all(path)?;
    }
    let svc = Arc::new(Services::new(&state, &workspace, Some(auth), None));
    let (plan, gh) = tokio::join!(svc.catalog(Source::ChatGpt), svc.catalog(Source::Copilot));
    let plan = plan?;
    eprintln!(
        "Models · ChatGPT {} · Copilot {}",
        plan.models.len(),
        gh.map_or(0, |c| c.models.len())
    );
    let p = plan
        .choose(Some("gpt-6.3-astra"), Some("272k"), Some("low"))
        .or_else(|_| plan.choose(None, None, None))?;
    #[cfg(feature = "fusion-preview")]
    let p = plan
        .choose(Some("@fusion-high"), None, None)
        .or_else(|_| plan.choose(Some("@fusion-max"), None, None))
        .unwrap_or(p);
    #[cfg(feature = "fusion-preview")]
    eprintln!(
        "Preview route · High {} · Max {} · selected {}",
        plan.models.iter().any(|m| m.slug == "@fusion-high"),
        plan.models.iter().any(|m| m.slug == "@fusion-max"),
        p.selected.model
    );
    svc.new_record(Source::ChatGpt, &p)?.save(&state)?;
    let host = Host::new(svc.clone(), Default::default())?;
    let tcp = TcpListener::bind(("127.0.0.1", 0)).await?;
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let name = format!(
        "HydraFusionCopilot 试用 · {}",
        dir.file_name().unwrap_or_default().to_string_lossy()
    );
    let entries =
        json!([{"name":name,"address":tcp.local_addr()?.to_string(),"connectionToken":token}]);
    let settings = json!({"chat.remoteAgentHostsEnabled":true,"chat.remoteAgentHostsAutoConnect":true,
        "chat.remoteAgentHosts":entries,"chat.workspaceRemoteAgentHosts":entries,
        "chat.responseStats":"progressWithMessage","chat.responseStatsTokens":"speed",
        "workbench.startupEditor":"none","window.title":name,
        "telemetry.telemetryLevel":"off","update.mode":"none","extensions.autoUpdate":false,
        "extensions.autoCheckUpdates":false,"window.restoreWindows":"none"});
    let file = fs::File::create_new(profile.join("User/settings.json"))?;
    serde_json::to_writer_pretty(file, &settings)?;
    let mut editor = tokio::process::Command::new(code);
    if chinese_ui(&profile).unwrap_or(false) {
        editor.arg("--locale=zh-cn");
        eprintln!("Preview UI · zh-cn");
    }
    let mut child = editor
        .args([
            "--agents",
            "--new-window",
            "--disable-extensions",
            "--disable-updates",
            "--skip-welcome",
        ])
        .arg("--user-data-dir")
        .arg(&profile)
        .arg("--extensions-dir")
        .arg(&ext)
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("VSCODE_IPC_HOOK_CLI")
        .env_remove("VSCODE_PID")
        .env_remove("C3_HOME")
        .env_remove("C3_DIAGNOSTICS")
        .current_dir(&workspace)
        .spawn()?;
    eprintln!("Preview ready · {}", workspace.display());
    let result = tokio::select! {
        r=listen(host.clone(),tcp,token.into())=>r,
        r=child.wait()=>r.map(|_|()).map_err(Into::into),
        _=tokio::signal::ctrl_c()=>Ok(()),
    };
    host.stop();
    svc.shutdown().await;
    result
}
