//! Agent Host Protocol server. A single harness advertises two disjoint sets
//! of models. The client sends a model selection on each chat/turnStarted.
mod approvals;
mod io;
mod serve;
mod state;
mod usage;
mod worker;
use crate::{
    agent::Integration,
    engine::{Conversation, Services, Source},
    events::Event,
    storage::Record,
};
use ahp::ahp_types::state::{ChatState, SessionActiveClient};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
pub use serve::{listen, serve};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ROOT: &str = "ahp-root://";
const PROVIDER: &str = "hydra-fusion-copilot";
const MAX_IMAGES: usize = 4;
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_ENCODED_IMAGE: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;
fn now() -> String {
    jiff::Timestamp::now().to_string()
}
fn uri(s: &str, id: &str) -> String {
    format!("ahp-{s}:/{id}")
}
fn id_for<'a>(channel: &'a str, kind: &str) -> Result<&'a str> {
    let id = channel
        .strip_prefix(&format!("ahp-{kind}:/"))
        .context("无效的 Agent Host 通道")?;
    ensure!(Uuid::parse_str(id)?.to_string() == id, "会话标识无效");
    Ok(id)
}
fn label(source: Source, slug: &str) -> String {
    format!("{}:{slug}", source.id())
}
fn local_file_uri(value: &str) -> Result<std::path::PathBuf> {
    let url = url::Url::parse(value)?;
    ensure!(
        url.scheme() == "file" && url.host_str().is_none(),
        "只接受本机目录"
    );
    let path = url
        .to_file_path()
        .map_err(|_| anyhow::anyhow!("本机文件 URI 无效"))?;
    ensure!(crate::permission::local_disk(&path), "只接受本机磁盘路径");
    Ok(path)
}

type Channel = broadcast::Sender<Arc<Value>>;
#[derive(Default)]
struct Store {
    seq: u64,
    rooms: HashMap<String, Room>,
    connections: HashMap<String, usize>,
    restricted: bool,
}
struct Room {
    chat: ChatState,
    active_clients: Vec<SessionActiveClient>,
    subscribers: HashMap<String, usize>,
    independent_title: bool,
    seeded_draft: bool,
    meta: Value,
    summary: Value,
    approval: approvals::Approval,
    protected: Vec<approvals::SensitiveLocation>,
    model: Option<Value>,
    record: Option<Record>,
    conversation: Option<Conversation>,
    active: Option<Active>,
    used: HashSet<String>,
}
struct Active {
    id: String,
    cancel: CancellationToken,
    cancellation: Option<(Value, Value)>,
    approvals: HashMap<String, oneshot::Sender<bool>>,
    inputs: HashMap<String, io::PendingInput>,
}
pub struct Host {
    services: Arc<Services>,
    dir: String,
    store: Mutex<Store>,
    channel: Channel,
    integration: Integration,
    stop: CancellationToken,
    #[cfg(all(test, windows))]
    login_fixture: std::sync::OnceLock<std::path::PathBuf>,
}

impl Host {
    pub fn new(services: Arc<Services>, integration: Integration) -> Result<Arc<Self>> {
        let dir = url::Url::from_directory_path(&services.cwd)
            .map_err(|_| anyhow::anyhow!("工作目录无法转换为 URI"))?;
        let host = Arc::new(Self {
            services,
            dir: dir.to_string(),
            store: Mutex::new(Store::default()),
            channel: broadcast::channel(2048).0,
            integration,
            stop: CancellationToken::new(),
            #[cfg(all(test, windows))]
            login_fixture: Default::default(),
        });
        host.restore()?;
        Ok(host)
    }
    pub fn stop(&self) {
        self.stop.cancel();
        for room in self.store.lock().rooms.values_mut() {
            if let Some(active) = &mut room.active {
                active.cancel.cancel();
            }
        }
    }
    fn agents(&self) -> Value {
        let mut models = vec![];
        for source in [Source::ChatGpt, Source::Copilot] {
            if let Some(c) = self.services.ready(source) {
                for m in &c.models {
                    let mut schema = json!({"type":"object","properties":{}});
                    if !m.efforts.is_empty() {
                        let levels: Vec<&str> = std::iter::once("auto")
                            .chain(m.efforts.iter().map(String::as_str))
                            .collect();
                        schema["properties"]["thinkingLevel"] = json!({
                            "title":"思考强度","type":"string","enum":levels,"default":"auto",
                            "enumLabels":levels.iter().map(|&v|match v{"auto"=>"自动","minimal"=>"最小","low"=>"低","medium"=>"中","high"=>"高","xhigh"=>"极高","max"=>"最大","ultra"=>"超高",s=>s}).collect::<Vec<_>>()});
                    }
                    if source == Source::ChatGpt {
                        let sizes: Vec<u32> = m.windows().into_iter().collect();
                        schema["properties"]["contextSize"] = json!({
                            "title":"上下文长度","type":"number","enum":sizes,"default":m.window,
                            "enumLabels":sizes.iter().map(|n|if *n%1000==0{format!("{}K",n/1000)}else{n.to_string()}).collect::<Vec<_>>()});
                    }
                    let mut model = json!({"id":label(source,&m.slug),"provider":PROVIDER,
                        "name":format!("{} · {}",source.title(),m.name),"vendor":source.title(),
                        "supportsVision":m.vision,"configSchema":schema});
                    if !m.inferred_window {
                        model["maxContextWindow"] = m.max_window.into();
                        if source == Source::ChatGpt {
                            if let Ok(profile) = m.profile("max", "auto") {
                                model["maxOutputTokens"] = profile.output.into();
                                model["maxPromptTokens"] = profile.prompt().into();
                            }
                        } else if let Some(max) = m.max_output {
                            model["maxOutputTokens"] = max.into();
                        }
                    }
                    models.push(model);
                }
            } else {
                models.push(json!({"id":label(source,"@connect"),"provider":PROVIDER,
                    "name":format!("{} · 登录或重新连接",source.title()),"vendor":source.title()}));
            }
        }
        json!([{"provider":PROVIDER,"displayName":"HydraFusionCopilot","description":"选择订阅后由 Copilot 执行工具。切换时保留可见问答。","models":models}])
    }
    fn notify(&self, method: &str, params: Value) {
        let _ = self.channel.send(Arc::new(
            json!({"jsonrpc":"2.0","method":method,"params":params}),
        ));
    }
    fn root_snapshot(&self, read_agents: impl FnOnce() -> Value) -> Value {
        // 先取序号，目录读取期间发布的更新必须仍能通过订阅过滤。
        let store = self.store.lock();
        let (seq, active) = (store.seq, store.rooms.len());
        drop(store);
        json!({"resource":ROOT,"fromSeq":seq,"state":{"agents":read_agents(),"activeSessions":active}})
    }
    fn publish_agents(&self) {
        let mut store = self.store.lock();
        let agents = self.agents();
        store.seq += 1;
        self.notify("action",json!({"channel":ROOT,"serverSeq":store.seq,"action":{"type":"root/agentsChanged","agents":agents}}));
    }
    fn verify_dir(&self, value: &Value) -> Result<()> {
        if value.is_null() {
            return Ok(());
        }
        let dirs = value.as_array().context("目录格式不正确")?;
        ensure!(dirs.len() <= 1, "当前宿主只开放启动目录");
        if let Some(d) = dirs.first() {
            let path = local_file_uri(d.as_str().context("目录不是 URI")?)?;
            ensure!(
                path.canonicalize()? == self.services.cwd.canonicalize()?,
                "请在 Agent Host 的启动目录中创建会话"
            );
        }
        Ok(())
    }
}
