//! remote-kdf 兼容子命令
//!
//! 原版: `natfrp-service remote-kdf <plain text key>` 输出派生密钥，
//! 由 init 脚本写入 config.json 的 remote_management_key 字段。
//! 重写版保持相同 CLI 形态；派生算法为 PBKDF2-HMAC-SHA256(600k 轮)，
//! 输出 64 位 hex —— 与原版 KDF 格式不同（原版格式未公开），
//! 仅在 natfrpd 生态内自洽使用。

use sha2::Sha256;

pub const KDF_SALT: &[u8] = b"natfrpd-remote-kdf-v1";
pub const KDF_ITERS: u32 = 600_000;

pub fn remote_kdf(plain: &str) -> Result<String, String> {
    if plain.len() < 8 {
        // 与原版一致: E2E 密码最少 8 字符
        return Err("key must be at least 8 characters".into());
    }
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(plain.as_bytes(), KDF_SALT, KDF_ITERS, &mut out);
    Ok(hex::encode(out))
}
