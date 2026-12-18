//! natfrpctl — SakuraFrp 启动器的控制后端 / LuCI 页面的数据来源。
//!
//! 子命令：
//!   status     运行状态（JSON，不含口令；只读账号也可执行）
//!   secrets    WebUI / 远程管理口令（需要写权限）
//!   set-token  写入访问密钥（不经 uci，避免只读账号读到明文）
//!   set-pass   写入 WebUI / 远程管理口令（同样不经 uci）
//!   restore    配置丢失时从快照恢复（升级/误删）
//!   apply      将 uci 配置同步到守护进程配置并让服务生效
//!   render     仅同步配置文件（开机由 init 脚本调用；输入未变则整段跳过）
//!   relay      明文 HTTP 入口（含 WebCrypto 兼容层）
//!   webui-cert 输出 WebUI 自签名证书（PEM），供浏览器导入信任
//!   version    输出本程序版本
//!
//! 输出统一为一行 JSON：成功 {"ok":true,...}，失败 {"ok":false,"error":"..."} 且退出码 1。

mod config;
mod json;
mod relay;
mod sh;

use json::J;
use std::path::Path;

const SERVICE_NAME: &str = "natfrp-service";
const SERVICE_BIN: &str = "/usr/bin/natfrp-service";
const INITD: &str = "/etc/init.d/natfrp";
const RCD_LINK: &str = "/etc/rc.d/S90natfrp";
const CERT_PATH: &str = "/etc/natfrp/webui.crt";
const CERT_KEY_PATH: &str = "/etc/natfrp/webui.key";
/// Apple 平台对 TLS 证书强制 ≤825 天，再长导入信任也不生效
const CERT_DAYS: &str = "825";
const REMOTE_PASS_FILE: &str = "/etc/natfrp/remote_pass";
const VERSION_CACHE: &str = "/etc/natfrp/ctl_version";
/// 上一次 render 的输入指纹，用于幂等短路
const RENDER_STAMP: &str = "/etc/natfrp/.render_stamp";
const RELAY_OFFSET: i64 = 1000;
const DEFAULT_WEBUI_PORT: i64 = 4101;
const DEFAULT_WEBUI_HOST: &str = "0.0.0.0";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");

    let code = match cmd {
        "status" => cmd_status(),
        "secrets" => cmd_secrets(),
        "set-token" => cmd_set_token(&args[1..]),
        "set-pass" => cmd_set_pass(&args[1..]),
        "restore" => cmd_restore(),
        "apply" => cmd_apply(&args[1..]),
        "render" => cmd_render_only(),
        "relay" => cmd_relay(),
        "webui-cert" => cmd_webui_cert(),
        "version" | "-V" | "--version" => {
            print(&ok_json(
                "version",
                J::Str(env!("CARGO_PKG_VERSION").into()),
            ));
            0
        }
        _ => {
            print(
                "用法: natfrpctl {status|secrets|set-token|set-pass|restore|apply|render|relay|webui-cert|version}
  status       运行状态与 WebUI 入口信息
  secrets      口令（WebUI 连接密码 / 远程管理密码）
  set-token    写入访问密钥（参数为密钥本身；--clear 清除）
  set-pass     写入 WebUI/远程管理口令（<webui|remote> <口令>；--clear 清除）
  restore      配置丢失时从快照恢复
  apply        应用 uci 配置并重启服务（--restart 强制重载）
  render       仅生成守护进程配置文件
  relay        明文 HTTP 入口（关闭 WebUI TLS 时使用）
  webui-cert   输出 WebUI 证书（PEM）
  version      版本号",
            );
            0
        }
    };
    std::process::exit(code);
}

fn print(body: &str) {
    println!("{}", body);
}

/// 写入系统日志，便于事后排查配置应用过程
fn note(msg: &str) {
    sh::info(msg);
}

/// 成功应答的共用入口，避免到处手拼 `ok: true`
fn ok_obj() -> J {
    let mut out = J::obj();
    out.set("ok", J::Bool(true));
    out
}

fn ok_json(key: &str, val: J) -> String {
    let mut out = ok_obj();
    out.set(key, val);
    out.render()
}

fn err_json(msg: &str) -> String {
    let mut out = J::obj();
    out.set("ok", J::Bool(false));
    out.set("error", J::Str(msg.to_string()));
    out.render()
}

// --------------------------------------------------------------- uci 快照

/// 一次性读出的 uci 配置快照。取不到时逐键回退，保证在非常规环境下也能工作。
struct Uci {
    map: Vec<(String, String)>,
}

impl Uci {
    fn new() -> Uci {
        Uci {
            map: sh::uci_show(),
        }
    }

    fn get(&self, name: &str) -> String {
        if let Some((_, v)) = self.map.iter().find(|(k, _)| k == name) {
            return v.clone();
        }
        // `uci show` 整份失败时才逐键回退，避免把「键确实不存在」也变成一次 fork
        if self.map.is_empty() {
            return sh::uci_get(name);
        }
        String::new()
    }

    fn flag(&self, name: &str) -> bool {
        self.get(name) == "1"
    }

    /// 布尔值缺失时按给定默认值处理（老配置迁移时很重要）
    fn flag_or(&self, name: &str, def: &str) -> bool {
        let raw = self.get(name);
        let v = if raw.is_empty() { def } else { raw.as_str() };
        v == "1"
    }

    fn int_or(&self, name: &str, def: i64) -> i64 {
        self.get(name).parse::<i64>().unwrap_or(def)
    }

    fn str_or(&self, name: &str, def: &str) -> String {
        let raw = self.get(name);
        if raw.is_empty() {
            def.to_string()
        } else {
            raw
        }
    }
}

/// 仅当 uci 里确实存在这些旧版明文键时才删除并 commit。
/// 旧实现每次保存都无条件 fork 两次 `uci delete` + 一次 `uci commit`，
/// 而升级之后这些键早已不存在，属于纯浪费；这里用一次 `uci show` 快照先判定。
fn purge_uci_keys(keys: &[&str]) -> bool {
    let uci = Uci::new();
    let mut found = false;
    for key in keys {
        if !uci.get(key).is_empty() {
            sh::uci_delete(key);
            found = true;
        }
    }
    if found {
        sh::uci_commit();
        note("已从 uci 抹掉残留的明文凭据");
    }
    found
}

/// 口令字母表：去掉易混淆字符 l/1/O/0。
const PWD_ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// 对随机字节做拒绝采样，凑够 `want` 个字符就停。
///
/// 拆成纯函数有两个目的：一是模偏差可以在任何平台回归（不用 /dev/urandom），
/// 二是随机源读不到时错误信息能准确指向设备节点而不是采样逻辑。
fn sample_password(out: &mut String, bytes: &[u8], want: usize) {
    // 256 不是字母表长度的整数倍：直接取模会让前面的字符概率偏高，
    // 所以 >= limit 的字节整个丢掉（拒绝采样）。
    let limit = 256 - (256 % PWD_ALPHABET.len());
    for &b in bytes {
        if out.len() >= want {
            break;
        }
        let v = b as usize;
        if v < limit {
            out.push(PWD_ALPHABET[v % PWD_ALPHABET.len()] as char);
        }
    }
}

/// 生成随机口令（字母表见 [`PWD_ALPHABET`]，采样见 [`sample_password`]）。
fn random_password(len: usize) -> Result<String, String> {
    use std::io::Read;

    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("打开 /dev/urandom 失败: {}", e))?;
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];

    while out.len() < len {
        file.read_exact(&mut buf)
            .map_err(|e| format!("读取随机数失败: {}", e))?;
        sample_password(&mut out, &buf, len);
    }

    Ok(out)
}

fn save_remote_pass(pass: &str) -> Result<(), String> {
    let body = format!("{}\n", pass);
    std::fs::write(REMOTE_PASS_FILE, body.as_bytes())
        .map_err(|e| format!("写入 {} 失败: {}", REMOTE_PASS_FILE, e))?;
    sh::set_mode(REMOTE_PASS_FILE, 0o600);
    Ok(())
}

fn load_remote_pass() -> String {
    std::fs::read_to_string(REMOTE_PASS_FILE)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 调守护进程把明文口令派生成 E2E 密钥
fn derive_remote_key(pass: &str) -> Option<String> {
    let (key, ok) = sh::run_env(
        SERVICE_BIN,
        &["remote-kdf", pass],
        &[("NATFRP_SERVICE_WD", config::DIR)],
    );
    let key = key.split_whitespace().next().unwrap_or("").to_string();
    if ok && !key.is_empty() {
        Some(key)
    } else {
        None
    }
}

// --------------------------------------------------------------- status

fn pid_of() -> Option<u32> {
    // 页面每 15 秒轮询一次 status，而 fork+exec 一个 pidof 在小内存设备上并不便宜；
    // 扫 /proc 不用起进程。/proc 不可用（几乎不会发生）才退回 pidof。
    match proc_pid_of() {
        Some(found) => found,
        None => {
            let (out, ok) = sh::run("pidof", &[SERVICE_NAME]);
            if !ok {
                return None;
            }
            out.split_whitespace().next().and_then(|p| p.parse().ok())
        }
    }
}

/// `Some(Some(pid))` / `Some(None)`（/proc 可读，结论可靠）/ `None`（/proc 不可用）
fn proc_pid_of() -> Option<Option<u32>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let s = entry.file_name().to_string_lossy().to_string();
        if s.len() > 1 && s.bytes().all(|c| c.is_ascii_digit()) {
            if let Ok(pid) = s.parse::<u32>() {
                if is_service_process(pid) {
                    return Some(Some(pid));
                }
            }
        }
    }
    Some(None)
}

/// 判定“这个 pid 是不是守护进程”：`comm` 精确相等（natfrp-service 14 字节，
/// 不会被 Linux 的 15 字节上限截断），否则看 cmdline 首个参数的 basename。
fn is_service_process(pid: u32) -> bool {
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{}/comm", pid)) {
        if comm.trim_end() == SERVICE_NAME {
            return true;
        }
    }
    match std::fs::read(format!("/proc/{}/cmdline", pid)) {
        Ok(cmd) => match cmd.split(|b| *b == 0).next() {
            Some(first) if !first.is_empty() => {
                let base = first.rsplit(|b| *b == b'/').next().unwrap_or(first);
                base == SERVICE_NAME.as_bytes()
            }
            _ => false,
        },
        Err(_) => false,
    }
}

fn service_enabled() -> bool {
    Path::new(RCD_LINK).exists()
}

fn binary_stamp() -> String {
    use std::time::UNIX_EPOCH;
    std::fs::metadata(SERVICE_BIN)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}

/// 从缓存读版本号（只在二进制没变时可信）
fn cached_version(stamp: &str) -> Option<String> {
    let text = std::fs::read_to_string(VERSION_CACHE).ok()?;
    let (s, v) = text.split_once('\n')?;
    if s.trim() == stamp {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

fn store_version(stamp: &str, version: &str) {
    let _ = std::fs::write(
        VERSION_CACHE,
        format!("{}\n{}\n", stamp, version).as_bytes(),
    );
    sh::set_mode(VERSION_CACHE, 0o600);
}

/// 守护进程版本号。优先取 `config.json` 里守护进程自己写的 version 字段，
/// 其次取缓存，最后才真去执行一次 `natfrp-service -V`（每次约 6 MB 的进程启动，
/// 不适合放进每轮轮询里）。
///
/// 失败也写缓存（用 `-` 占位）：否则架构装错 / 二进制损坏时，每 15 秒轮询
/// 都会重新 fork 一次 20MB 的进程。
fn service_version(cfg: &J) -> String {
    let stamp = binary_stamp();

    if let Some(v) = cfg.str_of("version") {
        if !v.is_empty() {
            if cached_version(&stamp).as_deref() != Some(v) {
                store_version(&stamp, v);
            }
            return v.to_string();
        }
    }

    match cached_version(&stamp).as_deref() {
        Some("-") => return String::new(),
        Some(v) if !v.is_empty() => return v.to_string(),
        _ => {}
    }

    let (out, ok) = sh::run_env(SERVICE_BIN, &["-V"], &[("NATFRP_SERVICE_WD", "/tmp")]);
    let version = if ok {
        out.split_whitespace().next().unwrap_or("").to_string()
    } else {
        String::new()
    };
    store_version(&stamp, if version.is_empty() { "-" } else { &version });
    version
}

fn cmd_status() -> i32 {
    cmd_status_with(&[])
}

fn cmd_status_with(extra: &[(&str, J)]) -> i32 {
    let uci = Uci::new();
    cmd_status_uci(&uci, extra)
}

/// 共用实现：调用方已经拿到 uci 快照时不要重复 fork `uci show`。
fn cmd_status_uci(uci: &Uci, extra: &[(&str, J)]) -> i32 {
    print(&status_json(uci, extra).render());
    0
}

/// 状态响应体。单独拆出来供 `apply` 在服务动作失败时改写 `ok`/`error`。
fn status_json(uci: &Uci, extra: &[(&str, J)]) -> J {
    let pid = pid_of();

    let (cfg, cfg_error) = match config::load() {
        Ok(c) => (c, None::<String>),
        Err(e) => (J::obj(), Some(e)),
    };

    let token_set = cfg.str_of("token").map(|t| !t.is_empty()).unwrap_or(false);

    // WebUI 对外暴露的地址取自 uci
    let webui_on = uci.flag("main.webui");
    let port = uci.int_or("main.webui_port", DEFAULT_WEBUI_PORT);
    let host = uci.str_or("main.webui_host", DEFAULT_WEBUI_HOST);

    let mut webui = J::obj();
    webui.set("enabled", J::Bool(webui_on && port > 0));
    webui.set("host", J::Str(host));
    webui.set("port", J::Num(port.to_string()));
    webui.set("tls", J::Bool(uci.flag_or("main.webui_tls", "1")));
    webui.set(
        "pass_set",
        J::Bool(
            cfg.str_of("webui_pass")
                .map(|p| !p.is_empty())
                .unwrap_or(false),
        ),
    );

    let mut remote = J::obj();
    let remote_on = uci.flag("main.remote_mgmt");
    remote.set("enabled", J::Bool(remote_on));
    let keyed = cfg
        .str_of("remote_management_key")
        .map(|k| !k.is_empty())
        .unwrap_or(false);
    let pass_saved = !load_remote_pass().is_empty();
    remote.set("keyed", J::Bool(keyed));
    // 开了远程管理、有密钥、但明文口令文件已丢（关掉再打开过）：
    // 用户拿不到口令却看得到“已就绪”的按钮，页需要单独提示
    remote.set("pass_mismatch", J::Bool(remote_on && keyed && !pass_saved));
    // 展示值与写往 config.json 的值保持同一默认：缺字段就是“不允许”（fail-closed）
    remote.set(
        "allow_config",
        J::Bool(
            cfg.bool_of("remote_management_allow_config")
                .unwrap_or(false),
        ),
    );
    remote.set(
        "allow_update",
        J::Bool(
            cfg.bool_of("remote_management_allow_update")
                .unwrap_or(false),
        ),
    );
    remote.set(
        "auth_mode",
        J::Str(
            cfg.str_of("remote_management_auth_mode")
                .unwrap_or("nonce")
                .to_string(),
        ),
    );
    remote.set("pass_set", J::Bool(pass_saved));

    let mut out = ok_obj();
    out.set("running", J::Bool(pid.is_some()));
    out.set(
        "pid",
        match pid {
            Some(p) => J::Num(p.to_string()),
            None => J::Null,
        },
    );
    out.set("enabled", J::Bool(service_enabled()));
    out.set("version", J::Str(service_version(&cfg)));
    out.set("token_set", J::Bool(token_set));
    out.set("webui", webui);
    out.set("remote", remote);
    out.set(
        "config_error",
        match cfg_error {
            Some(e) => J::Str(e),
            None => J::Null,
        },
    );

    for (k, v) in extra {
        out.set(k, v.clone());
    }

    out
}

/// 口令单独走一个子命令：只授予写权限的会话可执行，避免只读账号从 status 里读到明文
fn cmd_secrets() -> i32 {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            print(&err_json(&e));
            return 1;
        }
    };

    let mut out = ok_obj();
    out.set(
        "webui_pass",
        J::Str(cfg.str_of("webui_pass").unwrap_or("").to_string()),
    );
    out.set("remote_pass", J::Str(load_remote_pass()));
    print(&out.render());
    0
}

// --------------------------------------------------------------- token / restore

/// 直接写 config.json，不经过 uci。
///
/// 走 uci 的话，密钥在「保存」到「apply」之间会以明文留在 `/etc/config/natfrp`，
/// 而只读 LuCI 账号持有 `uci: natfrp` 的读权限；改成这里写入后，uci 里不再出现 token。
/// 代价是参数会短暂出现在 `/proc/<pid>/cmdline`（仅本机进程可见，且窗口是毫秒级）。
fn cmd_set_token(args: &[String]) -> i32 {
    let clear = args.iter().any(|a| a == "--clear");
    let token = if clear {
        String::new()
    } else {
        match args.first() {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                print(&err_json(
                    "用法: natfrpctl set-token <访问密钥> | set-token --clear",
                ));
                return 1;
            }
        }
    };

    if !clear {
        if token.len() > 512 {
            print(&err_json("访问密钥过长"));
            return 1;
        }
        if token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            print(&err_json("访问密钥包含非法字符（空白或控制字符）"));
            return 1;
        }
    }

    // 与 render / set-pass 抢同一把锁：否则并发的 render 拿着旧快照写回，
    // 会把刚写入的访问密钥静默覆盖掉（读-改-写丢更新）。
    let _lock = match config::lock() {
        Some(l) => l,
        None => {
            print(&err_json("另一个 natfrpctl 正在写配置，请稍后重试"));
            return 1;
        }
    };

    let mut cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            print(&err_json(&e));
            return 1;
        }
    };
    config::set_str(&mut cfg, "token", &token);
    if let Err(e) = config::save(&cfg) {
        print(&err_json(&e));
        return 1;
    }

    // 迁移：旧版本可能把 token 留在 uci 里
    purge_uci_keys(&["main.token"]);
    note(if clear {
        "access token cleared"
    } else {
        "access token updated"
    });

    print(&ok_json("token_set", J::Bool(!token.is_empty())));
    0
}

/// 写 WebUI 连接口令 / 远程管理 E2E 口令。
///
/// 与 `set-token` 同理：口令绝不进 uci。旧版（<=3.2.1）把明文口令存在
/// `/etc/config/natfrp` 里，而只读 LuCI 账号持有整个包的 uci 读权限；
/// 现在两个口令都改走这里，uci 里最多只剩旧数据残留（由 render 无条件抹掉）。
fn cmd_set_pass(args: &[String]) -> i32 {
    let which = match args.first().map(|s| s.as_str()) {
        Some(w @ ("webui" | "remote")) => w,
        _ => {
            print(&err_json(
                "用法: natfrpctl set-pass <webui|remote> <口令> | set-pass <webui|remote> --clear",
            ));
            return 1;
        }
    };
    let clear = args.iter().any(|a| a == "--clear");
    let pass = if clear {
        String::new()
    } else {
        match args.get(1) {
            Some(p) if !p.trim().is_empty() => p.trim().to_string(),
            _ => {
                print(&err_json(
                    "口令为空；保持原值请不要调用本命令，要清除请加 --clear",
                ));
                return 1;
            }
        }
    };

    if !pass.is_empty() {
        if pass.chars().count() < 8 {
            print(&err_json("口令至少 8 个字符"));
            return 1;
        }
        if pass.len() > 512 || pass.chars().any(|c| c.is_control()) {
            print(&err_json("口令含非法字符或过长"));
            return 1;
        }
    }

    let _lock = match config::lock() {
        Some(l) => l,
        None => {
            print(&err_json("另一个 natfrpctl 正在写配置，请稍后重试"));
            return 1;
        }
    };

    let mut cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            print(&err_json(&e));
            return 1;
        }
    };

    // 旧配置里可能还有明文，顺手抹掉
    purge_uci_keys(&["main.webui_pass", "main.remote_mgmt_pass"]);

    // 远程明文口令文件先于 config.json 写入：保存失败时把旧文件还原，
    // 避免留下「新明文 + 旧派生密钥」（或相反）的失配状态。
    let previous_remote_pass = if which == "remote" {
        Some(std::fs::read(REMOTE_PASS_FILE).ok())
    } else {
        None
    };

    if which == "webui" {
        config::set_str(&mut cfg, "webui_pass", &pass);
    } else if pass.is_empty() {
        // 清除远程管理：密钥与明文口令一起抹掉，避免留着一把无人知道的钥匙
        config::set_str(&mut cfg, "remote_management_key", "");
        let _ = std::fs::remove_file(REMOTE_PASS_FILE);
    } else {
        let key = match derive_remote_key(&pass) {
            Some(k) => k,
            None => {
                print(&err_json("E2E 密码转换失败，请检查口令内容"));
                return 1;
            }
        };
        config::set_str(&mut cfg, "remote_management_key", &key);
        if let Err(e) = save_remote_pass(&pass) {
            print(&err_json(&e));
            return 1;
        }
    }

    if let Err(e) = config::save(&cfg) {
        // 回滚已写入的明文口令文件，避免留下「新明文 + 旧派生密钥」的失配状态
        if let Some(prev) = previous_remote_pass {
            match prev {
                Some(bytes) => {
                    let _ = std::fs::write(REMOTE_PASS_FILE, bytes);
                    sh::set_mode(REMOTE_PASS_FILE, 0o600);
                }
                None => {
                    let _ = std::fs::remove_file(REMOTE_PASS_FILE);
                }
            }
        }
        print(&err_json(&e));
        return 1;
    }
    // 内容变了，让下一次 render 不被幂等短路掉
    let _ = std::fs::remove_file(RENDER_STAMP);

    note(&format!(
        "{} pass {}",
        which,
        if pass.is_empty() {
            "cleared"
        } else {
            "updated"
        }
    ));
    print(&ok_json("pass_set", J::Bool(!pass.is_empty())));
    0
}

/// 配置丢失时从 `/etc/natfrp-config.snapshot` 恢复（升级时官方包会 rm -rf /etc/natfrp）。
fn cmd_restore() -> i32 {
    match config::restore_if_missing() {
        Ok(restored) => print(&ok_json("restored", J::Bool(restored))),
        Err(e) => {
            sh::err(&format!("restore: {}", e));
            print(&err_json(&e));
            return 1;
        }
    }
    0
}

// --------------------------------------------------------------- render

/// WebUI 是否对外提供 HTTPS。关闭时守护进程只监听回环，
/// 由 `natfrpctl relay` 在对外端口提供明文入口。
fn uci_tls_enabled(uci: &Uci) -> bool {
    uci.flag_or("main.webui_tls", "1")
}

/// 关闭 TLS 时守护进程内部使用的端口
fn internal_port(port: i64) -> i64 {
    if port > 0 && port + RELAY_OFFSET <= 65535 {
        port + RELAY_OFFSET
    } else if port > RELAY_OFFSET {
        port - RELAY_OFFSET
    } else {
        port
    }
}

/// uci → /etc/natfrp/config.json。返回 uci 是否被改过（明文口令/密钥字段被抹掉）。
///
/// 两条重要约束：
///   1. **口令不再从 uci 读**。`webui_pass` / `remote_mgmt_pass` 由 `set-pass` 直接写
///      config.json；这里只负责把旧版（<=3.2.1）残留在 uci 里的明文无条件抹掉。
///   2. **幂等**。procd 触发器、`procd_set_param file` 与 `natfrpctl apply` 里的显式
///      reload 会让本函数在一次保存中跑到两次（`init.d` 的 `start_instance` 也调 render）。
///      以前两次都会重新 fork openssl/kdf、争抢同名临时文件。现在入口处按
///      「uci 输入 + config.json 现内容 + 口令文件」算指纹，一致就整段跳过。
fn render_config() -> Result<bool, String> {
    render_config_uci(&Uci::new())
}

fn render_config_uci(uci: &Uci) -> Result<bool, String> {
    // 串行化「读-改-写」：procd 触发的 render 与页面触发的 apply 可能同时跑到这里
    let _lock = match config::lock() {
        Some(l) => l,
        None => return Err("另一个 natfrpctl 正在写配置，本次跳过".to_string()),
    };

    // 旧版把明文凭据存在 uci 里，而只读 LuCI 账号对整个 natfrp 包有 uci 读权限。
    // 抹除必须在幂等短路**之前**无条件做完：否则“有人手动 uci set 了明文”会被
    // 短路跳过，明文就一直留在 /etc/config/natfrp 里。这几个键也不再是 render
    // 的输入（token 走 set-token、口令走 set-pass），所以不参与指纹。
    let mut purged = false;
    for legacy in LEGACY_KEYS {
        if !uci.get(legacy).is_empty() {
            sh::uci_delete(legacy);
            purged = true;
        }
    }
    if purged {
        sh::uci_commit();
        note("已从 uci 抹掉残留的明文凭据");
    }

    let current = std::fs::read(config::PATH).unwrap_or_default();
    let stamp = render_fingerprint(uci, &current);
    if !current.is_empty() && is_stamped(&stamp) {
        return Ok(purged);
    }

    let token = uci.get("main.token");
    // 旧配置残留的明文：上面已抹除，这里只当一次性迁移读一下
    let legacy_webui_pass = uci.get("main.webui_pass");
    let legacy_remote_pass = uci.get("main.remote_mgmt_pass");

    let webui_on = uci.flag("main.webui");
    let tls_on = uci_tls_enabled(uci);
    let check_update = uci.flag("main.check_update");
    let remote_on = uci.flag("main.remote_mgmt");

    let mut port = uci.int_or("main.webui_port", DEFAULT_WEBUI_PORT);
    if port <= 0 || port > 65535 {
        port = DEFAULT_WEBUI_PORT;
    }
    let host = uci.str_or("main.webui_host", DEFAULT_WEBUI_HOST);

    // 明文入口与守护进程各占一个端口。端口太小时偏移量无处可用，会让两者抢同一端口，
    // 表现为 procd 反复 respawn。宁可拒绝配置，也不接受一个必然冲突的组合。
    if webui_on && !tls_on && port <= RELAY_OFFSET {
        return Err(format!(
            "关闭 TLS 时监听端口必须大于 {}（当前为 {}），否则明文入口会和守护进程抢同一个端口",
            RELAY_OFFSET, port
        ));
    }

    let mut cfg = config::load()?;

    // 日志走 syslog，避免写 flash
    config::set_str(&mut cfg, "log_file", "");
    config::set_bool(&mut cfg, "log_stdout", true);

    if !token.is_empty() {
        config::set_str(&mut cfg, "token", &token);
    }

    if webui_on {
        if tls_on {
            config::set_int(&mut cfg, "webui_port", port);
            config::set_str(&mut cfg, "webui_host", &host);
        } else {
            config::set_int(&mut cfg, "webui_port", internal_port(port));
            config::set_str(&mut cfg, "webui_host", "127.0.0.1");
        }
        config::set_int(
            &mut cfg,
            "update_interval",
            if check_update { 604800 } else { -1 },
        );

        // 口令优先级：旧版 uci 明文（迁移） > config.json 现有值 > 随机生成
        let existing = cfg.str_of("webui_pass").unwrap_or("").to_string();
        let chosen = if !legacy_webui_pass.is_empty() {
            legacy_webui_pass.clone()
        } else {
            existing.clone()
        };
        if chosen.is_empty() {
            let generated = random_password(20)?;
            config::set_str(&mut cfg, "webui_pass", &generated);
            note("已为 WebUI 生成随机连接密码");
        } else if chosen != existing {
            config::set_str(&mut cfg, "webui_pass", &chosen);
        }

        // 自己生成带 SAN 的证书：守护进程自签的那张没有 subjectAltName 且有效期 10 年，
        // Chrome 只认 SAN（导入后仍报名称不匹配）、iOS/macOS 拒绝 >825 天的证书。
        // 关闭 TLS 时守护进程仍在回环上提供 HTTPS（relay 负责解 TLS），同样需要证书。
        let cert_host = if tls_on { host.as_str() } else { "127.0.0.1" };
        // 固定域名 SAN：LAN 地址变了不至于让用户重新导一次证书（见 webui_cert_name）
        let mut cert_alias = uci.get("main.webui_cert_name");
        if !cert_alias.is_empty() && !valid_dns_name(&cert_alias) {
            sh::warn(&format!(
                "webui_cert_name {:?} 不是合法域名，本次不写进证书",
                cert_alias
            ));
            cert_alias.clear();
        }
        match ensure_webui_cert(cert_host, &cert_alias) {
            Ok(()) => {
                config::set_str(&mut cfg, "webui_cert", CERT_PATH);
                config::set_str(&mut cfg, "webui_cert_key", CERT_KEY_PATH);
            }
            Err(e) => note(&format!("WebUI 证书生成失败（将由守护进程自签）: {}", e)),
        }
    } else {
        config::set_int(&mut cfg, "webui_port", -1);
        config::set_int(&mut cfg, "update_interval", -1);
    }

    // 开机自动启动的隧道：uci 里用逗号/空格分隔的隧道 ID。
    // 这里必须严格收数字：以前把任意字符串都当数字塞进 JSON，会写出 `[123,abc]` 这种
    // 非法文档，守护进程启动即报 "invalid character"，随后按空配置运行（等于静默登出）。
    let auto_tunnels = uci.get("main.auto_start_tunnels");
    if !auto_tunnels.trim().is_empty() {
        let mut ids: Vec<J> = Vec::new();
        let mut bad: Vec<String> = Vec::new();
        for part in auto_tunnels.split(|c: char| c == ',' || c.is_whitespace()) {
            let t = part.trim();
            if t.is_empty() {
                continue;
            }
            match t.parse::<u64>() {
                Ok(n) => ids.push(J::Num(n.to_string())),
                Err(_) => bad.push(t.to_string()),
            }
        }
        if !bad.is_empty() {
            return Err(format!(
                "自动启动隧道只能填隧道 ID（数字），以下内容无法识别：{}",
                bad.join("、")
            ));
        }
        cfg.set("auto_start_tunnels", J::Arr(ids));
    }

    config::set_bool(&mut cfg, "remote_management", remote_on);

    // 远程端能做什么：**无条件显式写入**，缺省按不允许（fail-closed）。
    // 以前只在 uci 里存在该键时才写，一旦 /etc/config/natfrp 是旧版本残留
    // （conffiles 语义 + deploy.sh 都不覆盖已有文件），config.json 就缺这两个键，
    // 守护进程按自己的默认（允许）跑，而页面复选框显示"未勾选"。
    config::set_bool(
        &mut cfg,
        "remote_management_allow_config",
        uci.flag("main.remote_allow_config"),
    );
    config::set_bool(
        &mut cfg,
        "remote_management_allow_update",
        uci.flag("main.remote_allow_update"),
    );

    let has_key = cfg
        .str_of("remote_management_key")
        .map(|k| !k.is_empty())
        .unwrap_or(false);
    let pass_file = load_remote_pass();

    if remote_on {
        // 目标：config.json 的派生密钥与 /etc/natfrp/remote_pass 的明文必须配套。
        // 只剩密钥而明文丢了（关掉再打开远程管理）时，用户拿不到口令却看得到"已就绪"，
        // 所以这里重新生成一对，而不是继续假装可用。
        let seed = if !legacy_remote_pass.is_empty() {
            Some((legacy_remote_pass.clone(), false))
        } else if has_key && !pass_file.is_empty() {
            None
        } else if !has_key && !pass_file.is_empty() {
            Some((pass_file.clone(), false))
        } else {
            Some((random_password(20)?, true))
        };

        if let Some((seed, generated)) = seed {
            let key = derive_remote_key(&seed)
                .ok_or_else(|| "E2E 密码转换失败，请检查口令内容".to_string())?;
            config::set_str(&mut cfg, "remote_management_key", &key);
            save_remote_pass(&seed)?;
            note(if generated {
                "已为远程管理生成随机 E2E 密码"
            } else {
                "远程管理 E2E 密钥已同步"
            });
        }
    } else {
        // 关闭远程管理：明文与派生密钥一起清掉，不给下次开启留一把没人知道的钥匙
        let _ = std::fs::remove_file(REMOTE_PASS_FILE);
        if has_key {
            config::set_str(&mut cfg, "remote_management_key", "");
        }
    }

    config::save(&cfg)?;
    let after = std::fs::read(config::PATH).unwrap_or_default();
    let _ = std::fs::write(
        RENDER_STAMP,
        format!("{}\n", render_fingerprint(uci, &after)),
    );
    sh::set_mode(RENDER_STAMP, 0o600);
    Ok(purged)
}

/// 旧版存在 uci 里的明文凭据。render 会无条件抹掉它们，也不再把它们当输入。
const LEGACY_KEYS: [&str; 3] = ["main.token", "main.webui_pass", "main.remote_mgmt_pass"];

/// render 输入指纹：uci 全量 + config.json 现内容 + 远程明文口令文件。
/// 三者没变则重写结果必然相同，可以整段跳过（含 openssl / kdf fork）。
/// [`LEGACY_KEYS`] 不参与指纹：它们在指纹计算前就被抹掉了，算进去只会让抹除
/// 后的第一次 render 白重写一遍。
fn render_fingerprint(uci: &Uci, cfg_bytes: &[u8]) -> String {
    let mut dump = String::new();
    let mut pairs: Vec<&(String, String)> = uci
        .map
        .iter()
        .filter(|(k, _)| !LEGACY_KEYS.contains(&k.as_str()))
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, v) in pairs {
        dump.push_str(k);
        dump.push('=');
        dump.push_str(v);
        dump.push('\n');
    }
    let pass = std::fs::read(REMOTE_PASS_FILE).unwrap_or_default();
    sh::fingerprint(&[dump.as_bytes(), cfg_bytes, &pass])
}

fn is_stamped(stamp: &str) -> bool {
    std::fs::read_to_string(RENDER_STAMP)
        .map(|s| s.trim() == stamp)
        .unwrap_or(false)
}

fn cmd_render_only() -> i32 {
    match render_config() {
        Ok(_) => {
            print(&ok_json("rendered", J::Bool(true)));
            0
        }
        Err(e) => {
            print(&err_json(&e));
            1
        }
    }
}

// --------------------------------------------------------------- apply

fn cmd_apply(args: &[String]) -> i32 {
    // 只改 token / 口令时 config.json 的前后内容都已是新值，cfg_changed 会是 false，
    // 服务不会重载。页面在 set-token / set-pass 之后显式传 --restart 保证生效。
    let force_restart = args.iter().any(|a| a == "--restart");

    // 一份 uci 快照贯穿整个 apply，别再 fork 三次 `uci show`
    let uci = Uci::new();

    let before = std::fs::read_to_string(config::PATH).unwrap_or_default();
    let uci_dirty = match render_config_uci(&uci) {
        Ok(d) => d,
        Err(e) => {
            sh::err(&format!("apply aborted: {}", e));
            print(&err_json(&e));
            return 1;
        }
    };
    let after = std::fs::read_to_string(config::PATH).unwrap_or_default();
    let cfg_changed = before != after;

    let enabled = uci.flag("main.enabled");
    let linked = service_enabled();
    note(&format!(
        "apply: enabled={} linked={} cfg_changed={} uci_dirty={}",
        enabled, linked, cfg_changed, uci_dirty
    ));

    let mut init_err: Option<String> = None;
    let mut do_init = |verb: &str| {
        let (out, ok) = sh::run(INITD, &[verb]);
        note(&format!("service {} -> {}", verb, ok));
        if !ok && init_err.is_none() {
            let detail = if out.is_empty() {
                String::new()
            } else {
                format!(": {}", out)
            };
            init_err = Some(format!("服务 {} 失败{}", verb, detail));
        }
    };

    if enabled && !linked {
        do_init("enable");
    } else if !enabled && linked {
        do_init("disable");
    }

    let running = pid_of().is_some();
    let mut restarted = false;
    if !enabled {
        if running {
            do_init("stop");
            restarted = true;
        }
    } else if !running {
        do_init("start");
        restarted = true;
    } else if cfg_changed || uci_dirty || force_restart {
        // 配置变了才重启，避免每次保存都断流；--restart 用于只改 token 的场景
        do_init("reload");
        restarted = true;
    }
    drop(do_init);

    let mut out = status_json(
        &uci,
        &[
            ("restarted", J::Bool(restarted)),
            ("config_changed", J::Bool(cfg_changed || uci_dirty)),
        ],
    );
    if let Some(e) = init_err {
        // 配置已落盘但服务动作失败：不能假装“应用成功”，要让页面明确报出来
        sh::err(&format!("apply: {}", e));
        out.set("ok", J::Bool(false));
        out.set("error", J::Str(e));
        print(&out.render());
        return 1;
    }
    print(&out.render());
    0
}
// ---------------------------------------------------------------- relay

/// 明文 HTTP 入口：守护进程只提供 HTTPS，关闭 TLS 时让它留在回环上，
/// 由这里对外提供 http://，并在首页注入 WebCrypto 兼容层。
fn cmd_relay() -> i32 {
    let uci = Uci::new();

    if uci_tls_enabled(&uci) {
        note("relay: TLS 已启用，无需明文入口");
        return 0;
    }
    if !uci.flag("main.webui") {
        note("relay: WebUI 未启用");
        return 0;
    }

    let host = uci.str_or("main.webui_host", DEFAULT_WEBUI_HOST);
    let port = uci.int_or("main.webui_port", DEFAULT_WEBUI_PORT);
    if port <= RELAY_OFFSET || port > 65535 {
        sh::err(&format!(
            "relay: 端口 {} 不可用（关闭 TLS 时需大于 {}）",
            port, RELAY_OFFSET
        ));
        return 1;
    }

    // 明文入口要把 HTTPS 转成 HTTP，靠外部 openssl 命令行；缺它时每条连接都会静默断开，
    // 表现是「页面一直空白」。启动时先明确报错，便于一眼看出是依赖缺失。
    if !relay::openssl_available() {
        sh::err("relay: 缺少 /usr/bin/openssl（请安装 openssl-util），明文 WebUI 无法建立连接");
        return 1;
    }

    let bind = format!("{}:{}", format_host(&host), port);
    let upstream = format!("127.0.0.1:{}", internal_port(port));

    match relay::serve(&bind, &upstream) {
        Ok(()) => 0,
        Err(e) => {
            sh::err(&format!("relay: {}", e));
            eprintln!("{}", err_json(&e));
            1
        }
    }
}

/// `::` / `::1` 这类 IPv6 字面量必须加方括号才能拼成合法的 host:port
fn format_host(host: &str) -> String {
    let h = host.trim();
    if h.contains(':') && !h.starts_with('[') {
        format!("[{}]", h)
    } else {
        h.to_string()
    }
}

// ---------------------------------------------------------------- cert

/// 输出 WebUI 使用的自签名证书（PEM），供用户导入浏览器信任库。
fn cmd_webui_cert() -> i32 {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            print(&err_json(&e));
            return 1;
        }
    };
    let path = cfg
        .str_of("webui_cert")
        .map(|p| p.to_string())
        .filter(|p| !p.is_empty())
        .map(|p| {
            if p.starts_with('/') {
                p
            } else {
                format!("{}/{}", config::DIR, p)
            }
        })
        .unwrap_or_else(|| CERT_PATH.to_string());

    let pem = match std::fs::read_to_string(&path) {
        Ok(p) => p,
        Err(e) => {
            print(&err_json(&format!("读取证书 {} 失败: {}", path, e)));
            return 1;
        }
    };

    let mut out = ok_obj();
    out.set("path", J::Str(path));
    out.set("pem", J::Str(pem));
    print(&out.render());
    0
}

/// 确保证书存在、未过期、且 SAN 覆盖当前访问地址；否则重新生成。
///
/// 守护进程在 `webui_cert` 为空时会自签一张 **无 SAN、有效期 10 年** 的证书：
/// Chrome/Edge/Safari 只认 SAN（导入后仍报名称不匹配），iOS/macOS 则强制
/// ≤825 天。自己生成一张 SAN 正确、825 天的证书，并把路径写进配置，服务
/// 就会加载它。重新生成只在缺失/SAN 不覆盖时发生，避免每次 apply 都让用户
/// 重新导入。
fn ensure_webui_cert(host: &str, alias: &str) -> Result<(), String> {
    if !sh::is_executable("/usr/bin/openssl") {
        return Err("/usr/bin/openssl 不可执行（请安装 openssl-util）".to_string());
    }

    let sans = desired_sans(host, alias);
    if cert_is_current(CERT_PATH, CERT_KEY_PATH, &sans) {
        return Ok(());
    }
    generate_cert(&sans)
}

/// 宽松的主机名校验（RFC1123）：只拦乱填的内容，不做完整域名语义检查。
/// 这个名字会被直接写进 openssl 配置文件，所以宁可严一点。
fn valid_dns_name(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 253 {
        return false;
    }
    if !matches!(b[0], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')
        || !matches!(b[b.len() - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')
    {
        return false;
    }
    s.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    })
}

/// 证书里必须覆盖的名字/IP：本机回环 + 实际监听地址（通配监听时枚举本机私网地址），
/// 再加上用户指定的固定域名 `alias`。
fn desired_sans(host: &str, alias: &str) -> Vec<String> {
    let mut out = vec!["DNS:localhost".to_string(), "IP:127.0.0.1".to_string()];
    let h = host.trim();

    if valid_dns_name(alias) {
        out.push(format!("DNS:{}", alias.trim().to_ascii_lowercase()));
    }

    let wildcard = h.is_empty() || h == "0.0.0.0" || h == "::";
    if !wildcard {
        if let Ok(ip) = h.parse::<std::net::IpAddr>() {
            out.push(format!("IP:{}", ip));
        } else if !h.contains(':') {
            out.push(format!("DNS:{}", h));
        }
    } else {
        for ip in local_addresses() {
            out.push(format!("IP:{}", ip));
        }
    }

    out.sort();
    out.dedup();
    out
}

/// 从 `ip addr show` 的输出里提取私网地址。
fn parse_private_addrs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        while let Some(tok) = parts.next() {
            if tok != "inet" && tok != "inet6" {
                continue;
            }
            if let Some(addr) = parts.next() {
                let addr = addr
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .split('%')
                    .next()
                    .unwrap_or("");
                if is_private_addr(addr) {
                    out.push(addr.to_string());
                }
            }
        }
    }
    out
}

/// 本机私网地址（`ip -o addr show scope global`，失败时退回不带 `-o` 的
/// `ip addr show`——老 busybox 的 ip 不认 `-o`；再失败用 UDP connect 探测默认出口）。
fn local_addresses() -> Vec<String> {
    let mut out = Vec::new();

    let (text, ok) = sh::run("ip", &["-o", "addr", "show", "scope", "global"]);
    if ok {
        out = parse_private_addrs(&text);
    }

    if out.is_empty() {
        let (text, ok) = sh::run("ip", &["addr", "show"]);
        if ok {
            out = parse_private_addrs(&text);
        }
    }

    if out.is_empty() {
        for probe in ["8.8.8.8:53", "[2001:4860:4860::8888]:53"] {
            let bind = if probe.starts_with('[') {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            };
            if let Ok(sock) = std::net::UdpSocket::bind(bind) {
                // UDP connect 不发包，只让内核选出默认路由的源地址
                if sock.connect(probe).is_ok() {
                    if let Ok(local) = sock.local_addr() {
                        let ip = local.ip().to_string();
                        if is_private_addr(&ip) {
                            out.push(ip);
                        }
                    }
                }
            }
        }
    }

    out.sort();
    out.dedup();
    out
}

/// 私网 / ULA 才算“用户可能用来访问管理页的地址”。
/// 公网 WAN、CGNAT（100.64/10）与链路本地地址不进证书：它们不代表 LAN 访问入口，
/// 而且会随运营商/接口变化，导致证书反复重新生成、用户需要重新导入。
fn is_private_addr(addr: &str) -> bool {
    use std::net::IpAddr;

    match addr.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            let seg = v6.segments();
            v6.is_loopback() || (seg[0] & 0xfe00) == 0xfc00
        }
        Err(_) => false,
    }
}

fn cert_is_current(cert: &str, key: &str, sans: &[String]) -> bool {
    if !Path::new(cert).exists() || !Path::new(key).exists() {
        return false;
    }

    let (_, alive) = sh::run(
        "/usr/bin/openssl",
        &["x509", "-in", cert, "-noout", "-checkend", "86400"],
    );
    if !alive {
        return false;
    }

    let (text, ok) = sh::run(
        "/usr/bin/openssl",
        &["x509", "-in", cert, "-noout", "-ext", "subjectAltName"],
    );
    if !ok {
        return false;
    }

    // 按逗号切成集合再比对，避免子串误匹配（见 sans_covered）
    sans_covered(&text, sans)
}

/// 判定 openssl 输出的 SAN 行是否覆盖了需求。入参形如：
/// `X509v3 Subject Alternative Name: \n    DNS:localhost, IP Address:127.0.0.1`
///
/// 旧实现直接 `text.contains("IP Address:10.0.0.1")`，`10.0.0.15` 会误命中，
/// 导致“证书缺这个地址”被当成“已经有”，用户继续看到名称不匹配。
fn sans_covered(output: &str, want: &[String]) -> bool {
    let have: Vec<String> = output
        .split(',')
        .map(|s| s.trim().replace(' ', ""))
        .filter(|s| s.starts_with("DNS:") || s.starts_with("IPAddress:"))
        .collect();

    want.iter().all(|s| {
        let norm = match s.strip_prefix("IP:") {
            Some(v) => format!("IPAddress:{}", v),
            None => s.replace(' ', ""),
        };
        have.iter().any(|h| h == &norm)
    })
}

fn generate_cert(sans: &[String]) -> Result<(), String> {
    // 临时文件名带 pid：两个 natfrpctl 并发时不会互相顶掉对方的 tmp
    let pid = std::process::id();
    let key_tmp = format!("{}.tmp.{}", CERT_KEY_PATH, pid);
    let crt_tmp = format!("{}.tmp.{}", CERT_PATH, pid);
    let _ = std::fs::remove_file(&key_tmp);
    let _ = std::fs::remove_file(&crt_tmp);

    let san = format!("subjectAltName={}", sans.join(","));
    // 用 ECDSA P-256 而不是 RSA 2048：路由器上生成只需几毫秒，且整个
    // ensure_webui_cert 全程持着配置写锁（DirLock 只等 2 秒），RSA 在慢设备上
    // 可能把并发的 apply 拖到超时；EC 证书体积也更小。
    let (out, ok) = sh::run(
        "/usr/bin/openssl",
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-sha256",
            "-nodes",
            "-keyout",
            &key_tmp,
            "-out",
            &crt_tmp,
            "-days",
            CERT_DAYS,
            "-subj",
            "/CN=SakuraFrp Launcher WebUI",
            "-addext",
            &san,
        ],
    );
    if !ok {
        let _ = std::fs::remove_file(&key_tmp);
        let _ = std::fs::remove_file(&crt_tmp);
        return Err(if out.is_empty() {
            "openssl req 执行失败".to_string()
        } else {
            out
        });
    }

    sh::set_mode(&key_tmp, 0o600);
    sh::set_mode(&crt_tmp, 0o644);
    std::fs::rename(&key_tmp, CERT_KEY_PATH).map_err(|e| format!("安装私钥失败: {}", e))?;
    std::fs::rename(&crt_tmp, CERT_PATH).map_err(|e| format!("安装证书失败: {}", e))?;
    sh::info(&format!(
        "已生成 WebUI 证书（{} 天，SAN: {}）",
        CERT_DAYS,
        sans.join(",")
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sans_matched_exactly_not_by_substring() {
        let out = "X509v3 Subject Alternative Name: \n    DNS:localhost, IP Address:10.0.0.15";
        let need = vec!["DNS:localhost".to_string(), "IP:10.0.0.1".to_string()];
        assert!(!sans_covered(out, &need), "10.0.0.15 不该冒充 10.0.0.1");

        let need2 = vec!["DNS:router".to_string()];
        let out2 = "    DNS:router.lan";
        assert!(!sans_covered(out2, &need2), "router.lan 不该冒充 router");

        let ok = "    DNS:localhost, IP Address:10.0.0.1, IP Address:10.0.0.15";
        assert!(sans_covered(
            ok,
            &[
                "DNS:localhost".to_string(),
                "IP:10.0.0.1".to_string(),
                "IP:10.0.0.15".to_string()
            ]
        ));
    }

    #[test]
    fn render_fingerprint_tracks_every_input() {
        let a = Uci {
            map: vec![
                ("main.webui".into(), "1".into()),
                ("main.webui_port".into(), "4101".into()),
            ],
        };
        let b = Uci {
            map: vec![
                ("main.webui_port".into(), "4101".into()),
                ("main.webui".into(), "1".into()),
            ],
        };
        // 顺序无关（内部排序后再算）
        assert_eq!(render_fingerprint(&a, b"{}"), render_fingerprint(&b, b"{}"));
        // config.json 变了要重算
        assert_ne!(
            render_fingerprint(&a, b"{}"),
            render_fingerprint(&a, b"{\"a\":1}")
        );
        // uci 值变了要重算
        let c = Uci {
            map: vec![
                ("main.webui".into(), "0".into()),
                ("main.webui_port".into(), "4101".into()),
            ],
        };
        assert_ne!(render_fingerprint(&a, b"{}"), render_fingerprint(&c, b"{}"));
    }

    #[test]
    fn legacy_secret_keys_do_not_affect_fingerprint() {
        // 旧明文在指纹前就被抹除；算进去会让抹除后多一次“内容相同”的重写
        let clean = Uci {
            map: vec![("main.webui".into(), "1".into())],
        };
        let dirty = Uci {
            map: vec![
                ("main.webui".into(), "1".into()),
                ("main.token".into(), "SECRET".into()),
                ("main.webui_pass".into(), "PLAIN".into()),
                ("main.remote_mgmt_pass".into(), "E2E".into()),
            ],
        };
        assert_eq!(
            render_fingerprint(&clean, b"{}"),
            render_fingerprint(&dirty, b"{}"),
            "LEGACY_KEYS 必须不参与指纹"
        );
        // 但普通键哪怕只多一个也要重算
        let extra = Uci {
            map: vec![
                ("main.webui".into(), "1".into()),
                ("main.webui_tls".into(), "0".into()),
            ],
        };
        assert_ne!(
            render_fingerprint(&clean, b"{}"),
            render_fingerprint(&extra, b"{}")
        );
    }

    #[test]
    fn uci_snapshot_falls_back_only_when_show_failed() {
        let empty = Uci { map: Vec::new() };
        // map 为空时 get 会退回逐键 uci get（本机上没 uci，返回空串而不是 panic）
        assert_eq!(empty.get("main.definitely_missing_key"), String::new());

        let full = Uci {
            map: vec![("main.webui".into(), "1".into())],
        };
        assert!(full.flag("main.webui"));
        // map 非空时，缺键就是“没配”，不再额外 fork
        assert_eq!(full.get("main.other"), String::new());
        assert!(full.flag_or("main.other", "1"));
        assert_eq!(full.int_or("main.other", 4101), 4101);
        assert_eq!(full.str_or("main.other", "x"), "x");
    }

    #[test]
    fn internal_port_rejects_collisions() {
        // 端口太小时 render_config 会直接拒绝，internal_port 不该把两者算成同一个
        assert_eq!(internal_port(1001), 2001);
        assert_ne!(internal_port(4101), 4101);
        assert_ne!(internal_port(64535), internal_port(64536));
    }

    #[test]
    fn ipv6_literal_gets_brackets() {
        assert_eq!(format_host("::1"), "[::1]");
        assert_eq!(format_host("::"), "[::]");
        assert_eq!(format_host("0.0.0.0"), "0.0.0.0");
        assert_eq!(format_host("[::1]"), "[::1]");
    }

    #[test]
    fn internal_port_keeps_two_slots_apart() {
        assert_eq!(internal_port(4101), 5101);
        assert_eq!(internal_port(64535), 65535);
        assert_eq!(internal_port(65000), 64000);
    }

    #[test]
    fn sans_cover_host_and_loopback() {
        let sans = desired_sans("192.168.1.1", "");
        assert!(sans.contains(&"IP:192.168.1.1".to_string()));
        assert!(sans.contains(&"IP:127.0.0.1".to_string()));
        assert!(sans.contains(&"DNS:localhost".to_string()));

        let sans = desired_sans("router.lan", "");
        assert!(sans.contains(&"DNS:router.lan".to_string()));

        let sans = desired_sans("fd00::1", "");
        assert!(sans.contains(&"IP:fd00::1".to_string()));

        // 去重：回环地址不会重复出现
        let n = desired_sans("127.0.0.1", "")
            .iter()
            .filter(|s| s.as_str() == "IP:127.0.0.1")
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn cert_alias_is_stable_and_validated() {
        // 固定域名写进 SAN：LAN 地址怎么变都不用重新导证书
        assert!(desired_sans("0.0.0.0", "frp.home.lan").contains(&"DNS:frp.home.lan".to_string()));
        // 统一小写，避免同一个名字大小写不同导致反复重签
        assert!(desired_sans("0.0.0.0", "FRP.Home.LAN").contains(&"DNS:frp.home.lan".to_string()));
        // 非法名字不能进证书
        assert!(!desired_sans("0.0.0.0", "bad name")
            .iter()
            .any(|s| s.starts_with("DNS:bad")));

        assert!(valid_dns_name("router.lan"));
        assert!(valid_dns_name("a"));
        assert!(valid_dns_name("frp-1.home.arpa"));
        assert!(!valid_dns_name(""));
        assert!(!valid_dns_name("-lead"));
        assert!(!valid_dns_name("trail-"));
        assert!(!valid_dns_name("double..dot"));
        assert!(!valid_dns_name("bad\"name"));
        assert!(!valid_dns_name(&"x".repeat(254)));
        assert!(!valid_dns_name(&format!("{}.{}", "a".repeat(64), "lan")));
    }

    #[test]
    fn pid_probe_contract() {
        if std::path::Path::new("/proc/self/comm").exists() {
            // /proc 存在时必须给出确定结论（Some），不能退回“不知道”
            assert!(proc_pid_of().is_some());
            // 本进程不是 natfrp-service，不该被误认
            assert!(!is_service_process(std::process::id()));
            // 不存在的 pid
            assert!(!is_service_process(u32::MAX));
        } else {
            assert!(proc_pid_of().is_none());
        }
    }

    #[test]
    fn private_addr_filter() {
        assert!(is_private_addr("192.168.1.1"));
        assert!(is_private_addr("10.1.2.3"));
        assert!(is_private_addr("172.16.0.1"));
        assert!(is_private_addr("fd12::1"));

        assert!(!is_private_addr("100.64.0.1"));
        assert!(!is_private_addr("8.8.8.8"));
        assert!(!is_private_addr("fe80::1"));
        assert!(!is_private_addr("not-an-ip"));
    }

    #[test]
    fn parses_private_addrs_from_ip_output() {
        // `ip -o addr show` 的单行格式
        let oneline = "2: eth0    inet 192.168.1.1/24 brd 192.168.1.255 scope global eth0\n\
                       2: eth0    inet6 fd00::1/64 scope global\n\
                       2: eth0    inet6 fe80::1/64 scope link\n\
                       1: lo    inet 127.0.0.1/8 scope host lo\n\
                       3: wan    inet 100.64.0.2/10 scope global\n";
        let got = parse_private_addrs(oneline);
        assert!(got.contains(&"192.168.1.1".to_string()));
        assert!(got.contains(&"fd00::1".to_string()));
        assert!(got.contains(&"127.0.0.1".to_string()));
        assert!(!got.contains(&"fe80::1".to_string()), "链路本地不进证书");
        assert!(!got.contains(&"100.64.0.2".to_string()), "CGNAT 不进证书");

        // 不带 -o 的多行格式（老 busybox 的 ip 不支持 -o 时的回退路径）
        let multiline = "2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500\n\
                             inet 10.0.0.1/24 brd 10.0.0.255 scope global eth0\n\
                             inet6 fd12:3456::1/64 scope global\n";
        assert_eq!(
            parse_private_addrs(multiline),
            vec!["10.0.0.1".to_string(), "fd12:3456::1".to_string()]
        );
    }

    /// 随机源本身只在 Unix 目标上存在（musl/OpenWrt）；非 Unix 平台改测纯采样逻辑。
    #[cfg(unix)]
    #[test]
    fn random_password_shape() {
        let p = random_password(20).unwrap();
        assert_eq!(p.chars().count(), 20);
        assert!(p.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(!p.contains('l') && !p.contains('O') && !p.contains('0') && !p.contains('1'));
    }

    #[test]
    fn password_sampling_is_unbiased_and_capped() {
        // 拒绝采样：>= limit(228) 的字节必须整个丢掉，否则模偏差会放大 a~c
        let mut out = String::new();
        sample_password(&mut out, &[228, 229, 250, 255], 8);
        assert!(out.is_empty(), "越界字节不该被取模使用: {out:?}");

        // 凑够 want 就停，不会多吐
        let mut full = String::new();
        sample_password(&mut full, &[0u8; 64], 12);
        assert_eq!(full.chars().count(), 12);
        assert!(
            full.chars().all(|c| c == 'a'),
            "字节 0 固定映射到字母表首位"
        );

        // 空输入不 panic，长度 0 直接返回
        let mut none = String::new();
        sample_password(&mut none, b"whatever", 0);
        assert!(none.is_empty());

        // 字母表内容与长度：排除 l/1/O/0
        assert_eq!(PWD_ALPHABET.len(), 57);
        for banned in "l1O0".bytes() {
            assert!(!PWD_ALPHABET.contains(&banned));
        }
    }
}
