//! 内嵌 WebUI 静态资源（编译期打包，运行零依赖）

use include_dir::{include_dir, Dir};

pub static WEB_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web");

/// 按路径返回静态资源
pub fn lookup(path: &str) -> Option<(&'static [u8], &'static str)> {
    let clean = path.trim_start_matches('/');
    let clean = if clean.is_empty() {
        "index.html"
    } else {
        clean
    };
    // 简单路径安全: 拒绝 .. 上跳
    if clean.split('/').any(|seg| seg == "..") {
        return None;
    }
    let file = WEB_DIR.get_file(clean)?;
    let mime = match clean.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    };
    Some((file.contents(), mime))
}
