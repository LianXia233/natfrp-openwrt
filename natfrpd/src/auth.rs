//! 认证: PBKDF2-HMAC-SHA256 密码哈希 + 随机会话令牌
//!
//! 原版把明文 webui_pass 长期落在 config.json；重写版仅落盘派生哈希。

use std::time::{Duration, Instant};

use rand::RngCore;
use sha2::Sha256;
use tokio::sync::RwLock;

const PBKDF2_ITERS: u32 = 600_000;
const SESSION_TTL: Duration = Duration::from_secs(24 * 3600);

// ---------- 密码哈希 ----------

pub fn hash_password(plain: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(plain.as_bytes(), &salt, PBKDF2_ITERS, &mut out);
    Ok(format!(
        "pbkdf2-sha256${}${}${}",
        PBKDF2_ITERS,
        hex::encode(salt),
        hex::encode(out)
    ))
}

pub fn verify_password(plain: &str, stored: &str) -> Result<bool, String> {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2-sha256" {
        return Err("unsupported hash format".into());
    }
    let iters: u32 = parts[1].parse().map_err(|_| "bad iterations")?;
    let salt = hex::decode(parts[2]).map_err(|_| "bad salt")?;
    let expect = hex::decode(parts[3]).map_err(|_| "bad hash")?;
    let mut got = vec![0u8; expect.len()];
    pbkdf2::pbkdf2_hmac::<Sha256>(plain.as_bytes(), &salt, iters, &mut got);
    // 常数时间比较
    Ok(subtle_equal(&got, &expect))
}

fn subtle_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn is_valid_hash(stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    parts.len() == 4
        && parts[0] == "pbkdf2-sha256"
        && parts[1].parse::<u32>().is_ok()
        && hex::decode(parts[2]).is_ok()
        && hex::decode(parts[3]).is_ok()
}

// ---------- 会话 ----------

#[derive(Clone)]
pub struct Session {
    pub token: String,
    pub created: Instant,
}

pub struct SessionStore {
    inner: RwLock<Vec<Session>>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(Vec::new()),
        }
    }

    pub async fn create(&self) -> String {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        self.inner.write().await.push(Session {
            token: token.clone(),
            created: Instant::now(),
        });
        token
    }

    pub async fn check(&self, token: &str) -> bool {
        let mut inner = self.inner.write().await;
        inner.retain(|s| s.created.elapsed() < SESSION_TTL);
        inner.iter().any(|s| s.token == token)
    }

    pub async fn revoke(&self, token: &str) {
        self.inner.write().await.retain(|s| s.token != token);
    }
}
