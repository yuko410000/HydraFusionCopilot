use super::{AUTHORIZE, Auth, RESOURCE, Registration, SCOPE, TokenReply, grant_error};
use crate::oauth::{
    AuthorizationCodeGrant, AuthorizationRequest, CallbackError, CallbackParameters, PkceCodes,
    build_authorization_url, generate_pkce, generate_state as random,
};
use anyhow::{Context, Result, bail, ensure};
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use url::Url;
use zeroize::Zeroize;

const CALLBACK_PATH: &str = "/auth/callback";
const APP: &str = "Copilot-Codex-Cli";
#[derive(serde::Deserialize)]
struct OldMapping {
    host: String,
    client: String,
    user: String,
}
fn legacy() -> Result<Registration> {
    // Only deserialize registration metadata. The original DPAPI session is
    // deliberately left untouched. Re-authenticate with the issued client.
    let path = PathBuf::from(std::env::var_os("USERPROFILE").context("缺少 Windows 用户目录")?)
        .join(".plan-bridge/registration.json");
    let file = std::fs::File::open(path).context("未找到旧版应用授权记录")?;
    ensure!(file.metadata()?.len() <= 512 * 1024, "旧记录过大");
    let reg: OldMapping = serde_json::from_reader(file).context("无法识别旧版应用注册记录")?;
    ensure!(
        valid_id(&reg.client)
            && !reg.host.is_empty()
            && reg.host.len() <= 512
            && !reg.host.chars().any(char::is_control)
            && reg.user.len() == 43,
        "无法验证旧版应用注册格式"
    );
    Ok(Registration {
        host: reg.host,
        client: reg.client,
        subject_hash: reg.user,
        tokens: None,
    })
}
fn valid_id(id: &str) -> bool {
    id.starts_with("oaiapp_")
        && id.len() > 7
        && id.len() <= 256
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}
struct Attempt {
    redirect: String,
    state: String,
    nonce: String,
    pkce: PkceCodes,
}
impl Drop for Attempt {
    fn drop(&mut self) {
        self.pkce.code_verifier.zeroize();
    }
}
impl Attempt {
    fn new(port: u16) -> Self {
        Self {
            redirect: format!("http://127.0.0.1:{port}{CALLBACK_PATH}"),
            state: random(),
            nonce: random(),
            pkce: generate_pkce(),
        }
    }
    fn url(&self, reg: &Registration) -> Result<Url> {
        let mut extra = vec![
            ("ext_agent_host_id", reg.host.as_str()),
            ("nonce", self.nonce.as_str()),
        ];
        let client_id = if reg.client.is_empty() {
            extra.push(("agent_name_hint", APP));
            "dynamic_agent_client"
        } else {
            ensure!(valid_id(&reg.client), "应用标识不可用");
            &reg.client
        };
        Ok(build_authorization_url(AuthorizationRequest {
            endpoint: AUTHORIZE,
            client_id,
            redirect_uri: &self.redirect,
            scope: Some(SCOPE),
            resource: Some(RESOURCE),
            pkce: &self.pkce,
            state: &self.state,
            extra_parameters: &extra,
        })?)
    }
    fn parse(&self, target: &str, existing: &str) -> Result<Option<(String, String)>> {
        if !target.starts_with(&format!("{CALLBACK_PATH}?")) {
            return Ok(None);
        }
        let u = Url::parse(&format!("http://127.0.0.1{target}"))?;
        let mut args = std::collections::HashMap::new();
        for (k, v) in u.query_pairs() {
            if args.insert(k.into_owned(), v.into_owned()).is_some() {
                return Ok(None);
            }
        }
        let callback = CallbackParameters::from_url(&u);
        let code = match callback.validate(&self.state) {
            Ok(code) => code.to_owned(),
            Err(CallbackError::StateMismatch) => return Ok(None),
            Err(CallbackError::Provider { .. }) => bail!("ChatGPT 未授予权限，已保留原账号"),
            Err(CallbackError::MissingCode) => bail!("登录回调缺少授权码"),
        };
        let id = args
            .remove("client_id")
            .unwrap_or_else(|| existing.to_owned());
        ensure!(
            valid_id(&id) && (existing.is_empty() || existing == id),
            "登录返回的应用 ID 与原授权不符"
        );
        Ok(Some((id, code)))
    }
    async fn wait(&self, listener: &TcpListener, existing: &str) -> Result<(String, String)> {
        loop {
            let (mut socket, addr) = listener.accept().await?;
            if !addr.ip().is_loopback() {
                continue;
            }
            let Ok(Ok(Some(target))) = timeout(
                Duration::from_secs(3),
                read_request(&mut socket, listener.local_addr()?.port()),
            )
            .await
            else {
                continue;
            };
            let result = self.parse(&target, existing);
            let (status, text) = match &result {
                Ok(Some(_)) => ("200 OK", "Return to Copilot-Codex-Cli to check the result."),
                Ok(None) => ("400 Bad Request", "Invalid request."),
                Err(_) => ("400 Bad Request", "Authorization was not completed."),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
                text.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            if let Some(pair) = result? {
                return Ok(pair);
            }
        }
    }
}
async fn read_request(socket: &mut TcpStream, port: u16) -> Result<Option<String>> {
    let mut buf = vec![0u8; 16384];
    let mut n = 0;
    loop {
        let k = socket.read(&mut buf[n..]).await?;
        if k == 0 {
            return Ok(None);
        }
        n += k;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let request = std::str::from_utf8(&buf[..n])?;
    let mut lines = request.lines();
    let Some(target) = lines
        .next()
        .and_then(|s| s.strip_prefix("GET "))
        .and_then(|s| s.split_once(' '))
        .map(|p| p.0)
    else {
        return Ok(None);
    };
    let host = format!("127.0.0.1:{port}");
    let hosts: Vec<_> = lines
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.trim())
        .collect();
    Ok((hosts == [host.as_str()]).then(|| target.to_string()))
}
#[cfg(windows)]
fn open(u: &Url) -> Result<()> {
    let wide: Vec<_> = u.as_str().encode_utf16().chain([0]).collect();
    // SAFETY: wide is a terminated, fixed-origin URL. No command interpreter.
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    ensure!(result as isize > 32, "默认浏览器无法启动");
    Ok(())
}
#[cfg(not(windows))]
fn open(_: &Url) -> Result<()> {
    bail!("本版只支持 Windows 登录")
}
impl Auth {
    pub async fn login(&self, reuse: bool) -> Result<()> {
        let _guard = self.account_lock()?;
        let mut reg = self.read()?;
        if reuse {
            ensure!(reg.client.is_empty(), "此别名已有授权，请直接运行 login");
            reg = legacy()?;
        }
        if reg.host.is_empty() {
            reg.host = random();
            self.save(&reg)?;
        }
        self.discovery().await?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let flow = Attempt::new(listener.local_addr()?.port());
        let url = flow.url(&reg)?;
        eprintln!("Continue with ChatGPT · 请在默认浏览器中确认账号和工作区，登录不会发起推理。");
        open(&url)?;
        let (client, code) = timeout(Duration::from_secs(600), flow.wait(&listener, &reg.client))
            .await
            .context("登录超时，原授权未变")??;
        drop(listener);
        let reply: TokenReply = self
            .oauth(&client)
            .exchange_code(AuthorizationCodeGrant {
                code: &code,
                redirect_uri: &flow.redirect,
                pkce: &flow.pkce,
                resource: Some(RESOURCE),
            })
            .await
            .map_err(grant_error)?;
        let hash = self
            .verify(
                reply.id_token.as_deref().context("未返回身份令牌")?,
                &client,
                Some(&flow.nonce),
            )
            .await?;
        if !reg.subject_hash.is_empty() && reg.subject_hash != hash {
            bail!("账号与原记录不一致，未覆盖原授权")
        }
        reg.client = client;
        reg.subject_hash = hash;
        reg.tokens = Some(reply.tokens(None)?);
        self.save(&reg)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn callback_state_identity_and_pkce() -> Result<()> {
        let a = Attempt::new(1234);
        let url = a.url(&Registration {
            host: random(),
            ..Default::default()
        })?;
        let fields: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(fields["client_id"], "dynamic_agent_client");
        assert_eq!(fields["code_challenge_method"], "S256");
        assert_eq!(fields["code_challenge"].len(), 43);
        let s = format!("/auth/callback?state={}&code=fake", a.state);
        assert!(a.parse(&s, "").is_err());
        assert!(
            a.parse(&format!("{s}&state=other"), "oaiapp_demo")?
                .is_none()
        );
        assert!(
            a.parse(&format!("{s}&client_id=oaiapp_other"), "oaiapp_demo")
                .is_err()
        );
        assert_eq!(a.parse(&s, "oaiapp_demo")?.unwrap().0, "oaiapp_demo");
        assert!(a.parse("/auth/callback?state=wrong&code=x", "")?.is_none());
        assert!(
            a.parse(&format!("{s}&error=access_denied"), "oaiapp_demo")
                .is_err()
        );
        Ok(())
    }
}
