//! config.json —— 与原版 natfrp-service 格式兼容
//!
//! 原版字段（与官方 natfrp-service config.json 对齐）:
//!   token, log_file, log_stdout, webui_port(-1=禁用), webui_host,
//!   webui_pass, update_interval, remote_management, remote_management_key
//! 重写版新增:
//!   webui_pass_hash  PBKDF2 哈希（替代明文 webui_pass，落盘即迁移）
//!   frpc_path        natfrp-frpc 路径（也可用 NATFRP_FRPC_PATH 环境变量）

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::auth;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// SakuraFrp 访问密钥（数据面由 frpc 使用；留空表示未设置）
    #[serde(default)]
    pub token: String,
    /// 日志文件路径；空串表示不落盘（走 syslog 由 init 脚本处理）
    #[serde(default)]
    pub log_file: String,
    #[serde(default = "default_true")]
    pub log_stdout: bool,
    /// WebUI 监听端口；<=0 表示禁用（兼容原版 -1）
    #[serde(default = "default_port")]
    pub webui_port: i32,
    #[serde(default = "default_host")]
    pub webui_host: String,
    /// 明文密码（仅兼容旧 config.json；加载后立刻迁移为哈希并清空）
    #[serde(default)]
    pub webui_pass: String,
    /// pbkdf2-sha256$<iters>$<salt_hex>$<hash_hex>
    #[serde(default)]
    pub webui_pass_hash: String,
    /// 更新检查间隔秒数；-1 禁用（兼容原版 604800 / -1）
    #[serde(default = "default_update_interval")]
    pub update_interval: i64,
    #[serde(default)]
    pub remote_management: bool,
    /// remote-kdf 派生密钥（hex）
    #[serde(default)]
    pub remote_management_key: String,
    #[serde(default)]
    pub frpc_path: String,
}

fn default_true() -> bool {
    true
}
fn default_port() -> i32 {
    4101
}
fn default_host() -> String {
    "0.0.0.0".into()
}
fn default_update_interval() -> i64 {
    -1
}

impl Default for Config {
    fn default() -> Self {
        Self {
            token: String::new(),
            log_file: String::new(),
            log_stdout: default_true(),
            webui_port: default_port(),
            webui_host: default_host(),
            webui_pass: String::new(),
            webui_pass_hash: String::new(),
            update_interval: default_update_interval(),
            remote_management: false,
            remote_management_key: String::new(),
            frpc_path: String::new(),
        }
    }
}

impl Config {
    pub fn path(wd: &Path) -> PathBuf {
        wd.join("config.json")
    }

    /// 加载 config.json；不存在则使用默认值（首次运行）
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| format!("read config.json: {e}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("parse config.json: {e}"))
    }

    /// 保存（原子写 + 0600 权限，凭据不落_world-readable）
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f =
                std::fs::File::create(&tmp).map_err(|e| format!("write config.tmp: {e}"))?;
            f.write_all(body.as_bytes())
                .and_then(|_| f.flush())
                .map_err(|e| format!("write config.tmp: {e}"))?;
        }
        // 0600: token / 派生密钥仅 root 可读
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("rename config.json: {e}"))
    }

    /// 语义化收口：
    /// 1) 明文 webui_pass 迁移为 PBKDF2 哈希并清空（等价原版"用后即焚"）
    /// 2) 密码强度 >= 8 字符（与原版 CBI 校验一致）
    pub fn sanitize(&mut self) -> Result<(), String> {
        if !self.webui_pass.is_empty() {
            if self.webui_pass.len() < 8 {
                return Err("webui_pass must be at least 8 characters".into());
            }
            self.webui_pass_hash = auth::hash_password(&self.webui_pass)?;
            self.webui_pass.clear();
            self.persist_if_possible();
        }
        if !self.webui_pass_hash.is_empty() && !auth::is_valid_hash(&self.webui_pass_hash) {
            return Err("webui_pass_hash format invalid".into());
        }
        if !self.remote_management_key.is_empty()
            && !hex::decode(&self.remote_management_key).is_ok()
        {
            return Err("remote_management_key must be hex".into());
        }
        Ok(())
    }

    fn persist_if_possible(&self) {
        // sanitize 在 workdir 已知前调用时由 main 持久化；此处尽力而为
        if let Ok(wd) = std::env::var("NATFRP_SERVICE_WD") {
            let _ = self.save(&Config::path(Path::new(&wd)));
        }
    }
}
