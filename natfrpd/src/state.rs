//! 全局状态: 配置、隧道仓库、日志环形缓冲、会话

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex, RwLock};

use crate::auth::SessionStore;
use crate::config::Config;

// ---------- 日志 ----------

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    /// "2006-01-02 15:04:05"
    pub t: String,
    /// info / warn / err
    pub l: String,
    /// 来源: service / tunnel:<id>:<name> / frpc:<id>
    pub s: String,
    pub d: String,
}

pub const LOG_RING: usize = 2000;

#[derive(Clone)]
pub struct Logger {
    pub ring: Arc<Mutex<VecDeque<LogLine>>>,
    pub tx: broadcast::Sender<LogLine>,
}

impl Logger {
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(256);
        Self {
            ring: Arc::new(Mutex::new(VecDeque::with_capacity(LOG_RING))),
            tx,
        }
    }

    pub async fn push(&self, level: &str, source: &str, msg: &str) {
        let line = LogLine {
            t: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            l: level.to_string(),
            s: source.to_string(),
            d: msg.to_string(),
        };
        // 原版语义: log_stdout=true 时打到 stdout（procd 会送进 syslog）
        let mut ring = self.ring.lock().await;
        if ring.len() >= LOG_RING {
            ring.pop_front();
        }
        ring.push_back(line.clone());
        drop(ring);
        let _ = self.tx.send(line);
    }
}

// ---------- 隧道 ----------

/// 一条隧道 = 一个 frpc 实例（数据面复用官方 natfrp-frpc）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tunnel {
    pub id: u64,
    pub name: String,
    /// 代理类型: tcp / udp / http / https / stcp
    #[serde(rename = "type", default = "default_ptype")]
    pub proxy_type: String,
    /// 展示别名（兼容原版"节点"概念）；同时作为 server_addr 的默认来源
    #[serde(default)]
    pub node: String,
    pub server_addr: String,
    pub server_port: u16,
    /// 服务器认证 token（frpc 配置用；文件 0600 保存）
    #[serde(default)]
    pub auth_token: String,
    #[serde(default = "default_local_ip")]
    pub local_ip: String,
    pub local_port: u16,
    #[serde(default)]
    pub remote_port: Option<u16>,
    #[serde(default)]
    pub custom_domains: Vec<String>,
    #[serde(default)]
    pub subdomain: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    /// frpc 崩溃自动重启（procd respawn 等价）
    #[serde(default = "default_true")]
    pub auto_restart: bool,
}

fn default_ptype() -> String {
    "tcp".into()
}
fn default_local_ip() -> String {
    "127.0.0.1".into()
}
fn default_true() -> bool {
    true
}

impl Tunnel {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("name is required".into());
        }
        if self.server_addr.is_empty() {
            return Err("server_addr is required".into());
        }
        if self.local_port == 0 {
            return Err("local_port is required".into());
        }
        match self.proxy_type.as_str() {
            "tcp" | "udp" => {
                if self.remote_port.is_none() {
                    return Err(format!("{} tunnel requires remote_port", self.proxy_type));
                }
            }
            "http" | "https" => {
                if self.custom_domains.is_empty() && self.subdomain.is_none() {
                    return Err(format!(
                        "{} tunnel requires custom_domains or subdomain",
                        self.proxy_type
                    ));
                }
            }
            "stcp" => {}
            other => return Err(format!("unsupported proxy type: {other}")),
        }
        Ok(())
    }

    /// 生成 frpc TOML 配置（现代 frp TOML 格式）
    pub fn to_frpc_toml(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("serverAddr = \"{}\"\n", self.server_addr));
        s.push_str(&format!("serverPort = {}\n", self.server_port));
        if !self.auth_token.is_empty() {
            s.push_str(&format!(
                "auth.token = \"{}\"\n",
                self.auth_token.replace('"', "\\\"")
            ));
        }
        s.push_str(&format!(
            "log.level = \"info\"\n\n[[proxies]]\nname = \"{}\"\ntype = \"{}\"\n",
            self.name.replace('"', "\\\""),
            self.proxy_type
        ));
        s.push_str(&format!("localIP = \"{}\"\n", self.local_ip));
        s.push_str(&format!("localPort = {}\n", self.local_port));
        if let Some(rp) = self.remote_port {
            s.push_str(&format!("remotePort = {}\n", rp));
        }
        if !self.custom_domains.is_empty() {
            let doms: Vec<String> = self
                .custom_domains
                .iter()
                .map(|d| format!("\"{}\"", d.replace('"', "\\\"")))
                .collect();
            s.push_str(&format!("customDomains = [{}]\n", doms.join(", ")));
        }
        if let Some(sd) = &self.subdomain {
            s.push_str(&format!("subdomain = \"{}\"\n", sd.replace('"', "\\\"")));
        }
        s
    }
}

// ---------- 运行态 ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcState {
    Stopped,
    Starting,
    Running,
    Crashed,
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelRuntime {
    pub state: ProcState,
    pub pid: Option<u32>,
    #[serde(skip)]
    pub started_at: Option<std::time::Instant>,
    pub restarts: u32,
    pub last_exit: Option<i32>,
    /// 手动停止标记（监督循环看到后不再 respawn）
    #[serde(skip)]
    pub auto_stop_flag: bool,
}

impl Default for TunnelRuntime {
    fn default() -> Self {
        Self {
            state: ProcState::Stopped,
            pid: None,
            started_at: None,
            restarts: 0,
            last_exit: None,
            auto_stop_flag: false,
        }
    }
}

pub struct AppState {
    wd: PathBuf,
    pub config: RwLock<Config>,
    pub tunnels: RwLock<Vec<Tunnel>>,
    pub runtimes: RwLock<std::collections::HashMap<u64, TunnelRuntime>>,
    pub logger: Logger,
    pub sessions: SessionStore,
    pub started: std::time::Instant,
    pub frpc_path: String,
    /// 控制 run_tunnel 循环退出（shutdown 时通知）
    pub shutdown: tokio::sync::watch::Sender<bool>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
}

impl AppState {
    pub fn new(wd: PathBuf, cfg: Config, frpc_path: String) -> Result<Arc<Self>, String> {
        let tunnels = load_tunnels(&wd)?;
        // 序号衔接: 新隧道 ID 从最大已存 ID 之后开始
        crate::frpc::init_seq(tunnels.iter().map(|t| t.id).max().unwrap_or(0));
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        Ok(Arc::new(Self {
            wd,
            config: RwLock::new(cfg),
            tunnels: RwLock::new(tunnels),
            runtimes: RwLock::new(std::collections::HashMap::new()),
            logger: Logger::new(),
            sessions: SessionStore::new(),
            started: std::time::Instant::now(),
            frpc_path,
            shutdown,
            shutdown_rx,
        }))
    }

    pub fn workdir(&self) -> &Path {
        &self.wd
    }

    pub async fn config(&self) -> Config {
        self.config.read().await.clone()
    }

    pub async fn save_config(&self) -> Result<(), String> {
        self.config.read().await.save(&Config::path(&self.wd))
    }

    pub fn log(&self, level: &str, source: &str, msg: &str) {
        // 同步入口: 落 stdout（等价原版 log_stdout），再异步入环
        if level == "err" {
            eprintln!("[{level}] [{source}] {msg}");
        } else {
            println!("[{level}] [{source}] {msg}");
        }
        let logger = self.logger.clone();
        let level = level.to_string();
        let source = source.to_string();
        let msg = msg.to_string();
        tokio::spawn(async move {
            logger.push(&level, &source, &msg).await;
        });
    }

    pub fn shutdown_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_rx.clone()
    }

    pub async fn persist_tunnels(&self) -> Result<(), String> {
        let dir = self.wd.join("tunnels");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let list = self.tunnels.read().await.clone();
        let body = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?;
        let path = dir.join("tunnels.json");
        let tmp = dir.join("tunnels.json.tmp");
        std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

fn load_tunnels(wd: &Path) -> Result<Vec<Tunnel>, String> {
    let path = wd.join("tunnels").join("tunnels.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("read tunnels.json: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse tunnels.json: {e}"))
}
