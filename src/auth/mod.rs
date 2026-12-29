//! Local open-source Sign in with ChatGPT (SIWC). The inference process never
//! borrows Codex credentials, launches codex exec, or uses an API key.
mod login;
#[cfg(test)]
mod tests;
use crate::{
    oauth::{
        ErrorBodyLimit, OAuthClient, OAuthError, RefreshTokenGrant, TokenEncoding, TokenEndpoint,
    },
    storage::{atomic, lock, now, protect},
    wire::digest,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::Client;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use zeroize::{Zeroize, Zeroizing};

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const JWKS: &str = "https://auth.openai.com/.well-known/jwks.json";
pub const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DIRECT: &str = "chatgpt.tokens.use.direct";

pub fn client() -> Result<Client> {
    codex_utils_rustls_provider::ensure_rustls_crypto_provider();
    Ok(Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(180))
        .pool_idle_timeout(Duration::from_secs(100))
        .user_agent(crate::USER_AGENT)
        .build()?)
}

#[derive(Serialize, Deserialize, Default)]
struct Registration {
    host: String,
    client: String,
    subject_hash: String,
    tokens: Option<Tokens>,
}
#[derive(Serialize, Deserialize)]
struct Tokens {
    access: String,
    refresh: String,
    id: String,
    scope: String,
    expires: u64,
}
impl Drop for Tokens {
    fn drop(&mut self) {
        self.access.zeroize();
        self.refresh.zeroize();
        self.id.zeroize();
    }
}
impl Registration {
    fn key(&self) -> String {
        digest(format!("{}\0{}", self.client, self.subject_hash))
    }
    fn active(&self) -> Result<&Tokens> {
        let tokens = self
            .tokens
            .as_ref()
            .context("请直接启动程序，在会话中选择 ChatGPT 完成登录")?;
        ensure!(
            granted(&tokens.scope),
            "当前授权未包含 ChatGPT 套餐推理权限，请重新登录"
        );
        Ok(tokens)
    }
}
fn granted(scope: &str) -> bool {
    scope.split_ascii_whitespace().any(|s| s == DIRECT)
}
fn subject_hash(subject: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(subject.as_bytes()))
}

#[derive(Clone)]
pub struct Auth {
    net: Client,
    grants: codex_http_client::HttpClient,
    dir: PathBuf,
    label: String,
}
impl Auth {
    pub fn new(root: &Path, label: &str, net: Client) -> Result<Self> {
        ensure!(
            (1..=40).contains(&label.len())
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "账号别名只允许小写字母、数字、连字符"
        );
        Ok(Self {
            grants: codex_http_client::HttpClient::new_without_request_logging(net.clone()),
            net,
            dir: root.join("accounts"),
            label: label.to_string(),
        })
    }
    fn path(&self) -> PathBuf {
        self.dir.join(format!("account-{}.bin", self.label))
    }
    fn account_lock(&self) -> Result<fs::File> {
        lock(&self.path().with_extension("lock"))
    }
    async fn refresh_lock(&self) -> Result<fs::File> {
        // 刷新和身份复核分别最多等待 35 秒和 20 秒。仅竞争锁时等待，不改变会话锁语义。
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                match self.account_lock() {
                    Err(e)
                        if matches!(
                            e.downcast_ref::<fs::TryLockError>(),
                            Some(fs::TryLockError::WouldBlock)
                        ) =>
                    {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    result => return result,
                }
            }
        })
        .await
        .context("等待其他进程更新 ChatGPT 授权超时，请稍后重试")?
    }
    fn read(&self) -> Result<Registration> {
        let path = self.path();
        if !path.try_exists()? {
            return Ok(Registration::default());
        }
        let bytes = fs::read(path)?;
        ensure!(bytes.len() <= 512 * 1024, "本地授权文件过大");
        serde_json::from_slice(&protect(&bytes, false)?).context("本地授权格式不兼容，原文件已保留")
    }
    fn save(&self, reg: &Registration) -> Result<()> {
        let json = Zeroizing::new(serde_json::to_vec(reg)?);
        atomic(&self.path(), &protect(&json, true)?)
    }
    pub fn account(&self) -> Result<String> {
        let r = self.read()?;
        r.active()?;
        Ok(r.key())
    }
    pub fn signed_in(&self) -> Result<bool> {
        Ok(self.read()?.active().is_ok())
    }
    pub fn has_legacy(&self) -> Result<bool> {
        if !cfg!(windows) || !self.read()?.client.is_empty() || self.label != "default" {
            return Ok(false);
        }
        Ok(std::env::var_os("USERPROFILE").is_some_and(|path| {
            PathBuf::from(path)
                .join(".plan-bridge/registration.json")
                .is_file()
        }))
    }
    pub fn status(&self) -> Result<String> {
        let r = self.read()?;
        let state = match &r.tokens {
            None => "未登录",
            Some(t) if t.expires <= now() + 90 => "下次联网时需要刷新",
            Some(t) if granted(&t.scope) => "已保存套餐授权",
            _ => "未授权套餐推理",
        };
        let key = if r.client.is_empty() {
            "—".to_owned()
        } else {
            r.key()[..10].to_owned()
        };
        Ok(format!(
            "ChatGPT · {} · 账号标识 {} · {state}",
            self.label, key
        ))
    }

    pub(crate) async fn access(&self, account: &str) -> Result<Zeroizing<String>> {
        self.access_with(account, async |client, refresh| {
            self.oauth(client)
                .refresh(RefreshTokenGrant {
                    refresh_token: refresh,
                    resource: Some(RESOURCE),
                    refresh_reason: None,
                })
                .await
                .map_err(grant_error)
        })
        .await
    }
    async fn access_with(
        &self,
        account: &str,
        refresh: impl AsyncFnOnce(&str, &str) -> Result<TokenReply>,
    ) -> Result<Zeroizing<String>> {
        let mut reg = self.read()?;
        ensure!(reg.key() == account, "授权已切换，请重开会话");
        if reg.active()?.expires <= now() + 90 {
            // Serialize token rotation across independent CLI processes. Re-read
            // inside the lock to use another process's newly saved refresh token.
            let _lock = self.refresh_lock().await?;
            reg = self.read()?;
            ensure!(reg.key() == account, "授权已切换");
            let old = reg.active()?;
            if old.expires <= now() + 90 {
                let reply = refresh(&reg.client, &old.refresh).await;
                let reply = match reply {
                    Ok(r) => r,
                    Err(e) if e.is::<ExpiredGrant>() => {
                        reg.tokens = None;
                        self.save(&reg)?;
                        bail!("套餐授权已失效，请在会话内使用 /login 重新授权")
                    }
                    Err(e) => return Err(e),
                };
                if let Some(id) = reply.id_token.as_deref() {
                    let hash = self.verify(id, &reg.client, None).await?;
                    ensure!(hash == reg.subject_hash, "账号身份变化，已停止刷新");
                }
                let tokens = reply.tokens(Some(old))?;
                reg.tokens = Some(tokens);
                self.save(&reg)?;
            }
        }
        Ok(Zeroizing::new(reg.active()?.access.clone()))
    }

    fn oauth<'a>(&'a self, client_id: &'a str) -> OAuthClient<'a> {
        OAuthClient::new(
            &self.grants,
            TokenEndpoint {
                url: TOKEN,
                client_id,
                encoding: TokenEncoding::Form,
                timeout: Some(Duration::from_secs(35)),
                error_body_limit: ErrorBodyLimit::Bytes(64 * 1024),
            },
        )
    }
    async fn public_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let resp = self
            .net
            .get(url)
            .timeout(Duration::from_secs(20))
            .send()
            .await?
            .error_for_status()?;
        ensure!(
            resp.content_length().unwrap_or(0) < 1024 * 1024,
            "身份验证资料异常"
        );
        Ok(resp.json().await?)
    }
    async fn discovery(&self) -> Result<Discovery> {
        let d: Discovery = self
            .public_json("https://auth.openai.com/.well-known/openid-configuration")
            .await?;
        ensure!(
            d.issuer == ISSUER
                && d.jwks_uri == JWKS
                && d.authorization_endpoint == AUTHORIZE
                && d.token_endpoint == TOKEN,
            "OpenAI 登录配置变化，请核对上游版本"
        );
        Ok(d)
    }
    pub async fn check_discovery(&self) -> Result<()> {
        self.discovery().await?;
        let jwks: JwkSet = self.public_json(JWKS).await?;
        ensure!(!jwks.keys.is_empty(), "身份签名密钥不可用");
        Ok(())
    }
    async fn verify(&self, id: &str, client: &str, nonce: Option<&str>) -> Result<String> {
        let keys: JwkSet = self.public_json(JWKS).await?;
        validate_id(id, &keys, client, nonce)
    }
    pub async fn logout(&self) -> Result<bool> {
        self.logout_with(async |client, refresh| self.revoke(client, refresh).await)
            .await
    }
    async fn logout_with(&self, revoke: impl AsyncFnOnce(&str, &str) -> bool) -> Result<bool> {
        let _lock = self.account_lock()?;
        let mut r = self.read()?;
        let Some(t) = r.tokens.take() else {
            return Ok(true);
        };
        let revoked = revoke(&r.client, &t.refresh).await;
        self.save(&r)?;
        Ok(revoked)
    }
    async fn revoke(&self, client: &str, refresh: &str) -> bool {
        if let Ok(d) = self.discovery().await
            && let Some(endpoint) = d.revocation_endpoint
            && endpoint.starts_with("https://auth.openai.com/")
        {
            for delay in [0, 250, 1000] {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                let res = self
                    .net
                    .post(&endpoint)
                    .form(&[
                        ("token", refresh),
                        ("token_type_hint", "refresh_token"),
                        ("client_id", client),
                    ])
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await;
                if let Ok(resp) = res {
                    if resp.status().as_u16() == 200 {
                        return true;
                    }
                    if !resp.status().is_server_error() {
                        break;
                    }
                }
            }
        }
        false
    }
}
#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    revocation_endpoint: Option<String>,
}
#[derive(Debug)]
struct ExpiredGrant;
impl std::fmt::Display for ExpiredGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("本次授权已过期，请在会话内重新登录")
    }
}
impl std::error::Error for ExpiredGrant {}
#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    scope: Option<String>,
    expires_in: u64,
    token_type: Option<String>,
}
impl TokenReply {
    fn tokens(self, old: Option<&Tokens>) -> Result<Tokens> {
        ensure!(
            self.token_type
                .as_deref()
                .is_none_or(|t| t.eq_ignore_ascii_case("bearer")),
            "未知的 OAuth 令牌类型"
        );
        let scope = self
            .scope
            .or_else(|| old.map(|o| o.scope.clone()))
            .unwrap_or_default();
        ensure!(granted(&scope), "没有授予 ChatGPT 套餐推理权限");
        let refresh = self
            .refresh_token
            .or_else(|| old.map(|o| o.refresh.clone()))
            .context("缺少刷新令牌")?;
        let id = self
            .id_token
            .or_else(|| old.map(|o| o.id.clone()))
            .context("缺少身份令牌")?;
        ensure!(
            !self.access_token.is_empty()
                && !refresh.is_empty()
                && !id.is_empty()
                && self.expires_in > 0,
            "不完整的授权"
        );
        Ok(Tokens {
            access: self.access_token,
            refresh,
            id,
            scope,
            expires: now().saturating_add(self.expires_in),
        })
    }
}
#[derive(Deserialize, Clone)]
struct Identity {
    sub: String,
    nonce: Option<String>,
    azp: Option<String>,
}
fn validate_id(id: &str, keys: &JwkSet, client: &str, nonce: Option<&str>) -> Result<String> {
    let h = decode_header(id).context("身份令牌头无效")?;
    ensure!(h.alg == Algorithm::RS256, "不支持的 ID 签名算法");
    let key = keys
        .find(h.kid.as_deref().context("签名缺少密钥标识")?)
        .context("身份签名密钥不可用")?;
    let mut v = Validation::new(Algorithm::RS256);
    v.set_issuer(&[ISSUER]);
    v.set_audience(&[client]);
    v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    v.leeway = 0;
    v.validate_nbf = true;
    let identity = decode::<Identity>(id, &DecodingKey::from_jwk(key)?, &v)
        .map_err(|_| anyhow::anyhow!("身份令牌未通过 OpenAI 签名、签发方、受众或有效期检查"))?
        .claims;
    ensure!(
        !identity.sub.is_empty() && identity.azp.as_deref().is_none_or(|v| v == client),
        "身份或授权方不匹配"
    );
    if let Some(n) = nonce {
        ensure!(identity.nonce.as_deref() == Some(n), "身份 nonce 不一致");
    }
    Ok(subject_hash(&identity.sub))
}

// The official OAuth client decodes and redacts rejections. Only local
// recovery decisions and the public HTTP status cross into the UI.
fn grant_error(e: OAuthError) -> anyhow::Error {
    match e {
        OAuthError::Rejected(r)
            if matches!(
                r.detail.error_code(),
                Some(
                    "invalid_grant"
                        | "invalid_refresh_token"
                        | "token_expired"
                        | "refresh_token_expired"
                        | "refresh_token_invalidated"
                        | "refresh_token_reused"
                )
            ) =>
        {
            ExpiredGrant.into()
        }
        OAuthError::Rejected(r) => {
            anyhow::anyhow!("订阅授权返回 HTTP {}，请稍后重试", r.status.as_u16())
        }
        OAuthError::Transport(_) => anyhow::anyhow!("订阅授权请求失败，请检查网络"),
        OAuthError::InvalidResponse => anyhow::anyhow!("授权响应格式无效"),
    }
}
