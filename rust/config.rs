//! 守护进程运行期配置 `/etc/natfrp/config.json` 的读写。
//!
//! 该文件由守护进程自己维护（含自动生成的字段），所以这里做「读出来、改几个键、写回去」，
//! 不重建整个文件，避免丢掉未知字段。
//!
//! 读取语义很重要：解析失败**绝不能**当成空对象继续。文件里的 token 与口令是唯一副本
//! （uci 里的对应项在落盘后已被删除），一旦静默重写成空配置，用户就会在没有提示的情况下
//! 掉线、旧口令失效。因此这里区分三种情况：缺文件（全新安装）、解析成功、主文件损坏但
//! 可从 `.bak` 恢复；三者都不成立时返回错误，由调用方放弃写入、保留原文件。

use crate::json::{self, J};
use crate::sh;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

pub const DIR: &str = "/etc/natfrp";
pub const PATH: &str = "/etc/natfrp/config.json";
/// 跨进程写锁（`/etc/natfrp` 属 root，锁文件同样 root-only）
pub const LOCK: &str = "/etc/natfrp/.lock";

/// 配置快照。**故意放在 `/etc/natfrp` 之外**：官方包的 pre-deinstall 是
/// `rm -rf /etc/natfrp`，升级/卸载时会把 token 与口令一起抹掉；快照留在外面，
/// 由 postinst 调 `natfrpctl restore` 恢复。
pub const SNAPSHOT_PATH: &str = "/etc/natfrp-config.snapshot";

/// 备份文件路径：`<主文件>.bak`。守护进程自己也用这个后缀，互相兼容。
fn bak_of(path: &str) -> String {
    format!("{}.bak", path)
}

pub fn load() -> Result<J, String> {
    load_from(PATH)
}

pub fn load_from(path: &str) -> Result<J, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        // 文件不存在＝全新安装，允许从空配置起步
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(J::obj()),
        Err(e) => return Err(format!("读取 {} 失败: {}", path, e)),
    };

    // 空文件本身就是掉电截断的常见形态，按损坏处理
    if text.trim().is_empty() {
        return recover(path, "文件为空，可能是写入过程中断");
    }

    match json::parse(&text) {
        Ok(doc) => {
            // 顶层不是对象时 `J::set` 会静默 no-op，“保存成功”但什么也没写，
            // 比报错难查得多——直接当成损坏，宁可拒绝写入。
            if doc.is_obj() {
                Ok(doc)
            } else {
                recover(path, "顶层不是 JSON 对象")
            }
        }
        Err(e) => recover(path, &e),
    }
}

/// 主文件损坏时尝试 `.bak`；再失败就放弃，绝不返回空对象
fn recover(path: &str, why: &str) -> Result<J, String> {
    let bak = bak_of(path);
    if let Ok(text) = fs::read_to_string(&bak) {
        if let Ok(doc) = json::parse(&text) {
            if doc.is_obj() {
                sh::warn(&format!(
                    "{} 解析失败（{}），已改从 {} 恢复；损坏的原文件未改动",
                    path, why, bak
                ));
                return Ok(doc);
            }
        }
    }

    sh::err(&format!(
        "{} 解析失败（{}），且没有可用的备份；本次不写入，保留原文件待人工处理",
        path, why
    ));
    Err(format!(
        "{} 解析失败（{}）。为避免覆盖现有密钥，本次已放弃写入；\
         请检查该文件（或删除后重新保存一次以重新生成配置）",
        path, why
    ))
}

/// 原子写入（先写唯一名的临时文件再 rename），并按 0600 收权限。
///
/// 临时文件名带 pid：以前固定 `config.json.tmp`，两个 `natfrpctl`（procd 触发的
/// render 与页面触发的 apply）并发时会互相顶掉——A rename 后 B 的 rename 直接
/// ENOENT，“保存失败”但其实配置是好的。
///
/// 写主配置成功后会把同一份内容镜像到 [`SNAPSHOT_PATH`]，供 `restore` 在
/// 升级（官方包会 `rm -rf /etc/natfrp`）或误删时恢复。镜像失败只告警。
pub fn save(doc: &J) -> Result<(), String> {
    save_to(PATH, doc)
}

/// 串行化「读-改-写」。拿不到锁直接失败，不无锁硬上。
///
/// 先 `ensure_dir()`：锁文件就在 /etc/natfrp 里，acquire 会顺便建目录，
/// 若不先把权限收到 0700，目录就以 umask（通常 0755）创建出来了。
#[must_use = "锁在 Drop 时释放，不能当场丢掉"]
pub fn lock() -> Option<sh::DirLock> {
    ensure_dir();
    sh::DirLock::acquire(LOCK, 40) // 最多约 2 秒
}

/// 确保凭据目录存在且为 0700。已存在的旧目录也会被收紧
/// （上一版可能是以 0755 创建的）。
pub fn ensure_dir() {
    let p = Path::new(DIR);
    if !p.exists() {
        let _ = fs::create_dir_all(p);
    }
    sh::set_mode(DIR, 0o700);
}

pub fn save_to(path: &str, doc: &J) -> Result<(), String> {
    // 备份：只在现有文件可解析且是对象时才留，避免把坏内容固化成「好备份」
    if let Ok(text) = fs::read_to_string(path) {
        if json::parse(&text).map(|d| d.is_obj()).unwrap_or(false) {
            let _ = fs::copy(path, bak_of(path));
        }
    }

    let body = doc.render() + "\n";
    write_atomic(path, &body)?;

    if path == PATH {
        if let Err(e) = write_atomic(SNAPSHOT_PATH, &body) {
            sh::warn(&format!("写入配置快照 {} 失败: {}", SNAPSHOT_PATH, e));
        }
    }
    Ok(())
}

fn write_atomic(path: &str, body: &str) -> Result<(), String> {
    let dir = match Path::new(path).parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => Path::new(DIR).to_path_buf(),
    };
    if dir == Path::new(DIR) {
        // 凭据目录：token、口令、私钥都在这里，统一 0700
        ensure_dir();
    } else if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败: {}", dir.display(), e))?;
        sh::set_mode(&dir.display().to_string(), 0o700);
    }

    let tmp = format!("{}.tmp.{}", path, std::process::id());
    fs::write(&tmp, body.as_bytes()).map_err(|e| format!("写入 {} 失败: {}", tmp, e))?;
    sh::set_mode(&tmp, 0o600);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换 {} 失败: {}", path, e)
    })?;
    Ok(())
}

/// 配置不存在时从快照恢复（升级/误删）。存在则不做任何事，返回是否恢复。
pub fn restore_if_missing() -> Result<bool, String> {
    restore_from(PATH, SNAPSHOT_PATH)
}

pub fn restore_from(path: &str, snapshot: &str) -> Result<bool, String> {
    if Path::new(path).exists() {
        return Ok(false);
    }

    let text = match fs::read_to_string(snapshot) {
        Ok(t) => t,
        // 没有快照＝全新安装，属于正常情况
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("读取快照 {} 失败: {}", snapshot, e)),
    };

    let doc =
        json::parse(&text).map_err(|e| format!("快照 {} 无法解析（{}），未恢复", snapshot, e))?;
    if !doc.is_obj() {
        return Err(format!("快照 {} 顶层不是对象，未恢复", snapshot));
    }

    save_to(path, &doc)?;
    sh::warn(&format!("{} 不存在，已从快照 {} 恢复", path, snapshot));
    Ok(true)
}

pub fn set_str(doc: &mut J, key: &str, val: &str) {
    doc.set(key, J::Str(val.to_string()));
}

pub fn set_int(doc: &mut J, key: &str, val: i64) {
    doc.set(key, J::Num(val.to_string()));
}

pub fn set_bool(doc: &mut J, key: &str, val: bool) {
    doc.set(key, J::Bool(val));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let mut d = std::env::temp_dir();
        d.push(format!("natfrpcfg-{}-{}", tag, std::process::id()));
        let _ = fs::create_dir_all(&d);
        d
    }

    #[test]
    fn missing_file_is_empty_config() {
        let d = tmpdir("missing");
        let p = d.join("config.json");
        assert_eq!(load_from(p.to_str().unwrap()).unwrap(), J::obj());
    }

    #[test]
    fn corrupted_file_does_not_become_empty_config() {
        let d = tmpdir("corrupt");
        let p = d.join("config.json");
        fs::write(&p, b"{\"token\":\"SECRET\",\"webui_po").unwrap();
        assert!(load_from(p.to_str().unwrap()).is_err());
    }

    #[test]
    fn corrupted_file_recovers_from_backup() {
        let d = tmpdir("bak");
        let p = d.join("config.json");
        let text = r#"{"token":"SECRET","webui_port":4101}"#;
        fs::write(format!("{}.bak", p.display()), text).unwrap();
        fs::write(&p, b"{\"token\":\"SECRET\",\"webui_po").unwrap();

        let doc = load_from(p.to_str().unwrap()).unwrap();
        assert_eq!(doc.str_of("token"), Some("SECRET"));
    }

    #[test]
    fn save_keeps_a_parsable_backup() {
        let d = tmpdir("save");
        let p = d.join("config.json");
        save_to(
            p.to_str().unwrap(),
            &json::parse(r#"{"token":"T1"}"#).unwrap(),
        )
        .unwrap();
        save_to(
            p.to_str().unwrap(),
            &json::parse(r#"{"token":"T2"}"#).unwrap(),
        )
        .unwrap();

        let bak = fs::read_to_string(format!("{}.bak", p.display())).unwrap();
        assert_eq!(json::parse(&bak).unwrap().str_of("token"), Some("T1"));
        let cur = fs::read_to_string(&p).unwrap();
        assert_eq!(json::parse(&cur).unwrap().str_of("token"), Some("T2"));
    }

    #[test]
    fn save_never_backs_up_broken_content() {
        let d = tmpdir("badbak");
        let p = d.join("config.json");
        let mut f = fs::File::create(&p).unwrap();
        write!(f, "{{broken").unwrap();
        drop(f);

        save_to(
            p.to_str().unwrap(),
            &json::parse(r#"{"token":"T"}"#).unwrap(),
        )
        .unwrap();
        assert!(!Path::new(&format!("{}.bak", p.display())).exists());
    }

    #[test]
    fn restore_only_when_missing() {
        let d = tmpdir("restore");
        let p = d.join("config.json");
        let snap = d.join("config.json.snapshot");
        fs::write(&snap, r#"{"token":"SECRET"}"#).unwrap();

        // 主文件存在时不做任何事
        fs::write(&p, r#"{"token":"NEW"}"#).unwrap();
        assert!(!restore_from(p.to_str().unwrap(), snap.to_str().unwrap()).unwrap());

        // 主文件被删（升级时官方 pre-deinstall 会这么做）→ 从快照恢复
        fs::remove_file(&p).unwrap();
        assert!(restore_from(p.to_str().unwrap(), snap.to_str().unwrap()).unwrap());
        let doc = load_from(p.to_str().unwrap()).unwrap();
        assert_eq!(doc.str_of("token"), Some("SECRET"));
    }

    #[test]
    fn non_object_top_level_is_rejected() {
        // 顶层不是对象时 J::set 会静默 no-op：“保存成功”但字段全丢，
        // 必须按损坏处理（能回退 .bak 就回退，否则拒绝写入）。
        let d = tmpdir("toparray");
        let p = d.join("config.json");
        fs::write(&p, b"[1,2,3]").unwrap();
        assert!(
            load_from(p.to_str().unwrap()).is_err(),
            "数组顶层不能当空配置"
        );

        fs::write(d.join("config.json.bak"), b"{\"token\":\"S\"}").unwrap();
        let doc = load_from(p.to_str().unwrap()).unwrap();
        assert_eq!(doc.str_of("token"), Some("S"));

        // .bak 自己也不是对象时同样拒绝
        fs::write(d.join("config.json.bak"), b"\"just a string\"").unwrap();
        assert!(load_from(p.to_str().unwrap()).is_err());
    }

    #[test]
    fn temp_files_do_not_collide_between_processes() {
        // 固定名 .tmp 会被并发的第二个进程顶掉（旧实现会报“替换失败”）
        let d = tmpdir("tmpname");
        let p = d.join("config.json");
        let other = d.join("other.json");
        save_to(p.to_str().unwrap(), &json::parse(r#"{"a":"1"}"#).unwrap()).unwrap();
        save_to(
            other.to_str().unwrap(),
            &json::parse(r#"{"b":"2"}"#).unwrap(),
        )
        .unwrap();

        // 临时文件带 pid 后缀，不应残留任何 .tmp 中间产物
        let leftovers: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "未清理的临时文件: {:?}", leftovers);
    }

    #[test]
    fn restore_ignores_missing_or_broken_snapshot() {
        let d = tmpdir("restore-broken");
        let p = d.join("config.json");
        let snap = d.join("snap");

        assert!(!restore_from(p.to_str().unwrap(), snap.to_str().unwrap()).unwrap());
        fs::write(&snap, "{broken").unwrap();
        assert!(restore_from(p.to_str().unwrap(), snap.to_str().unwrap()).is_err());
        assert!(!p.exists());
    }
}
