//! 进程调用、uci 读写与文件锁的小封装。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// syslog 级别。用枚举而不是裸字符串，避免 `err`/`error`、`warn`/`warning` 混用。
#[derive(Copy, Clone, Debug)]
pub enum Level {
    Info,
    Warn,
    Err,
}

impl Level {
    fn tag(self) -> &'static str {
        match self {
            Level::Info => "daemon.info",
            Level::Warn => "daemon.warning",
            Level::Err => "daemon.err",
        }
    }
}

/// 执行命令，返回 (输出, 是否成功)。
///
/// 成功时只取 stdout；**失败时**才回落到 stderr。以前无论成败都在 stdout 为空时
/// 塞进 stderr，于是 `openssl req` 成功时那些 "Generating RSA private key....." 进度
/// 会被当成输出内容（调用方现在没用它，但这是个踩坑点）。
pub fn run(cmd: &str, args: &[&str]) -> (String, bool) {
    run_env(cmd, args, &[])
}

pub fn run_env(cmd: &str, args: &[&str], envs: &[(&str, &str)]) -> (String, bool) {
    let mut c = Command::new(cmd);
    c.args(args);
    for (k, v) in envs {
        c.env(k, v);
    }
    match c.output() {
        Ok(o) => {
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let ok = o.status.success();
            let text = if !out.is_empty() || ok {
                out
            } else {
                String::from_utf8_lossy(&o.stderr).trim().to_string()
            };
            (text, ok)
        }
        Err(_) => (String::new(), false),
    }
}

/// 写 syslog（`logger` 不存在时静默忽略，本机进程本来就没有 journald 之外的用法）。
pub fn log(level: Level, msg: &str) {
    let _ = run("logger", &["-t", "natfrpctl", "-p", level.tag(), msg]);
}

pub fn info(msg: &str) {
    log(Level::Info, msg);
}

pub fn warn(msg: &str) {
    log(Level::Warn, msg);
}

pub fn err(msg: &str) {
    log(Level::Err, msg);
}

/// 可执行文件判定：存在 + 有任一执行位。`relay.rs` 与 `main.rs` 共用，别再各写一份。
#[cfg(unix)]
pub fn is_executable(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub fn is_executable(path: &str) -> bool {
    Path::new(path).exists()
}

pub const PKG: &str = "natfrp";

/// 读取 uci 值，不存在或空时返回空串
pub fn uci_get(name: &str) -> String {
    let path = format!("{}.{}", PKG, name);
    let (out, _) = run("uci", &["-q", "get", &path]);
    out
}

/// 一次性读出整份 `natfrp` 配置，返回 (键, 值) 列表，键形如 `main.webui_port`。
///
/// 页面每轮轮询都要取十来个键，逐个 `uci get` 每次 fork 一个进程，这里一次 `uci show`
/// 拿全量。解析失败时返回空列表，调用方会退回逐键读取。
pub fn uci_show() -> Vec<(String, String)> {
    let (out, ok) = run("uci", &["-q", "show", PKG]);
    if !ok || out.is_empty() {
        return Vec::new();
    }

    let mut map = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        let eq = match line.find('=') {
            Some(i) => i,
            None => continue,
        };
        let (left, right) = line.split_at(eq);
        let key = match left.strip_prefix("natfrp.") {
            Some(k) => k,
            None => continue,
        };
        let raw = &right[1..];
        // 列选项（`key=( 'a' 'b' )`）以前会整串带括号存进来，这里合并成空格分隔的普通
        // 字符串。当前配置只用 option，但将来改成 list 时这里就是静默错值。
        let value = if raw.starts_with('(') {
            raw.trim_start_matches('(')
                .trim_end_matches(')')
                .split_whitespace()
                .map(unquote)
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            unquote(raw)
        };
        map.push((key.to_string(), value));
    }
    map
}

/// uci 输出的值统一用单引号包住，内部的单引号写作 `'\''`
fn unquote(raw: &str) -> String {
    let v = raw.trim();
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        v[1..v.len() - 1].replace("'\\''", "'")
    } else {
        v.to_string()
    }
}

pub fn uci_delete(name: &str) {
    let path = format!("{}.{}", PKG, name);
    let _ = run("uci", &["-q", "delete", &path]);
}

pub fn uci_commit() {
    let _ = run("uci", &["commit", PKG]);
}

/// 跨进程写锁。`/etc/natfrp` 下的配置是「读-改-写」，两个 `natfrpctl` 并发跑
/// （procd 的 reload 与页面的 apply 同时发生）会互相覆盖，所以统一抢一把
/// `O_CREAT|O_EXCL` 的锁文件；锁里写 pid，超时视为残留可抢占。
///
/// 不依赖 libc/flock：`create_new` 本身就是原子语义，够用且没有外部依赖。
pub struct DirLock {
    path: PathBuf,
}

const LOCK_WAIT: Duration = Duration::from_millis(50);
const LOCK_STALE: Duration = Duration::from_secs(10);

impl DirLock {
    /// 最多等 `attempts` 次；拿不到返回 `None`，调用方应放弃写入而不是无锁硬上。
    pub fn acquire(path: &str, attempts: u32) -> Option<DirLock> {
        let p = PathBuf::from(path);
        if let Some(dir) = p.parent() {
            if !dir.exists() {
                let _ = std::fs::create_dir_all(dir);
            }
        }

        for _ in 0..attempts.max(1) {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&p)
            {
                Ok(_) => {
                    set_mode(path, 0o600);
                    // 时间戳写在文件内容里，避免依赖 mtime（也便于 crash 后判定残留）
                    let _ = std::fs::write(&p, lock_body());
                    return Some(DirLock { path: p });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if stale(&p) {
                        let _ = std::fs::remove_file(&p);
                        continue;
                    }
                    std::thread::sleep(LOCK_WAIT);
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_body() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "{}
{}
",
        std::process::id(),
        now
    )
}

/// 锁里记录的是「谁、什么时候拿的」。进程被 kill 掉时 `Drop` 不会跑，
/// 所以超过 LOCK_STALE 的锁按残留处理，直接抢占，避免永远写不进配置。
fn stale(path: &Path) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return true,
    };
    match text
        .lines()
        .nth(1)
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        Some(stamp) => {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            now.saturating_sub(stamp) > LOCK_STALE.as_secs()
        }
        None => true,
    }
}

#[cfg(unix)]
pub fn set_mode(path: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
pub fn set_mode(_path: &str, _mode: u32) {}

/// 非加密的 64 位 FNV-1a：只用于「输入没变就跳过重写」的幂等判定，不用于任何安全场景。
pub fn fingerprint(parts: &[&[u8]]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part.iter().chain(std::iter::once(&0u8)) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{:016x}", h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquotes_plain_and_escaped() {
        assert_eq!(unquote("'4101'"), "4101");
        assert_eq!(unquote("'it'\\''s'"), "it's");
        assert_eq!(unquote("0.0.0.0"), "0.0.0.0");
    }

    #[test]
    fn list_values_are_flattened() {
        // uci 对 list 的输出形式
        let joined = "('a' 'b' 'c')"
            .trim_start_matches('(')
            .trim_end_matches(')')
            .split_whitespace()
            .map(unquote)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, "a b c");
    }

    #[test]
    fn fingerprint_is_stable_and_input_sensitive() {
        let a = fingerprint(&[b"main.webui_port=4101", b"token"]);
        let b = fingerprint(&[b"main.webui_port=4101", b"token"]);
        let c = fingerprint(&[b"main.webui_port=4102", b"token"]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
    }

    #[cfg(unix)]
    #[test]
    fn dir_lock_is_exclusive_and_releasable() {
        let dir = std::env::temp_dir().join(format!("natfrplock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".lock");
        let ps = p.to_str().unwrap();

        let first = DirLock::acquire(ps, 1).expect("first acquire");
        assert!(p.exists());
        assert!(DirLock::acquire(ps, 1).is_none(), "第二个进程不该拿到锁");

        drop(first);
        assert!(!p.exists(), "Drop 应释放锁");
        assert!(DirLock::acquire(ps, 1).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_lock_can_be_taken_over() {
        let dir = std::env::temp_dir().join(format!("natfrplock2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".lock");

        // 伪造一个「很久以前」留下的残留锁（pid=99999，时间戳 0）
        std::fs::write(
            &p, "99999
0
",
        )
        .unwrap();
        assert!(stale(&p));
        assert!(
            DirLock::acquire(p.to_str().unwrap(), 2).is_some(),
            "过期锁应可抢占"
        );

        // 新鲜的锁不可抢占
        let held = DirLock::acquire(p.to_str().unwrap(), 1).unwrap();
        assert!(!stale(&p));
        assert!(DirLock::acquire(p.to_str().unwrap(), 1).is_none());
        drop(held);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
