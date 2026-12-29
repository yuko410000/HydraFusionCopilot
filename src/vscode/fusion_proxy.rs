//! 分流原生 Fusion 编排，可选让 Runtime 共享的模型目录使用同一出口。
use crate::{router::upstream_error, storage};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{CopilotHttpRequest, CopilotHttpResponse, CopilotRequestError};
use futures::StreamExt;
use parking_lot::Mutex;
use reqwest::{Client, Proxy, header::HeaderMap, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::ErrorKind,
    num::NonZeroU16,
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;

const FILE: &str = "fusion-proxy.json";

#[derive(clap::Subcommand)]
pub enum FusionProxyCommand {
    /// 显示配置来源与内容，不连接代理
    Show,
    /// 关闭专用出口，恢复 SDK 默认转发（不是强制直连）
    Off,
    /// 不使用应用层代理，直接连接 GitHub Fusion
    Direct {
        /// 同时分流 Copilot 共享模型目录，可能影响普通会话可选型号
        #[arg(long)]
        include_catalog: bool,
    },
    /// 指定无凭据的 http://、https:// 或 socks5h:// 代理
    Set {
        url: String,
        /// 同时分流 Copilot 共享模型目录，可能影响普通会话可选型号
        #[arg(long)]
        include_catalog: bool,
    },
    /// 通过 SOCKS5h 复用宿主 HTTPS_PROXY 的 HTTP 混合端口，可限定端口号
    Mixed {
        port: Option<NonZeroU16>,
        /// 同时分流 Copilot 共享模型目录，可能影响普通会话可选型号
        #[arg(long)]
        include_catalog: bool,
    },
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum Config {
    Sdk {},
    Direct {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_catalog: bool,
    },
    Proxy {
        url: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_catalog: bool,
    },
    Mixed {
        #[serde(skip_serializing_if = "Option::is_none")]
        port: Option<NonZeroU16>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_catalog: bool,
    },
}

impl Config {
    fn includes_catalog(&self) -> bool {
        match self {
            Self::Sdk {} => false,
            Self::Direct { include_catalog }
            | Self::Proxy {
                include_catalog, ..
            }
            | Self::Mixed {
                include_catalog, ..
            } => *include_catalog,
        }
    }
}

fn read(root: &Path) -> Result<(Config, &'static str)> {
    match fs::read(root.join("vscode").join(FILE)) {
        Ok(bytes) => {
            let data = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
            let config = serde_json::from_slice(data).map_err(|e| {
                anyhow::anyhow!(
                    "Fusion 分流配置无效：{FILE} 第 {} 行第 {} 列，请检查模式和字段",
                    e.line(),
                    e.column()
                )
            })?;
            return Ok((config, "JSON"));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("无法读取 Fusion 分流配置 fusion-proxy.json"),
    }
    // 显式 sdk 也优先于旧文件，关闭分流时无需删除用户原来的端口设置。
    #[cfg(target_os = "linux")]
    match fs::read_to_string(root.join("vscode/fusion-socks5-port")) {
        Ok(raw) => {
            let port = raw.trim().parse().context("旧版 Fusion 混合端口无效")?;
            return Ok((
                Config::Mixed {
                    port: Some(port),
                    include_catalog: false,
                },
                "旧版 fusion-socks5-port",
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("无法读取 fusion-socks5-port"),
    }
    Ok((Config::Sdk {}, "默认"))
}

fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value).context("Fusion 代理地址无效")?;
    let (_, authority) = value.split_once("://").context("Fusion 代理地址缺少协议")?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    ensure!(
        matches!(url.scheme(), "http" | "https" | "socks5h")
            && url.has_host()
            && url.port_or_known_default().is_some_and(|p| p != 0)
            && !authority.ends_with(':')
            && !authority.contains(['@', '/', '\\', '?', '#'])
            && !value.chars().any(|c| c.is_control() || c.is_whitespace())
            && url.as_str().parse::<http::Uri>().is_ok(),
        "Fusion 代理应为 http://、https:// 或 socks5h:// 主机和端口，不支持凭据、路径或参数"
    );
    Ok(url)
}

fn mixed_endpoint(value: &str, port: Option<NonZeroU16>) -> Result<Url> {
    let url = endpoint(value)?;
    ensure!(
        url.scheme() == "http",
        "混合模式要求 HTTPS_PROXY 为 HTTP 代理"
    );
    let actual = url
        .port_or_known_default()
        .context("HTTPS_PROXY 缺少端口")?;
    ensure!(
        port.is_none_or(|p| p.get() == actual),
        "HTTPS_PROXY 与 Fusion 限定的混合端口不匹配"
    );
    let host = url.host_str().context("HTTPS_PROXY 缺少主机")?;
    endpoint(&format!("socks5h://{host}:{actual}"))
}

pub fn configure_fusion_proxy(root: &Path, action: Option<FusionProxyCommand>) -> Result<()> {
    use FusionProxyCommand::*;
    let path = root.join("vscode").join(FILE);
    let config = match action.unwrap_or(Show) {
        Show => {
            let (config, source) = read(root)?;
            if let Config::Proxy { url, .. } = &config {
                endpoint(url)?;
            }
            println!(
                "Fusion 分流（{source}）· {}\n{}",
                path.display(),
                serde_json::to_string_pretty(&config)?
            );
            return Ok(());
        }
        Off => Config::Sdk {},
        Direct { include_catalog } => Config::Direct { include_catalog },
        Set {
            url,
            include_catalog,
        } => {
            endpoint(&url)?;
            Config::Proxy {
                url,
                include_catalog,
            }
        }
        Mixed {
            port,
            include_catalog,
        } => Config::Mixed {
            port,
            include_catalog,
        },
    };
    let data = serde_json::to_string_pretty(&config)?;
    storage::atomic(&path, data.as_bytes())?;
    println!(
        "已保存 Fusion 分流 · {}\n{data}\n下次请求生效；切换目录出口后请重启 Agent Host 刷新已缓存的模型目录。",
        path.display()
    );
    Ok(())
}

pub(super) struct FusionProxy {
    root: PathBuf,
    cached: Mutex<Option<(Config, Client)>>,
}

pub(super) enum Target {
    Route,
    Catalog,
}

impl FusionProxy {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            cached: Mutex::new(None),
        }
    }

    pub(super) fn client(&self, target: Target) -> Result<Option<Client>> {
        // 目录可在创建会话前加载，不能根据当前会话选项判断是否分流。
        let (config, _) = read(&self.root)?;
        if matches!(target, Target::Catalog) && !config.includes_catalog() {
            return Ok(None);
        }
        let mut cached = self.cached.lock();
        if let Some((prev, client)) = &*cached
            && prev == &config
        {
            return Ok(Some(client.clone()));
        }
        let proxy = match &config {
            Config::Sdk {} => {
                *cached = None;
                return Ok(None);
            }
            Config::Direct { .. } => None,
            Config::Proxy { url, .. } => Some(endpoint(url)?),
            Config::Mixed { port, .. } => {
                let value = env::var_os("HTTPS_PROXY")
                    .or_else(|| env::var_os("https_proxy"))
                    .context("Fusion 混合模式需要宿主提供 HTTPS_PROXY")?;
                Some(mixed_endpoint(
                    value.to_str().context("HTTPS_PROXY 编码无效")?,
                    *port,
                )?)
            }
        };
        let client = client(proxy)?;
        *cached = Some((config, client.clone()));
        Ok(Some(client))
    }
}

fn client(proxy: Option<Url>) -> Result<Client> {
    let mut builder = Client::builder()
        .use_native_tls()
        .https_only(true)
        .no_proxy();
    if let Some(url) = proxy {
        builder = builder.proxy(Proxy::https(url)?);
    }
    builder
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .context("无法初始化 Fusion 专用连接")
}

pub(super) async fn send(
    client: &Client,
    request: CopilotHttpRequest,
) -> Result<CopilotHttpResponse> {
    // 与 SDK 的 forward_http 一致，连接专用头由新连接生成。
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        if !matches!(
            name.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "keep-alive"
                | "upgrade"
                | "proxy-connection"
                | "proxy-authorization"
                | "te"
                | "trailer"
        ) && !name.as_str().starts_with("sec-websocket")
        {
            headers.append(name, value.clone());
        }
    }

    let request_builder = match request.method.as_str() {
        "GET" if request.body.is_empty() => client.get(request.url),
        "POST" => client.post(request.url).body(request.body),
        _ => anyhow::bail!("不支持此 Fusion 分流请求"),
    }
    .headers(headers);
    let response = tokio::select! {
        _ = request.cancel.cancelled() => anyhow::bail!("Fusion 已取消"),
        result = request_builder.send() => result.map_err(|e| {
            if e.is_timeout() {
                upstream_error(504, "Fusion 专用出口请求超时")
            } else {
                upstream_error(502, "无法通过 Fusion 专用出口连接 GitHub Copilot")
            }
        })?,
    };
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .bytes_stream()
        .map(|chunk| chunk.map_err(|_| CopilotRequestError::message("Fusion 专用出口响应中断")));
    Ok(CopilotHttpResponse::new(
        status.as_u16(),
        status.canonical_reason().map(str::to_owned),
        headers,
        Box::pin(body),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use copilot_sdk::test_support::http_handler_inputs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn catalog_forwarding_keeps_get_query_and_response() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/models"))
            .and(wiremock::matchers::query_param("version", "1"))
            .and(wiremock::matchers::header("accept", "application/json"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("catalog"))
            .expect(1)
            .mount(&server)
            .await;
        let mut headers = HeaderMap::new();
        headers.insert("accept", "application/json".parse()?);
        let (req, _) = http_handler_inputs(
            "catalog",
            "GET",
            format!("{}/models?version=1", server.uri()),
            headers,
            b"",
        );
        let mut reply = send(&Client::builder().no_proxy().build()?, req).await?;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body.next().await.unwrap()?.as_ref(), b"catalog");
        Ok(())
    }

    #[tokio::test]
    async fn fusion_uses_remote_dns_and_stops_if_socks_refuses() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let root = tempfile::tempdir()?;
        let route = FusionProxy::new(root.path().to_owned());
        configure_fusion_proxy(
            root.path(),
            Some(FusionProxyCommand::Set {
                url: format!("socks5h://{addr}"),
                include_catalog: false,
            }),
        )?;
        let client = route.client(Target::Route)?.context("未使用 SOCKS5h")?;
        let (req, _) = http_handler_inputs(
            "test",
            "POST",
            "https://fusion.invalid/model/fusion",
            HeaderMap::new(),
            b"{}",
        );
        let proxy = async {
            let (mut socket, _) = listener.accept().await?;
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).await?;
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).await?;
            let mut connect = [0; 5];
            socket.read_exact(&mut connect).await?;
            assert_eq!(&connect[..4], &[5, 1, 0, 3]);
            let mut host = vec![0; connect[4] as usize];
            socket.read_exact(&mut host).await?;
            assert_eq!(host, b"fusion.invalid");
            assert_eq!(socket.read_u16().await?, 443);
            socket.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, accepted) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(send(&client, req), proxy)
        })
        .await?;
        accepted?;
        let error = result.err().context("SOCKS5 拒绝后不应继续请求")?;
        assert_eq!(crate::router::upstream_status(&error), Some(502));
        Ok(())
    }

    #[tokio::test]
    async fn direct_and_https_proxy_start_tls_at_the_selected_peer() -> Result<()> {
        for direct in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let (client, target) = if direct {
                (client(None)?, format!("https://{addr}/model/fusion"))
            } else {
                (
                    client(Some(endpoint(&format!("https://{addr}"))?))?,
                    "https://fusion.invalid/model/fusion".into(),
                )
            };
            let (req, _) = http_handler_inputs("test", "POST", target, HeaderMap::new(), b"{}");
            let peer = async {
                let (mut socket, _) = listener.accept().await?;
                let mut prefix = [0; 2];
                socket.read_exact(&mut prefix).await?;
                assert_eq!(prefix, [0x16, 0x03], "应先与所选端点进行 TLS 握手");
                Ok::<_, anyhow::Error>(())
            };
            let (result, accepted) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(send(&client, req), peer)
            })
            .await?;
            accepted?;
            assert!(result.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn route_reloads_json_and_never_reuses_a_bad_or_disabled_proxy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("vscode").join(FILE);
        let route = FusionProxy::new(root.path().to_owned());
        assert!(route.client(Target::Route)?.is_none());
        configure_fusion_proxy(
            root.path(),
            Some(FusionProxyCommand::Direct {
                include_catalog: true,
            }),
        )?;
        assert!(route.client(Target::Catalog)?.is_some());
        assert!(route.client(Target::Route)?.is_some());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        fs::write(
            &path,
            format!(r#"{{"mode":"proxy","url":"http://{addr}"}}"#),
        )?;
        let via_http = route.client(Target::Route)?.context("未使用 HTTP 代理")?;
        assert!(route.client(Target::Catalog)?.is_none());
        let (req, _) = http_handler_inputs(
            "test",
            "POST",
            "https://fusion.invalid/model/fusion",
            HeaderMap::new(),
            b"{}",
        );
        let proxy = async {
            let (mut socket, _) = listener.accept().await?;
            let mut line = [0; b"CONNECT fusion.invalid:443 HTTP/1.1\r\n".len()];
            socket.read_exact(&mut line).await?;
            assert_eq!(&line, b"CONNECT fusion.invalid:443 HTTP/1.1\r\n");
            socket.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, accepted) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(send(&via_http, req), proxy)
        })
        .await?;
        accepted?;
        assert!(result.is_err());
        for bad in [
            "{",
            r#"{"mode":"direct","url":"http://localhost:80"}"#,
            r#"{"mode":"mixed","port":0}"#,
            r#"{"mode":"mixed","include_catalog":"true"}"#,
            r#"{"mode":"other"}"#,
        ] {
            fs::write(&path, bad)?;
            assert!(route.client(Target::Route).is_err());
            assert!(route.client(Target::Catalog).is_err());
        }
        configure_fusion_proxy(root.path(), Some(FusionProxyCommand::Off))?;
        assert!(route.client(Target::Route)?.is_none());
        assert!(route.client(Target::Catalog)?.is_none());
        Ok(())
    }

    #[test]
    fn invalid_proxy_is_not_saved_or_disclosed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("vscode").join(FILE);
        configure_fusion_proxy(
            root.path(),
            Some(FusionProxyCommand::Set {
                url: "https://proxy.example:7443".into(),
                include_catalog: false,
            }),
        )?;
        let saved = fs::read(&path)?;
        for url in [
            "socks5://host:1080",
            "socks5h://host:0",
            "http://user:secret@host:1234",
            "http://host/path",
            "https://host?secret",
            "http://host#secret",
            "http://",
            "https:host",
        ] {
            let err = configure_fusion_proxy(
                root.path(),
                Some(FusionProxyCommand::Set {
                    url: url.into(),
                    include_catalog: true,
                }),
            )
            .unwrap_err();
            assert!(!format!("{err:#}").contains("secret"));
            assert_eq!(fs::read(&path)?, saved);
        }
        fs::write(
            &path,
            r#"{"mode":"proxy","url":"http://user:secret@host:7890"}"#,
        )?;
        let err = configure_fusion_proxy(root.path(), None).unwrap_err();
        assert!(!format!("{err:#}").contains("secret"));
        Ok(())
    }

    #[test]
    fn mixed_uses_the_host_proxy_and_checks_an_optional_port() -> Result<()> {
        let port = NonZeroU16::new(7890);
        assert_eq!(
            mixed_endpoint("http://172.20.48.1:7890", port)?.as_str(),
            "socks5h://172.20.48.1:7890"
        );
        assert_eq!(
            mixed_endpoint("http://[::1]:9000/", None)?.as_str(),
            "socks5h://[::1]:9000"
        );
        for url in [
            "http://127.0.0.1:7891",
            "https://127.0.0.1:7890",
            "http://user@127.0.0.1:7890",
        ] {
            assert!(mixed_endpoint(url, port).is_err());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sdk_mode_disables_legacy_mixed_port_without_deleting_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let old = root.path().join("vscode/fusion-socks5-port");
        storage::atomic(&old, b"7890\r\n")?;
        assert!(
            matches!(read(root.path())?.0, Config::Mixed {port:Some(p), include_catalog:false} if p.get()==7890)
        );
        configure_fusion_proxy(root.path(), Some(FusionProxyCommand::Off))?;
        assert!(matches!(read(root.path())?.0, Config::Sdk {}));
        assert_eq!(fs::read(old)?, b"7890\r\n");
        Ok(())
    }
}
