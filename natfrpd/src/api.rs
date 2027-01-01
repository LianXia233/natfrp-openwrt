//! REST + WebSocket API
//!
//! 对应原版 NatfrpService gRPC 12 方法的功能面（改为 REST/JSON + WS 推送）:
//!   Login/Logout      → POST /api/login / /api/logout
//!   UpdateConfig      → GET/POST /api/config
//!   ReloadTunnels     → GET /api/tunnels
//!   UpdateTunnel      → POST/PUT /api/tunnels
//!   AuthTunnel        → POST /api/tunnels/{id}/start|stop
//!   CheckUpdate       → GET /api/version（本地实现仅返回版本号）
//!   ClearLog          → DELETE /api/logs
//!   Shutdown          → POST /api/shutdown
//!   ReloadNodes       → 合并进隧道配置（server_addr/port 即节点）
//!   OpenCWD/ConfirmUpdate → 桌面端遗留，无对应

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::frpc;
use crate::state::{AppState, LogLine, ProcState, Tunnel};

pub fn build_router(app: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/{*path}", get(static_files))
        .route("/api/login", post(login))
        .route("/api/setup", post(setup))
        .route("/api/logout", post(logout))
        .route("/api/status", get(status))
        .route("/api/config", get(get_config).post(set_config))
        .route("/api/tunnels", get(list_tunnels).post(create_tunnel))
        .route(
            "/api/tunnels/{id}",
            get(get_tunnel).put(update_tunnel).delete(delete_tunnel),
        )
        .route("/api/tunnels/{id}/start", post(start_tunnel))
        .route("/api/tunnels/{id}/stop", post(stop_tunnel))
        .route("/api/logs", get(get_logs).delete(clear_logs))
        .route("/api/ws", get(ws))
        .route("/api/version", get(version))
        .route("/api/shutdown", post(shutdown))
        .with_state(app)
}

// ---------- 静态资源 ----------

async fn index() -> Response {
    static_file("index.html")
}

async fn static_files(Path(path): Path<String>) -> Response {
    static_file(&path)
}

fn static_file(path: &str) -> Response {
    match crate::web::lookup(path) {
        Some((body, mime)) => (
            StatusCode::OK,
            [("Content-Type", mime), ("Cache-Control", "no-cache")],
            body,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

// ---------- 认证 ----------

/// 优先 Authorization: Bearer，其次 query token（QToken 已提取为值本身）
fn extract_token(headers: &HeaderMap, query_token: Option<&str>) -> Option<String> {
    if let Some(hv) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(token) = hv.strip_prefix("Bearer ") {
            return Some(token.to_string());
        }
    }
    query_token.filter(|t| !t.is_empty()).map(String::from)
}

/// 自定义 query-token 提取器 (axum 0.8 无 Option<Query> 实现)
struct QToken(Option<String>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for QToken {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let token = parts.uri.query().and_then(|q| {
            q.split('&').find_map(|pair| {
                let mut it = pair.splitn(2, '=');
                let k = it.next()?;
                if k == "token" {
                    it.next().map(|v| v.to_string())
                } else {
                    None
                }
            })
        });
        Ok(QToken(token))
    }
}

async fn require_auth(
    app: &Arc<AppState>,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<(), Response> {
    let token = match extract_token(headers, query) {
        Some(t) => t,
        None => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "unauthorized"})),
            )
                .into_response())
        }
    };
    if app.sessions.check(&token).await {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response())
    }
}

async fn login(State(app): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let password = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    let cfg = app.config().await;

    // 未设置密码 → 引导设置
    if cfg.webui_pass_hash.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({"error": "no_password", "needs_setup": true})),
        )
            .into_response();
    }

    match crate::auth::verify_password(password, &cfg.webui_pass_hash) {
        Ok(true) => {
            let token = app.sessions.create().await;
            app.log("info", "service", "webui login ok");
            (StatusCode::OK, Json(json!({"token": token}))).into_response()
        }
        Ok(false) => {
            app.log("warn", "service", "webui login failed (bad password)");
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "bad_password"})),
            )
                .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response(),
    }
}

async fn setup(State(app): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let cfg = app.config().await;
    if !cfg.webui_pass_hash.is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "already_setup"})),
        )
            .into_response();
    }
    let password = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    if password.len() < 8 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "password must be at least 8 characters"})),
        )
            .into_response();
    }
    {
        let mut cfg_guard = app.config.write().await;
        cfg_guard.webui_pass_hash = crate::auth::hash_password(password).unwrap_or_default();
    }
    if let Err(e) = app.save_config().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    let token = app.sessions.create().await;
    app.log("info", "service", "webui password initialized");
    (StatusCode::OK, Json(json!({"token": token}))).into_response()
}

async fn logout(State(app): State<Arc<AppState>>, headers: HeaderMap, auth: QToken) -> Response {
    if let Some(t) = extract_token(&headers, auth.0.as_deref()) {
        app.sessions.revoke(&t).await;
    }
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

// ---------- 状态 / 版本 ----------

async fn status(State(app): State<Arc<AppState>>, headers: HeaderMap, auth: QToken) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let cfg = app.config().await;
    let tunnels = app.tunnels.read().await;
    let runtimes = app.runtimes.read().await;

    let tunnel_states: Vec<Value> = tunnels
        .iter()
        .map(|t| {
            let rt = runtimes.get(&t.id);
            json!({
                "id": t.id,
                "name": t.name,
                "type": t.proxy_type,
                "node": t.node,
                "server": format!("{}:{}", t.server_addr, t.server_port),
                "local": format!("{}:{}", t.local_ip, t.local_port),
                "remote_port": t.remote_port,
                "enabled": t.enabled,
                "state": rt.map(|r| r.state).unwrap_or(ProcState::Stopped),
                "pid": rt.and_then(|r| r.pid),
                "uptime_secs": rt
                    .and_then(|r| r.started_at)
                    .map(|s| s.elapsed().as_secs()),
                "restarts": rt.map(|r| r.restarts).unwrap_or(0),
                "last_exit": rt.and_then(|r| r.last_exit),
            })
        })
        .collect();

    let any_running = tunnel_states
        .iter()
        .any(|s| s["state"] == "running" || s["state"] == "starting");

    (
        StatusCode::OK,
        Json(json!({
            "service": crate::VERSION,
            "frpc_path": app.frpc_path,
            "frpc_installed": std::path::Path::new(&app.frpc_path).exists(),
            "running": any_running,
            "uptime_secs": app.started.elapsed().as_secs(),
            "token_set": !cfg.token.is_empty(),
            "remote_management": cfg.remote_management,
            "tunnels": tunnel_states,
            "tunnels_running": tunnel_states.iter().filter(|s| s["state"] == "running").count(),
        })),
    )
        .into_response()
}

async fn version() -> Response {
    (
        StatusCode::OK,
        Json(json!({"service": crate::VERSION, "frpc": "managed via NATFRP_FRPC_PATH"})),
    )
        .into_response()
}

async fn shutdown(State(app): State<Arc<AppState>>, headers: HeaderMap, auth: QToken) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    app.log("warn", "service", "shutdown requested via webui");
    let app2 = app.clone();
    tokio::spawn(async move {
        crate::frpc::stop_all(app2.clone()).await;
        let _ = app2.shutdown.send(true);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        std::process::exit(0);
    });
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

// ---------- 配置 ----------

#[derive(Deserialize)]
struct ConfigUpdate {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    log_stdout: Option<bool>,
    #[serde(default)]
    webui_port: Option<i32>,
    #[serde(default)]
    webui_host: Option<String>,
    #[serde(default)]
    webui_pass: Option<String>, // 立刻哈希化，不落明文
    #[serde(default)]
    update_interval: Option<i64>,
    #[serde(default)]
    remote_management: Option<bool>,
    #[serde(default)]
    remote_mgmt_pass: Option<String>, // 经 remote-kdf 派生后落盘
}

async fn get_config(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let cfg = app.config().await;
    (
        StatusCode::OK,
        Json(json!({
            "token_set": !cfg.token.is_empty(),
            "log_stdout": cfg.log_stdout,
            "webui_port": cfg.webui_port,
            "webui_host": cfg.webui_host,
            "webui_password_set": !cfg.webui_pass_hash.is_empty(),
            "update_interval": cfg.update_interval,
            "remote_management": cfg.remote_management,
            "remote_management_key_set": !cfg.remote_management_key.is_empty(),
        })),
    )
        .into_response()
}

async fn set_config(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Json(body): Json<ConfigUpdate>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let mut err = String::new();
    {
        let mut cfg = app.config.write().await;
        if let Some(t) = body.token {
            cfg.token = t; // 凭据仅内存 + 0600 config.json
        }
        if let Some(v) = body.log_stdout {
            cfg.log_stdout = v;
        }
        if let Some(v) = body.webui_port {
            cfg.webui_port = v;
        }
        if let Some(v) = body.webui_host {
            cfg.webui_host = v;
        }
        if let Some(v) = body.update_interval {
            cfg.update_interval = v;
        }
        if let Some(v) = body.remote_management {
            cfg.remote_management = v;
        }
        if let Some(p) = &body.webui_pass {
            if !p.is_empty() {
                if p.len() < 8 {
                    err = "webui_pass must be at least 8 characters".into();
                } else if let Ok(h) = crate::auth::hash_password(p) {
                    cfg.webui_pass_hash = h;
                } else {
                    err = "hash password failed".into();
                }
            }
        }
        if let Some(p) = &body.remote_mgmt_pass {
            if !p.is_empty() {
                if p.len() < 8 {
                    err = "remote_mgmt_pass must be at least 8 characters".into();
                } else {
                    match crate::kdf::remote_kdf(p) {
                        Ok(k) => {
                            cfg.remote_management_key = k;
                            cfg.remote_management = true;
                        }
                        Err(e) => err = e,
                    }
                }
            }
        }
    }
    if !err.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response();
    }
    if let Err(e) = app.save_config().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    app.log("info", "service", "config updated via webui");
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

// ---------- 隧道 ----------

async fn list_tunnels(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let tunnels = app.tunnels.read().await;
    let runtimes = app.runtimes.read().await;
    let list: Vec<Value> = tunnels
        .iter()
        .map(|t| {
            let rt = runtimes.get(&t.id);
            json!({
                "id": t.id,
                "name": t.name,
                "type": t.proxy_type,
                "node": t.node,
                "server_addr": t.server_addr,
                "server_port": t.server_port,
                "local_ip": t.local_ip,
                "local_port": t.local_port,
                "remote_port": t.remote_port,
                "custom_domains": t.custom_domains,
                "subdomain": t.subdomain,
                "enabled": t.enabled,
                "auto_restart": t.auto_restart,
                "state": rt.map(|r| r.state).unwrap_or(ProcState::Stopped),
                "pid": rt.and_then(|r| r.pid),
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({"tunnels": list}))).into_response()
}

#[derive(Deserialize)]
struct TunnelInput {
    name: String,
    #[serde(rename = "type", default = "default_ptype")]
    proxy_type: String,
    #[serde(default)]
    node: Option<String>,
    server_addr: String,
    server_port: u16,
    #[serde(default)]
    auth_token: Option<String>,
    #[serde(default = "default_local_ip")]
    local_ip: String,
    local_port: u16,
    #[serde(default)]
    remote_port: Option<u16>,
    #[serde(default)]
    custom_domains: Option<Vec<String>>,
    #[serde(default)]
    subdomain: Option<String>,
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_true")]
    auto_restart: bool,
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

impl TunnelInput {
    fn into_tunnel(self, id: u64, prev_token: Option<String>) -> Tunnel {
        Tunnel {
            id,
            name: self.name,
            proxy_type: self.proxy_type,
            node: self.node.unwrap_or_else(|| self.server_addr.clone()),
            server_addr: self.server_addr,
            server_port: self.server_port,
            auth_token: self.auth_token.or(prev_token).unwrap_or_default(),
            local_ip: self.local_ip,
            local_port: self.local_port,
            remote_port: self.remote_port,
            custom_domains: self.custom_domains.unwrap_or_default(),
            subdomain: self.subdomain,
            enabled: self.enabled,
            auto_restart: self.auto_restart,
        }
    }
}

async fn create_tunnel(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Json(input): Json<TunnelInput>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let id = frpc::next_id();
    let tunnel = input.into_tunnel(id, None);
    if let Err(e) = tunnel.validate() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }
    app.tunnels.write().await.push(tunnel.clone());
    if let Err(e) = app.persist_tunnels().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    app.log(
        "info",
        "service",
        &format!("tunnel {} ({}) created", id, tunnel.name),
    );
    if tunnel.enabled {
        frpc::start_tunnel(app.clone(), id).await;
    }
    (StatusCode::OK, Json(json!({"id": id}))).into_response()
}

async fn get_tunnel(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Path(id): Path<u64>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let tunnels = app.tunnels.read().await;
    match tunnels.iter().find(|t| t.id == id) {
        Some(t) => (
            StatusCode::OK,
            Json(serde_json::to_value(t).unwrap_or_default()),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

async fn update_tunnel(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Path(id): Path<u64>,
    Json(input): Json<TunnelInput>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let was_enabled;
    {
        let mut tunnels = app.tunnels.write().await;
        let Some(existing) = tunnels.iter_mut().find(|t| t.id == id) else {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
        };
        was_enabled = existing.enabled;
        let prev_token = Some(existing.auth_token.clone());
        *existing = input.into_tunnel(id, prev_token);
        if let Err(e) = existing.validate() {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
        }
    }
    if let Err(e) = app.persist_tunnels().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    // 重启生效
    if was_enabled {
        frpc::stop_tunnel(app.clone(), id).await;
    }
    let enabled = {
        let tunnels = app.tunnels.read().await;
        tunnels
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.enabled)
            .unwrap_or(false)
    };
    if enabled {
        frpc::start_tunnel(app.clone(), id).await;
    }
    app.log("info", "service", &format!("tunnel {id} updated"));
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

async fn delete_tunnel(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Path(id): Path<u64>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    {
        let mut tunnels = app.tunnels.write().await;
        let before = tunnels.len();
        tunnels.retain(|t| t.id != id);
        if tunnels.len() == before {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
        }
    }
    frpc::stop_tunnel(app.clone(), id).await;
    if let Err(e) = app.persist_tunnels().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    // 清理 per-tunnel 配置文件
    let _ = std::fs::remove_file(app.workdir().join("tunnels").join(format!("{id}.toml")));
    app.log("info", "service", &format!("tunnel {id} deleted"));
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

async fn start_tunnel(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Path(id): Path<u64>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    {
        let mut tunnels = app.tunnels.write().await;
        let Some(t) = tunnels.iter_mut().find(|t| t.id == id) else {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
        };
        t.enabled = true;
    }
    if let Err(e) = app.persist_tunnels().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    frpc::start_tunnel(app.clone(), id).await;
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

async fn stop_tunnel(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
    Path(id): Path<u64>,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    {
        let mut tunnels = app.tunnels.write().await;
        let Some(t) = tunnels.iter_mut().find(|t| t.id == id) else {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
        };
        t.enabled = false;
    }
    if let Err(e) = app.persist_tunnels().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    frpc::stop_tunnel(app.clone(), id).await;
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

// ---------- 日志 ----------

async fn get_logs(State(app): State<Arc<AppState>>, headers: HeaderMap, auth: QToken) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    let ring = app.logger.ring.lock().await;
    let lines: Vec<&LogLine> = ring.iter().collect();
    (StatusCode::OK, Json(json!({"logs": lines}))).into_response()
}

async fn clear_logs(
    State(app): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: QToken,
) -> Response {
    if let Err(r) = require_auth(&app, &headers, auth.0.as_deref()).await {
        return r;
    }
    app.logger.ring.lock().await.clear();
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

// ---------- WebSocket 推送 ----------

async fn ws(
    State(app): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let token_opt = QToken(params.get("token").cloned());
    if let Err(r) = require_auth(&app, &headers, token_opt.0.as_deref()).await {
        return r;
    }
    ws.on_upgrade(move |socket| ws_loop(app, socket))
}

async fn ws_loop(app: Arc<AppState>, mut socket: WebSocket) {
    // 订阅日志广播
    let mut log_rx = app.logger.tx.subscribe();

    // 周期性状态推送（5s，等价原版 XHR.poll 间隔）
    let mut status_tick = tokio::time::interval(std::time::Duration::from_secs(5));

    loop {
        tokio::select! {
            line = log_rx.recv() => {
                match line {
                    Ok(l) => {
                        let payload = serde_json::to_string(&json!({"type": "log", "log": l})).unwrap_or_default();
                        if socket.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            _ = status_tick.tick() => {
                let tunnels = app.tunnels.read().await;
                let runtimes = app.runtimes.read().await;
                let states: Vec<Value> = tunnels.iter().map(|t| {
                    let rt = runtimes.get(&t.id);
                    json!({
                        "id": t.id,
                        "state": rt.map(|r| r.state).unwrap_or(ProcState::Stopped),
                        "pid": rt.and_then(|r| r.pid),
                        "restarts": rt.map(|r| r.restarts).unwrap_or(0),
                    })
                }).collect();
                drop(tunnels);
                drop(runtimes);
                let payload = serde_json::to_string(&json!({"type": "status", "tunnels": states, "uptime_secs": app.started.elapsed().as_secs()})).unwrap_or_default();
                if socket.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {} // 忽略客户端消息（ping 由 axum 处理）
                    Some(Err(_)) => break,
                }
            }
        }
    }
}
