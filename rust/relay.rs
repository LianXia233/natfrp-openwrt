//! 明文 HTTP 入口。
//!
//! 守护进程的 WebUI 只提供 HTTPS，且登录依赖浏览器的 WebCrypto（仅安全上下文可用）。
//! 这里在对外端口上做两件事：
//!   1. 明文 HTTP 接入，转发给回环上的 HTTPS 端口；
//!   2. 给首页 HTML 注入一个 WebCrypto 兼容层，让登录在 http:// 下也能完成。
//!
//! WebSocket 升级后切为裸字节转发，gRPC 流量不受影响。
//!
//! 转发分两条路：**非 HTML 一律流式泵**（JS/CSS/图片这些 MB 级资源不再整块进内存），
//! 只有需要注入脚本的 HTML 才缓冲后重写。两条路都有明确的超时与总量上限，
//! 任何一条连接都不允许无限期占着 32 个槽位之一。

use crate::sh;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const OPENSSL_BIN: &str = "/usr/bin/openssl";
const INJECT_JS: &str = include_str!("inject.js");
const MAX_HEAD: usize = 64 * 1024;
/// 明文入口暴露在 LAN 上，必须有上限：每连接一个线程 + 一条 openssl 进程
const MAX_CONNS: usize = 32;
/// 客户端侧读写超时
const IO_TIMEOUT: Duration = Duration::from_secs(15);
/// 等上游（回环 HTTPS）响应头的时间上限
const UP_HEAD: Duration = Duration::from_secs(20);
/// 上游相邻两块数据之间允许的空闲
const UP_IDLE: Duration = Duration::from_secs(30);
/// 单条请求（含 body 泵送）的总时长上限
const UP_TOTAL: Duration = Duration::from_secs(120);
/// WebSocket 空闲上限：完全不限时会让断掉的客户端永久占位
const WS_IDLE: Duration = Duration::from_secs(600);
/// 需要注入的 HTML 最大缓冲量，超过就放弃改写、原样流式转发
const MAX_HTML: usize = 2 * 1024 * 1024;
const CHUNK: usize = 8 * 1024;
/// 每条连接最多 3 个线程（处理 / 读上游 / 泵 body）。默认 2 MiB 线程栈在
/// 32 并发下会虚占近 200 MiB 虚拟内存；relay 的线程只做同步 IO，256 KiB 足够。
const WORKER_STACK: usize = 256 * 1024;

/// 以固定的小栈启动 relay 工作线程（spawn 失败时静默放弃，由调用方兜底）。
fn spawn_worker<F: FnOnce() + Send + 'static>(f: F) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("natfrp-relay".into())
        .stack_size(WORKER_STACK)
        .spawn(f)
}

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// 连接配额，Drop 时归还
struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 明文入口自身不做 TLS，解密靠外部 openssl 命令行。
pub fn openssl_available() -> bool {
    sh::is_executable(OPENSSL_BIN)
}

pub fn serve(bind: &str, upstream: &str) -> Result<(), String> {
    let listener = TcpListener::bind(bind).map_err(|e| format!("监听 {} 失败: {}", bind, e))?;

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };

        if ACTIVE.fetch_add(1, Ordering::Relaxed) >= MAX_CONNS {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
            reject(stream, "503 Service Unavailable");
            continue;
        }

        let up = upstream.to_string();
        // 先把配额交给闭包：spawn 失败时闭包被丢弃，Slot 随之归还配额
        let slot = Slot;
        let _ = spawn_worker(move || {
            let _slot = slot;
            handle(stream, &up);
        });
    }

    Ok(())
}

/// 明确回一个短响应，而不是静默断开
fn reject(mut stream: TcpStream, status: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            status
        )
        .as_bytes(),
    );
    let _ = stream.flush();
}

fn handle(mut client: TcpStream, upstream: &str) {
    let _ = client.set_read_timeout(Some(IO_TIMEOUT));
    let _ = client.set_write_timeout(Some(IO_TIMEOUT));

    // 先读请求头再拉起 openssl：畸形/垃圾连接不必付一次 fork+TLS 握手的代价
    let mut req = Vec::new();
    match read_head(&mut client, &mut req) {
        Head::Done => {}
        Head::TooLarge => {
            reject(client, "431 Request Header Fields Too Large");
            return;
        }
        Head::Empty | Head::Failed => return,
    }

    let mut child = match spawn_upstream(upstream) {
        Some(c) => c,
        None => return,
    };

    let (mut to_up, from_up) = match (child.stdin.take(), child.stdout.take()) {
        (Some(i), Some(o)) => (i, o),
        _ => {
            kill(&mut child);
            return;
        }
    };

    // 只在请求头里做大小写无关的字节扫描：不做整段 utf8_lossy + to_lowercase 拷贝，
    // 也不会被 POST body 里恰好出现的 "upgrade: websocket" 之类字样误判。
    let head_end = find(&req, b"\r\n\r\n").map(|i| i + 4).unwrap_or(req.len());
    let head = &req[..head_end];
    let wants_body = find_ci(head, b"content-length:").is_some()
        || find_ci(head, b"transfer-encoding:").is_some();
    let wants_ws = find_ci(head, b"upgrade: websocket").is_some()
        || find_ci(head, b"upgrade:websocket").is_some();

    // WebSocket 必须原样转发（保留 Connection: Upgrade 与后续裸字节），不能改写头部
    if wants_ws {
        relay_websocket(&mut client, req, to_up, from_up);
        kill(&mut child);
        return;
    }

    if write_all(&mut to_up, &sanitize_request(&req)).is_err() {
        kill(&mut child);
        return;
    }

    // 带正文的请求：把剩余 body 继续泵给上游（以前只转发首块，大 body 会被截断）。
    // 注意 read_head 已经把请求头之后的字节一并收进 req 并转发过了，这里只补剩下的。
    if wants_body {
        if let Ok(mut reader) = client.try_clone() {
            let _ = spawn_worker(move || {
                let _ = pump_body(&mut reader, &mut to_up, UP_TOTAL);
            });
        }
    }

    let mut rx = spawn_reader(from_up);
    let head = match collect_head(&mut rx, &mut client) {
        Some(h) => h,
        None => {
            kill(&mut child);
            return;
        }
    };

    if !serve_response(&head, &mut rx, &mut client) {
        sh::warn("relay: 上游响应超时或过大，已截断");
    }
    let _ = client.flush();
    kill(&mut child);
}

/// 关掉写端并回收子进程，避免 `child.kill()` 后留僵尸
fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_upstream(upstream: &str) -> Option<Child> {
    Command::new(OPENSSL_BIN)
        .args([
            "s_client",
            "-quiet",
            "-connect",
            upstream,
            "-servername",
            "localhost",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// 管道不支持 `set_read_timeout`，所以把读放进独立线程；
/// 主线程 `recv_timeout` 超时后 kill 子进程，写端关闭 → 线程自然结束，不泄漏。
fn spawn_reader(mut src: ChildStdout) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    let _ = spawn_worker(move || {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

/// 收满响应头（含 CRLFCRLF）。超过 `MAX_HEAD` 直接放弃，避免被超大头部拖住。
fn collect_head(rx: &mut mpsc::Receiver<Vec<u8>>, client: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    let start = Instant::now();
    loop {
        let idle = if buf.is_empty() { UP_HEAD } else { UP_IDLE };
        if start.elapsed() > UP_TOTAL {
            return None;
        }
        match rx.recv_timeout(idle) {
            Ok(chunk) => {
                buf.extend_from_slice(&chunk);
                if buf.len() > MAX_HEAD {
                    let _ = write_all(client, b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
                    return None;
                }
                if find(&buf, b"\r\n\r\n").is_some() {
                    return Some(buf);
                }
            }
            // 上游没有响应就结束
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return if buf.is_empty() { None } else { Some(buf) };
            }
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
        }
    }
}

/// 响应头字段（原始字节，不做有损解码）
struct Resp<'a> {
    raw: &'a [u8],
    lines: Vec<&'a [u8]>,
    status: u16,
    content_type: Vec<u8>,
    encoded: bool,
    chunked: bool,
    body_len: Option<usize>,
}

impl<'a> Resp<'a> {
    /// 入参可以是纯头部，也可以带结尾的 CRLFCRLF 甚至 body 前缀——都会先切到真正的行
    /// 边界。否则 `split('\r')` 会把终止空行当成两个空头部行，重建时多写一对 CRLF，
    /// 响应体整体平移 2 字节（端到端实测：gzip 流丢头、JS 内容错位）。
    fn parse(head: &'a [u8]) -> Resp<'a> {
        let body = match find(head, b"\r\n\r\n") {
            Some(i) => &head[..i],
            None => head,
        };
        let lines: Vec<&'a [u8]> = body.split(|b| *b == b'\r').map(strip_lf).collect();
        let mut status = 0u16;
        let mut content_type = Vec::new();
        let mut encoded = false;
        let mut chunked = false;
        let mut body_len = None;

        for (i, line) in lines.iter().enumerate() {
            let low = line.to_ascii_lowercase();
            if i == 0 {
                // 状态行按 token 取，`HTTP/1.1 200`（没有 reason phrase）也要认
                status = low
                    .split(|b| *b == b' ')
                    .nth(1)
                    .and_then(|t| std::str::from_utf8(t).ok())
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(0);
                continue;
            }
            if low.starts_with(b"content-type:") {
                content_type = low.split_at(13).1.to_vec();
            } else if low.starts_with(b"content-encoding:") {
                encoded = true;
            } else if low.starts_with(b"transfer-encoding:") && find(&low, b"chunked").is_some() {
                chunked = true;
            } else if low.starts_with(b"content-length:") {
                body_len = std::str::from_utf8(low.split_at(15).1)
                    .ok()
                    .and_then(|v| v.trim().parse().ok());
            }
        }

        Resp {
            raw: head,
            lines,
            status,
            content_type,
            encoded,
            chunked,
            body_len,
        }
    }

    fn is_html(&self) -> bool {
        find(&self.content_type, b"text/html").is_some() && !self.encoded
    }

    fn has_body(&self) -> bool {
        // 1xx / 204 / 304 不允许带正文，也就不能给它们补 Content-Length
        !matches!(self.status, 0 | 100..=199 | 204 | 304)
    }

    /// 逐行重建响应头：丢 `Connection`/`Keep-Alive`（我们一定关连接），
    /// 可选丢 `Content-Length`/`Transfer-Encoding`（要重新框定正文时），并补上必要字段。
    fn rebuild(&self, drop_framing: bool, extra_cl: Option<usize>) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(self.raw.len() + 64);
        for line in &self.lines {
            let low = line.to_ascii_lowercase();
            if low.starts_with(b"connection:")
                || low.starts_with(b"keep-alive:")
                || (drop_framing
                    && (low.starts_with(b"content-length:")
                        || low.starts_with(b"transfer-encoding:")))
            {
                continue;
            }
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
        if let Some(n) = extra_cl {
            out.extend_from_slice(format!("Content-Length: {}\r\n", n).as_bytes());
        }
        out.extend_from_slice(b"Connection: close\r\n\r\n");
        out
    }
}

fn strip_lf(line: &[u8]) -> &[u8] {
    if line.first() == Some(&b'\n') {
        &line[1..]
    } else {
        line
    }
}

/// 把响应送出去。返回 false 表示中途超时/超限（调用方记一条日志）。
fn serve_response(head: &[u8], rx: &mut mpsc::Receiver<Vec<u8>>, client: &mut TcpStream) -> bool {
    let hterm = match find(head, b"\r\n\r\n") {
        Some(p) => p,
        None => return false,
    };
    let resp = Resp::parse(&head[..hterm]);
    let pread = &head[hterm + 4..];

    // 只有「HTML + 未压缩 + 体积可控」才缓冲改写，其余一律流式
    if !resp.is_html() || resp.body_len.map(|n| n > MAX_HTML).unwrap_or(false) {
        let out = resp.rebuild(false, None);
        if write_all(client, &out).is_err() || write_all(client, pread).is_err() {
            return true;
        }
        return pump_response(rx, client, UP_TOTAL);
    }

    let mut body: Vec<u8> = Vec::with_capacity(8 * 1024);
    body.extend_from_slice(pread);
    if !pump_into(rx, &mut body, UP_TOTAL) {
        return false;
    }
    if body.len() > MAX_HTML {
        // 已经涨得太大：放弃注入，按原样吐出去（连接马上关，浏览器仍能拿到内容）
        let out = resp.rebuild(false, None);
        let _ = write_all(client, &out);
        let _ = write_all(client, &body);
        return true;
    }

    let raw = if resp.chunked { dechunk(&body) } else { body };
    let injected = inject(&raw);
    let out = resp.rebuild(
        true,
        if resp.has_body() {
            Some(injected.len())
        } else {
            None
        },
    );
    write_all(client, &out).is_ok() && write_all(client, &injected).is_ok()
}

/// 流式：把上游剩余内容原样转发
fn pump_response(
    rx: &mut mpsc::Receiver<Vec<u8>>,
    client: &mut TcpStream,
    budget: Duration,
) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match rx.recv_timeout(left.min(UP_IDLE)) {
            Ok(chunk) => {
                if write_all(client, &chunk).is_err() {
                    return true;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return true,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if deadline.elapsed() >= budget {
                    return false;
                }
                // 空闲但未超总预算：上游可能只是慢，再等一轮
            }
        }
    }
}

/// 缓冲：把上游剩余内容收进 vec
fn pump_into(rx: &mut mpsc::Receiver<Vec<u8>>, out: &mut Vec<u8>, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match rx.recv_timeout(left.min(UP_IDLE)) {
            Ok(chunk) => {
                out.extend_from_slice(&chunk);
                if out.len() > MAX_HTML {
                    return true;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return true,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if deadline.elapsed() >= budget {
                    return false;
                }
            }
        }
    }
}

/// `client -> upstream` 的 body 泵（带总时长上限，绝不无限挂线程）
/// 把 `client -> upstream` 的剩余正文泵出去（带总时长上限，结对不无限挂线程）
/// 把 `client -> upstream` 的剩余正文泵出去（带总时长上限，结对不无限挂线程）。
/// 空闲超时由调用方在 socket 上预设的 `read_timeout` 负责（泛型 `Read` 没这个接口）。
fn pump_body<R: Read, W: Write>(src: &mut R, dst: &mut W, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    let mut buf = [0u8; CHUNK];
    loop {
        if deadline.elapsed() >= budget {
            return false;
        }
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if dst.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = dst.flush();
    true
}

fn relay_websocket(
    client: &mut TcpStream,
    req: Vec<u8>,
    mut to_up: ChildStdin,
    from_up: ChildStdout,
) {
    if write_all(&mut to_up, &req).is_err() {
        return;
    }
    let _ = to_up.flush();

    let mut reader = match client.try_clone() {
        Ok(c) => c,
        Err(_) => return,
    };
    let up_thread = match spawn_worker(move || {
        // 不再完全关掉读超时：断掉的客户端不该永久占着连接槽
        let _ = reader.set_read_timeout(Some(WS_IDLE));
        let mut buf = [0u8; CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if to_up.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = to_up.flush();
    }) {
        Ok(h) => h,
        Err(_) => {
            let _ = client.shutdown(std::net::Shutdown::Both);
            return;
        }
    };

    let rx = spawn_reader(from_up);
    loop {
        match rx.recv_timeout(WS_IDLE) {
            Ok(chunk) => {
                if client.write_all(&chunk).is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => break,
        }
    }

    let _ = client.flush();
    // 关闭两端，唤醒可能仍在 read 的转发线程
    let _ = client.shutdown(std::net::Shutdown::Both);
    let _ = up_thread.join();
}

/// 读到请求头结束（含空行）
enum Head {
    Done,
    /// 头部超长：应回 431 而不是静默断开
    TooLarge,
    /// 对端在读到任何字节前就断开
    Empty,
    Failed,
}

fn read_head<R: Read>(sock: &mut R, out: &mut Vec<u8>) -> Head {
    let mut buf = [0u8; 4096];
    let mut scanned = 0usize;
    loop {
        // 只在新增区间里找分隔符，别每轮把整个缓冲区重扫一遍
        if let Some(pos) = find(&out[scanned.saturating_sub(3)..], b"\r\n\r\n") {
            let _ = pos;
            return Head::Done;
        }
        if out.len() > MAX_HEAD {
            return Head::TooLarge;
        }
        match sock.read(&mut buf) {
            Ok(0) => {
                return if out.is_empty() {
                    Head::Empty
                } else {
                    Head::Failed
                }
            }
            Ok(n) => {
                scanned = out.len();
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => return Head::Failed,
        }
    }
}

/// 改写出站请求头（纯字节处理，不做有损解码）：
///   - 强制 `Connection: close`，这样响应一定以 EOF 结束，便于整体改写 body；
///   - 去掉 `Accept-Encoding`：响应 body 需要注入脚本，若上游压缩过就无法安全改写，
///     而浏览器默认会带 gzip，原样转发几乎必然拿到压缩后的 HTML。
///
/// 以前这里先 `String::from_utf8_lossy(req)` 再拿**字符下标**去切**字节数组**：
/// 请求头里每出现一个非法字节，偏移就会多 3，`idx.min(len)` 又把越界 panic 变成
/// 空切片 —— 结果是 POST body 被整段丢掉，上游却一直等 body。现在全程按字节走。
fn sanitize_request(req: &[u8]) -> Vec<u8> {
    let head_end = match find(req, b"\r\n\r\n") {
        Some(i) => i,
        None => return req.to_vec(),
    };

    let mut out: Vec<u8> = Vec::with_capacity(req.len() + 64);
    for line in req[..head_end].split(|b| *b == b'\r') {
        let line = strip_lf(line);
        let low = line.to_ascii_lowercase();
        if low.starts_with(b"connection:") || low.starts_with(b"accept-encoding:") {
            continue;
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n");
    out.extend_from_slice(b"Accept-Encoding: identity\r\n");
    out.extend_from_slice(b"\r\n");
    // 原请求若带正文（POST 等），按字节偏移原样跟上
    out.extend_from_slice(&req[head_end + 4..]);
    out
}

/// 注入 WebCrypto 兼容层。
///
/// 插入位置：优先 `<head>` 之后（早于页面自己的模块脚本）；页面没有 `<head>` 时
/// 退到 `<!DOCTYPE ...>` / `<html ...>` 之后 —— **不能插在最前面**，那样 doctype
/// 会被挪到脚本之后，浏览器按 quirks mode 渲染，页面尺寸整体跑偏。
fn inject(html: &[u8]) -> Vec<u8> {
    let snippet = format!("<script>{}</script>", INJECT_JS);
    let tag = snippet.as_bytes();

    if let Some(at) = head_insert_point(html) {
        let mut out = Vec::with_capacity(html.len() + tag.len());
        out.extend_from_slice(&html[..at]);
        out.extend_from_slice(tag);
        out.extend_from_slice(&html[at..]);
        return out;
    }

    // 兜底也插在 doctype / <html> 之后；两者都没有才插到开头
    let at = doctype_end(html).unwrap_or(0);
    let mut out = Vec::with_capacity(html.len() + tag.len());
    out.extend_from_slice(&html[..at]);
    out.extend_from_slice(tag);
    out.extend_from_slice(&html[at..]);
    out
}

/// `<head>` 结束位置。`<head` 必须紧跟 `>` 或空白，否则会命中 `<header>`。
fn head_insert_point(html: &[u8]) -> Option<usize> {
    let mut from = 0usize;
    loop {
        let h = from + find_ci(&html[from..], b"<head")?;
        let after = h + 5;
        let next = *html.get(after)?;
        if !(next == b'>' || next.is_ascii_whitespace()) {
            from = after;
            continue;
        }
        let gt = html[after..].iter().position(|b| *b == b'>')?;
        return Some(after + gt + 1);
    }
}

fn doctype_end(html: &[u8]) -> Option<usize> {
    if let Some(d) = find_ci(html, b"<!doctype") {
        if let Some(gt) = html[d..].iter().position(|b| *b == b'>') {
            return Some(d + gt + 1);
        }
    }
    if let Some(h) = find_ci(html, b"<html") {
        if let Some(gt) = html[h..].iter().position(|b| *b == b'>') {
            return Some(h + gt + 1);
        }
    }
    None
}

fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < body.len() {
        let line_end = match find(&body[i..], b"\r\n") {
            Some(p) => i + p,
            None => break,
        };
        let size_str = String::from_utf8_lossy(&body[i..line_end]);
        let size = match usize::from_str_radix(
            size_str.trim().split(';').next().unwrap_or("0").trim(),
            16,
        ) {
            Ok(s) => s,
            Err(_) => break,
        };
        i = line_end + 2;
        if size == 0 {
            break;
        }
        let end = (i + size).min(body.len());
        out.extend_from_slice(&body[i..end]);
        i = end + 2;
    }
    out
}

fn write_all<W: Write>(w: &mut W, data: &[u8]) -> std::io::Result<()> {
    w.write_all(data)?;
    w.flush()
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| {
        w.iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_after_head() {
        let html = b"<html><head><title>x</title></head><body>hi</body></html>";
        let out = inject(html);
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("<html><head><script>"));
        assert!(text.contains("<title>x</title>"));
        assert!(text.ends_with("</html>"));
    }

    #[test]
    fn inject_never_breaks_doctype() {
        // 没有 <head> 的 HTML：脚本必须在 doctype 之后，否则进 quirks mode
        let html = b"<!DOCTYPE html>\n<html><body>x</body></html>";
        let out = String::from_utf8_lossy(&inject(html)).to_string();
        assert!(
            out.starts_with("<!DOCTYPE html>"),
            "{}",
            &out[..70.min(out.len())]
        );
        assert!(out.find("<script>").unwrap() < out.find("<body>").unwrap());
    }

    #[test]
    fn head_tag_is_not_header_tag() {
        // `<header>` 不是 `<head>`，不该被当成插入点
        let html = b"<!DOCTYPE html><body><header class=x>nav</header></body>";
        let at = head_insert_point(html);
        assert!(at.is_none(), "不该匹配到 <header>");
        let out = String::from_utf8_lossy(&inject(html)).to_string();
        assert!(
            out.starts_with("<!DOCTYPE html><script>"),
            "{}",
            &out[..70.min(out.len())]
        );
    }

    #[test]
    fn decodes_chunked() {
        let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(dechunk(body), b"hello world".to_vec());
    }

    #[test]
    fn strips_accept_encoding_and_forces_close() {
        let req = b"GET / HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip, deflate\r\nConnection: keep-alive\r\n\r\n";
        let out = String::from_utf8_lossy(&sanitize_request(req)).to_string();
        assert!(!out.to_lowercase().contains("accept-encoding: gzip"));
        assert!(out.contains("Accept-Encoding: identity"));
        assert!(out.contains("Connection: close"));
        assert!(!out.contains("keep-alive"));
    }

    #[test]
    fn request_body_survives_invalid_utf8_in_headers() {
        let mut req: Vec<u8> = Vec::new();
        req.extend_from_slice(
            b"POST /api HTTP/1.1\r\nX-Raw: \xff\xfe\r\nContent-Length: 4\r\n\r\nabcd",
        );
        let out = sanitize_request(&req);
        // body 必须原样跟在头后面（旧实现会整段丢掉）
        assert!(
            out.ends_with(b"\r\n\r\nabcd") || out.ends_with(b"abcd"),
            "{:?}",
            out
        );
        let tail = &out[out.len() - 4..];
        assert_eq!(tail, b"abcd");
        // 非法字节不该被改写成 U+FFFD
        assert!(
            !out.contains(&0xEF) || out.windows(3).filter(|w| w == b"\xef\xbf\xbd").count() == 0
        );
        assert!(out.windows(2).any(|w| w == b"\xff\xfe"));
    }

    #[test]
    fn encoded_body_is_left_untouched() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\n\r\n";
        let out = Resp::parse(resp);
        assert!(!out.is_html(), "压缩流里绝不能插入 <script>");
    }

    #[test]
    fn status_without_reason_still_counts() {
        // 旧实现用 contains(" 200 ")，缺 reason phrase 就判定失败丢掉 Content-Length
        let resp = b"HTTP/1.1 200\r\nContent-Type: text/html\r\nContent-Length: 7\r\n\r\n";
        let h = Resp::parse(resp);
        assert_eq!(h.status, 200);
        assert!(h.is_html());
        let rebuilt = String::from_utf8_lossy(&h.rebuild(true, Some(9))).to_string();
        assert!(rebuilt.contains("Content-Length: 9"));
        assert!(rebuilt.contains("Connection: close"));
        assert!(!rebuilt.contains("Content-Type: application/json"));
    }

    #[test]
    fn no_content_length_for_304() {
        let resp = b"HTTP/1.1 304 Not Modified\r\nContent-Type: text/html\r\n\r\n";
        let h = Resp::parse(resp);
        assert!(!h.has_body());
        let rebuilt =
            String::from_utf8_lossy(&h.rebuild(true, if h.has_body() { Some(3) } else { None }))
                .to_string();
        assert!(!rebuilt.contains("Content-Length"));
    }

    #[test]
    fn rebuild_drops_keep_alive_headers() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nContent-Length: 2\r\n\r\n";
        let h = Resp::parse(resp);
        let rebuilt = String::from_utf8_lossy(&h.rebuild(true, Some(4))).to_string();
        assert!(!rebuilt.to_lowercase().contains("keep-alive:"));
        assert!(!rebuilt.contains("Content-Length: 2"));
        assert!(rebuilt.contains("Content-Length: 4"));
        assert!(rebuilt.contains("Connection: close"));
    }

    #[test]
    fn head_with_terminator_is_not_double_counted() {
        // 回归：头部带结尾空行时不能多写 CRLF，否则响应体会平移 2 字节
        let h = Resp::parse(b"HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\n\r\n");
        let out = h.rebuild(false, None);
        let text = String::from_utf8_lossy(&out).to_string();
        assert!(text.ends_with("\r\n\r\n"), "尾部应只有一对空行: {:?}", text);
        assert!(!text.contains("\r\n\r\n\r\n"), "多写了一对 CRLF");
    }

    #[test]
    fn head_scan() {
        // read_head 读到空行为止；同一包里的 body 前缀会留在 out 里交给后续转发
        let mut buf: &[u8] = b"GET / HTTP/1.1\r\nHost: a\r\n\r\nbody-here";
        let mut out = Vec::new();
        assert!(matches!(read_head(&mut buf, &mut out), Head::Done));
        assert!(find(&out, b"\r\n\r\n").is_some());
        assert!(out.starts_with(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n"));
        // read_head 会把同一包里的 body 前缀一并收下（真 socket 上未读走的留给 pump），
        // 因此 out 必然以头部开始，并且包含已经收到的正文片段。
        assert!(out.starts_with(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n"));
        assert!(out.ends_with(b"body-here"));
        assert_eq!(buf.len(), 0);

        let mut empty: &[u8] = b"";
        let mut o2 = Vec::new();
        assert!(matches!(read_head(&mut empty, &mut o2), Head::Empty));

        // 超过 MAX_HEAD 要报 TooLarge（调用方回 431），不能静默丢弃
        let big = b"POST / HTTP/1.1\r\nX: "
            .iter()
            .cloned()
            .chain(std::iter::repeat(b'a').take(MAX_HEAD + 64))
            .collect::<Vec<u8>>();
        let mut src: &[u8] = &big;
        let mut o3 = Vec::new();
        assert!(matches!(read_head(&mut src, &mut o3), Head::TooLarge));
    }

    #[test]
    fn leaves_encoded_body_untouched_compat() {
        // 兼容原有用例：确认压缩响应不会被注入
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\n\r\n";
        let parsed = Resp::parse(resp);
        let out = parsed.rebuild(false, None);
        let text = String::from_utf8_lossy(&out).to_lowercase();
        assert!(!text.contains("<script>"));
        assert!(text.contains("content-encoding: gzip"));
    }

    #[test]
    fn html_response_is_rewritten_with_length() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 12\r\n\r\n";
        let parsed = Resp::parse(resp);
        assert!(parsed.is_html());
        let body = inject(b"<html></html>");
        let out = parsed.rebuild(true, Some(body.len()));
        let text = String::from_utf8_lossy(&out).to_lowercase();
        assert!(text.contains("connection: close"));
        assert!(text.contains(&format!("content-length: {}", body.len())));
        assert!(String::from_utf8_lossy(&body).contains("<script>"));
    }
}
