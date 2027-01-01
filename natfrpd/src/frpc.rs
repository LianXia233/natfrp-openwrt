//! frpc 进程监督 —— 等价原版 procd respawn 语义
//!
//! 每条启用的隧道一个 frpc 子进程:
//!  · 生成 per-tunnel TOML 配置到 <wd>/tunnels/<id>.toml (0600)
//!  · stdout/stderr 逐行汇入日志环
//!  · 异常退出 → 状态 Crashed，auto_restart 时指数退避重启（1s 起，上限 30s）

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};

use crate::state::{AppState, ProcState, TunnelRuntime};

static TUNNEL_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_id() -> u64 {
    TUNNEL_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 重启后与已存在的隧道 ID 衔接，避免撞号
pub fn init_seq(max_id: u64) {
    TUNNEL_SEQ.store(max_id + 1, Ordering::Relaxed);
}

/// 启动（或确保）一条隧道的监督循环
pub async fn start_tunnel(app: Arc<AppState>, id: u64) {
    let mut rt = app.runtimes.write().await;
    if matches!(
        rt.get(&id).map(|r| r.state),
        Some(ProcState::Starting) | Some(ProcState::Running)
    ) {
        return; // 已在运行
    }
    rt.insert(id, TunnelRuntime::default());
    drop(rt);

    let app2 = app.clone();
    tokio::spawn(async move {
        run_tunnel(app2, id).await;
    });
}

/// 停止一条隧道（关闭监督循环 + 杀进程）
pub async fn stop_tunnel(app: Arc<AppState>, id: u64) {
    {
        let mut rt = app.runtimes.write().await;
        if let Some(r) = rt.get_mut(&id) {
            r.auto_stop_flag = true;
        } else {
            return;
        }
    }
    // 杀掉当前子进程（若有）
    kill_pid(app, id).await;
}

/// 停止全部（服务退出）
pub async fn stop_all(app: Arc<AppState>) {
    let ids: Vec<u64> = app.runtimes.read().await.keys().copied().collect();
    for id in ids {
        stop_tunnel(app.clone(), id).await;
    }
}

async fn kill_pid(app: Arc<AppState>, id: u64) {
    let pid = app.runtimes.read().await.get(&id).and_then(|r| r.pid);
    if let Some(pid) = pid {
        let _ = Command::new("kill").arg(pid.to_string()).output().await;
    }
}

fn source_for(tunnel: &crate::state::Tunnel) -> String {
    format!("tunnel:{}:{}", tunnel.id, tunnel.name)
}

async fn run_tunnel(app: Arc<AppState>, id: u64) {
    let shutdown_rx = app.shutdown_signal();
    let mut backoff_secs: u64 = 1;

    loop {
        // 取隧道配置快照
        let tunnel = {
            let tunnels = app.tunnels.read().await;
            match tunnels.iter().find(|t| t.id == id).cloned() {
                Some(t) => t,
                None => break, // 隧道已删除
            }
        };
        if !tunnel.enabled {
            break;
        }

        let src = source_for(&tunnel);

        // 生成 per-tunnel 配置
        let cfg_path = app.workdir().join("tunnels").join(format!("{}.toml", id));
        if let Err(e) = std::fs::write(&cfg_path, tunnel.to_frpc_toml()) {
            app.log("err", &src, &format!("write frpc config: {e}"));
            set_state(&app, id, ProcState::Crashed).await;
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600));
        }

        if !std::path::Path::new(&app.frpc_path).exists() {
            app.log(
                "err",
                &src,
                &format!(
                    "frpc not found: {} (install natfrp-frpc or set NATFRP_FRPC_PATH)",
                    app.frpc_path
                ),
            );
            set_state(&app, id, ProcState::Crashed).await;
            return;
        }

        set_state(&app, id, ProcState::Starting).await;
        app.log("info", &src, &format!("starting frpc ({})", app.frpc_path));

        let mut child = match Command::new(&app.frpc_path)
            .arg("-c")
            .arg(&cfg_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                app.log("err", &src, &format!("spawn frpc: {e}"));
                set_state(&app, id, ProcState::Crashed).await;
                return;
            }
        };

        let pid = child.id();
        {
            let mut rt = app.runtimes.write().await;
            if let Some(r) = rt.get_mut(&id) {
                r.pid = pid;
                r.restarts += 1;
            }
        }
        app.log(
            "info",
            &src,
            &format!("frpc started, pid {}", pid.unwrap_or(0)),
        );

        // 日志转发（take 出拥有的流，后台并发读取）
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let app_out = app.clone();
        let src_out = src.clone();
        let out_task = tokio::spawn(async move {
            if let Some(out) = stdout {
                pump_stream(&app_out, out, &src_out).await;
            }
        });
        let app_err = app.clone();
        let src_err = src.clone();
        let err_task = tokio::spawn(async move {
            if let Some(err) = stderr {
                pump_stream(&app_err, err, &src_err).await;
            }
        });

        set_state(&app, id, ProcState::Running).await;

        // 等待退出
        let (exit_code, crashed) =
            wait_child(&app, &mut child, id, shutdown_rx.clone(), &src).await;

        // 回收日志转发任务
        let _ = out_task.abort();
        let _ = err_task.abort();

        // 决定是否重启（先读手动停止标记，再清理）
        let auto_stop_requested = {
            app.runtimes
                .read()
                .await
                .get(&id)
                .map(|r| r.auto_stop_flag)
                .unwrap_or(false)
        };
        {
            let mut rt = app.runtimes.write().await;
            if let Some(r) = rt.get_mut(&id) {
                r.pid = None;
                r.last_exit = exit_code;
                r.auto_stop_flag = false;
            }
        }

        // 决定是否重启
        let want_restart = {
            let tunnels = app.tunnels.read().await;
            match tunnels.iter().find(|t| t.id == id) {
                Some(t) => t.enabled && t.auto_restart && !shutdown_signalled(&app),
                None => false,
            }
        };

        if !want_restart || auto_stop_requested {
            let state = if crashed || exit_code != Some(0) {
                ProcState::Crashed
            } else {
                ProcState::Stopped
            };
            set_state(&app, id, state).await;
            app.log(
                "info",
                &src,
                &format!(
                    "frpc exited ({}), supervisor stopped",
                    exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                ),
            );
            return;
        }

        set_state(&app, id, ProcState::Crashed).await;
        app.log(
            "warn",
            &src,
            &format!(
                "frpc crashed (exit {:?}), restarting in {backoff_secs}s",
                exit_code
            ),
        );

        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)) => {}
            _ = shutdown_changed(&app) => return,
        }
        // 指数退避，连续成功运行会重置（简化: 每次崩溃翻倍，上限 30s）
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

async fn shutdown_changed(app: &Arc<AppState>) {
    let mut rx = app.shutdown_signal();
    let _ = rx.changed().await;
}

fn shutdown_signalled(app: &AppState) -> bool {
    *app.shutdown_signal().borrow()
}

async fn set_state(app: &Arc<AppState>, id: u64, state: ProcState) {
    let mut rt = app.runtimes.write().await;
    if let Some(r) = rt.get_mut(&id) {
        r.state = state;
        if state == ProcState::Running {
            r.started_at = Some(std::time::Instant::now());
            r.auto_stop_flag = false;
        }
        if state == ProcState::Stopped {
            r.started_at = None;
        }
    }
}

async fn pump_stream<S>(app: &Arc<AppState>, stream: S, src: &str)
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut reader = tokio::io::BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let l = line.trim_end();
                if l.is_empty() {
                    continue;
                }
                let level = if l.contains("[E]") || l.contains("error") || l.contains("ERROR") {
                    "err"
                } else if l.contains("[W]") || l.contains("warn") {
                    "warn"
                } else {
                    "info"
                };
                app.log(level, src, l);
            }
        }
    }
}

/// 等待子进程退出；期间监听 shutdown / 手动 stop 信号
/// 返回 (退出码, 是否崩溃)
async fn wait_child(
    app: &Arc<AppState>,
    child: &mut Child,
    id: u64,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    _src: &str,
) -> (Option<i32>, bool) {
    loop {
        tokio::select! {
            res = child.wait() => {
                match res {
                    Ok(status) => {
                        let code = status.code();
                        let crashed = code != Some(0);
                        return (code, crashed);
                    }
                    Err(_) => return (None, true),
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = child.kill().await;
                    return (None, false);
                }
            }
            // 手动 stop: runtimes[id].auto_stop_flag 被置位（stop_tunnel 已发 kill）
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                if app.runtimes.read().await.get(&id).map(|r| r.auto_stop_flag).unwrap_or(false) {
                    let _ = child.kill().await;
                    // kill 后短等待回收
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
                    return (None, false);
                }
            }
        }
    }
}
