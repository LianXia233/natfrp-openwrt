# natfrpd — 独立变体：内嵌白色毛玻璃 WebUI

> 本目录是与主项目（`rust/` natfrpctl + 原生 LuCI）**并行**的独立实现变体：
> 面向不想依赖 LuCI 的场景（Debian 容器 / 旁路由 / 纯 WebUI 管理），
> WebUI 编译期内嵌进二进制，单文件交付，零运行时前端依赖。

## 与主项目的定位区别

| | 主项目 `natfrpctl`（rust/） | 本变体 `natfrpd` |
|---|---|---|
| WebUI | LuCI 原生 JS 视图（依赖 OpenWrt LuCI） | **内嵌 HTML5 白色毛玻璃 WebUI**（vanilla JS/CSS，无框架） |
| API 面 | rpcd + LuCI 视图 | 自带 REST + WebSocket（axum），可被任意前端消费 |
| 部署形态 | OpenWrt APK 单包 | 任意 Linux（OpenWrt / Debian / 容器），静态 musl 单二进制 |
| 配置 | UCI → config.json | config.json（兼容官方 natfrp-service 格式）+ tunnels/tunnels.json |
| frpc | 复用官方 vendor 二进制 | 同样复用官方 natfrp-frpc |

两者不共享配置锁与端口，**不要同时运行**（都会管理 `/etc/natfrp` 与 frpc 进程）。

## 目录

```
natfrpd/
├── Cargo.toml / Cargo.lock
├── src/           # Rust/Tokio + axum 后端
│   ├── main.rs    # serve / remote-kdf / -v / --help（CLI 兼容官方 natfrp-service）
│   ├── config.rs  # config.json 兼容读写（0600 原子写，明文密码自动迁移为 PBKDF2 哈希）
│   ├── auth.rs    # PBKDF2-SHA256(600k) + 随机会话令牌
│   ├── kdf.rs     # remote-kdf 兼容子命令
│   ├── state.rs   # 隧道模型 / 日志环形缓冲(2000) / 运行态
│   ├── frpc.rs    # frpc 进程监督（respawn + 指数退避，等价 procd respawn 语义）
│   ├── api.rs     # REST + WS（等价覆盖官方 NatfrpService 12 个 gRPC 方法）
│   └── web.rs     # include_dir 内嵌静态资源
├── web/           # 白色毛玻璃 WebUI（vanilla JS/CSS，编译期内嵌）
│   ├── index.html
│   ├── glass.css
│   └── app.js
└── openwrt/       # 交叉编译与手工部署说明（OpenWrt 插件包见 src/luci-app-natfrpd/）
                    # (完整 OpenWrt 插件包见 ../src/luci-app-natfrpd/)
```

## 构建

```sh
# 本机
cargo build --release            # target/release/natfrpd

# OpenWrt aarch64（musl 静态）
rustup target add aarch64-unknown-linux-musl
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-musl-gcc \
cargo build --release --target aarch64-unknown-linux-musl
```

## 运行

```sh
export NATFRP_SERVICE_WD=/etc/natfrp        # 工作目录（兼容官方）
export NATFRP_FRPC_PATH=/usr/bin/natfrp-frpc
natfrpd serve                                # 前台运行（procd 用）
```

首次访问 `http://<设备>:4101` → 引导设置管理密码（≥8 字符，PBKDF2 存储）→ 登录。

隧道数据存放在 `$NATFRP_SERVICE_WD/tunnels/tunnels.json`，每条隧道生成
per-tunnel frpc TOML（0600）由监督循环 spawn 官方 frpc 执行；崩溃自动重启（1s 起指数退避，上限 30s）。

## 安全设计

- WebUI 密码仅存 PBKDF2-SHA256(600k) 哈希；兼容旧 config.json 明文密码，加载后立即迁移并清零（凭据用后即焚）。
- config.json、隧道 TOML、tunnels.json 全部 0600。
- API 鉴权：`Authorization: Bearer <session>`（REST）或 `?token=`（WS），会话 24h 过期。
- WebUI 为明文 HTTP，生产环境建议前置 HTTPS（与官方文档建议一致）。

## 已验证

端到端测试通过（假 frpc 桩）：静态资源、密码引导/迁移、Bearer/query 双通道鉴权、
隧道 CRUD 与类型校验、ID 重启衔接、进程监督与日志转发、WS 状态/日志推送、
`remote-kdf` / `-v` / `--help | grep natfrp-service` CLI 兼容。
