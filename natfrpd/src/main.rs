//! natfrpd - SakuraFrp 启动器服务的 Rust/Tokio 重写
//!
//! 角色: 与原版 natfrp-service 一致 —— 负责配置管理、frpc 进程监督、
//! 日志聚合与内嵌 WebUI；隧道数据面由官方 natfrp-frpc 二进制承担。

mod api;
mod auth;
mod config;
mod frpc;
mod kdf;
mod state;
mod web;

use std::path::PathBuf;
use std::sync::Arc;

use state::AppState;

const VERSION: &str = concat!("natfrpd/", env!("CARGO_PKG_VERSION"));

fn print_help() {
    println!(
        "Usage: natfrpd <command>\n\nCommands:\n  serve                       start the service (default)\n  remote-kdf <plain text key> derive remote management key\n  -v | --version              print version\n  --help                      print this help\n\nEnvironment:\n  NATFRP_SERVICE_WD   working directory (default /etc/natfrp)\n  NATFRP_FRPC_PATH    path to natfrp-frpc (default /usr/bin/natfrp-frpc)"
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // 兼容原 natfrp-service 的命令行形态: -v / --version / --help / remote-kdf
    match args.first().map(String::as_str) {
        None
        | Some("serve")
        | Some("--daemon")
        | Some("--force-root")
        | Some("--daemon --force-root") => {
            if let Err(e) = serve().await {
                eprintln!("[err] {e}");
                std::process::exit(1);
            }
        }
        Some("-v") | Some("--version") => println!("{VERSION}"),
        Some("--help") => {
            // 原版 init 脚本依赖: natfrp-service --help | grep -q natfrp-service
            println!("{VERSION} natfrp-service compatible launcher daemon");
        }
        Some("remote-kdf") => match args.get(1) {
            Some(key) if !key.is_empty() => match kdf::remote_kdf(key) {
                Ok(hex_key) => println!("{hex_key}"),
                Err(e) => {
                    eprintln!("[err] remote-kdf failed: {e}");
                    std::process::exit(1);
                }
            },
            _ => {
                eprintln!("Usage: natfrpd remote-kdf <plain text key>");
                std::process::exit(2);
            }
        },
        Some(other) => {
            eprintln!("unknown command \"{other}\"");
            print_help();
            std::process::exit(2);
        }
    }
}

async fn serve() -> Result<(), String> {
    let wd = std::env::var("NATFRP_SERVICE_WD")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/natfrp"));

    // 工作目录就绪（等价原 init 脚本 mkdir -p）
    std::fs::create_dir_all(&wd).map_err(|e| format!("create workdir {}: {e}", wd.display()))?;
    let tunnels_dir = wd.join("tunnels");
    std::fs::create_dir_all(&tunnels_dir).map_err(|e| format!("create tunnels dir: {e}"))?;

    let mut cfg = config::Config::load(&wd.join("config.json"))?;
    cfg.sanitize()?; // 明文密码迁移为派生哈希（用后即焚，等价原版语义）

    let frpc_path = {
        let v = std::env::var("NATFRP_FRPC_PATH").unwrap_or_else(|_| cfg.frpc_path.clone());
        if v.is_empty() {
            "/usr/bin/natfrp-frpc".to_string()
        } else {
            v
        }
    };

    let app: Arc<AppState> = AppState::new(wd, cfg, frpc_path)?;

    // 启动已启用的隧道
    let enabled: Vec<u64> = app
        .tunnels
        .read()
        .await
        .iter()
        .filter(|t| t.enabled)
        .map(|t| t.id)
        .collect();
    for id in enabled {
        frpc::start_tunnel(app.clone(), id).await;
    }

    let port = app.config().await.webui_port;
    if port <= 0 {
        app.log(
            "info",
            "service",
            "WebUI disabled (webui_port <= 0), running headless",
        );
        // 无 UI 模式: 持续等待（进程监督仍在后台运行）
        tokio::signal::ctrl_c().await.ok();
        frpc::stop_all(app.clone()).await;
        return Ok(());
    }

    let host = app.config().await.webui_host.clone();
    let addr: std::net::SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|_| format!("invalid webui host/port: {host}:{port}"))?;

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;

    app.log(
        "info",
        "service",
        &format!(
            "natfrpd listening on http://{addr}, workdir {}",
            app.workdir().display()
        ),
    );

    let router = api::build_router(app.clone());

    // 优雅退出: Ctrl-C / SIGTERM
    let app_for_shutdown = app.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        frpc::stop_all(app_for_shutdown.clone()).await;
        std::process::exit(0);
    });

    axum::serve(listener, router)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
