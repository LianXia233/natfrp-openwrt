# luci-app-natfrp 3.1.9 完整逆向分析报告

> 分析对象: `luci-app-natfrp_arm64.ipk` (13.2 MB)
> 版本: `3.1.9-0.51.0-sakura-15.1` (SakuraFrp 启动器 OpenWrt 软件包)
> 许可证: AGPL-3.0-only · 维护者: iDea Leaper · 构建时间: 2023-08-16 (SourceDateEpoch 1692164172)

---

## 1. IPK 包结构

```
luci-app-natfrp_arm64.ipk (gzip tar)
├── debian-binary          # ipk 格式版本标记 "2.0"
├── control.tar.gz
│   ├── control            # 包元数据
│   ├── conffiles          # /etc/config/natfrp 为受保护配置
│   ├── postinst           # 标准 opkg 钩子
│   ├── postinst-pkg       # 清 LuCI 缓存 + HUP rpcd
│   ├── prerm              # 标准 opkg 钩子
│   └── prerm-pkg          # rm -rf /etc/natfrp (工作目录)
└── data.tar.gz
    ├── etc/config/natfrp                                # UCI 配置
    ├── etc/init.d/natfrp                                # procd init 脚本
    ├── usr/bin/natfrp-frpc    (17.4 MB, aarch64, Go)    # 隧道传输核心
    ├── usr/bin/natfrp-service (20.3 MB, aarch64, Go)    # 启动器服务
    ├── usr/lib/lua/luci/controller/natfrp.lua           # LuCI 路由
    ├── usr/lib/lua/luci/model/cbi/natfrp.lua            # LuCI 表单
    └── usr/lib/lua/luci/view/natfrp/service_status.htm  # 状态模板
```

**依赖**: 仅 `luci-compat`（CBI 兼容层）。架构标记为 `all`，但二进制按架构分发。

## 2. LuCI 层

### 2.1 controller (`natfrp.lua`)

- 入口检查 `/etc/config/natfrp` 存在才注册页面。
- 页面: `admin/services/natfrp` → CBI 表单，菜单名 "Sakura Frp"，优先级 10。
- API: `admin/services/natfrp/status` → JSON `{running, pid?}`，实现为 `pidof natfrp-service`。

### 2.2 cbi 模型 (`natfrp.lua`)

表单字段（NamedSection `main`）:

| UCI 选项 | 控件 | 校验 | 说明 |
|---|---|---|---|
| `status` | DummyValue→模板 | - | XHR 5s 轮询运行状态 |
| `enabled` | Flag | - | commit_handler: 启停 + 开机自启联动 (`/etc/init.d/natfrp enable/disable`) |
| `token` | Value | - | 访问密钥，留空保留原值 |
| `remote_mgmt` | Flag | - | 远程管理开关 |
| `remote_mgmt_pass` | Value | ≥8 字符 | E2E 密码，留空保留，首次启用必填 |
| `webui` | Flag | - | 内嵌 WebUI 开关 |
| `webui_port` | Value | 1-65535 | 默认 4101 |
| `webui_host` | Value | - | 默认 0.0.0.0，需 HTTPS 访问 |
| `webui_pass` | Value | ≥8 字符 | 连接密码，留空保留 |
| `check_update` | Flag | - | 自动检查更新（占存储空间警告） |

另含架构映射表：`uname -m` → 软件包架构（i386→386, x86_64→amd64, aarch64/armv8l→arm64, armv7l→armv7/arm_garbage, mips→mips/mipsle...），版本获取失败时用于报错提示。

### 2.3 service_status.htm

`XHR.poll(5, ...)` 每 5 秒轮询 status API，显示 "运行中, PID: xxx"（绿）或 "已停止"（红）。

## 3. init.d / procd 层 (`/etc/init.d/natfrp`)

- `START=90`, `USE_PROCD=1`, 工作目录 `/etc/natfrp`。
- 启动流程 (`start_instance`):
  1. 仅处理 `main` 实例，`enabled=1` 才启动。
  2. 健全性检查: `natfrp-service --help | grep natfrp-service`，失败报 "invalid executable...检查架构"。
  3. **UCI → config.json 编译**（读取旧 config.json 后逐项覆盖）:
     - `log_file: ""`（日志走 syslog/logger，不落盘）
     - `log_stdout: 1`
     - `token`: 若 UCI 中非空 → 写入 json 并**立即 uci 清空**（凭据用后即焚）
     - `webui_port / webui_host`: webui=1 时写入，否则 `webui_port: -1`（禁用）
     - `update_interval`: check_update=1 → 604800 (7天)，否则 -1
     - `webui_pass`: 同 token，用后即焚
     - `remote_management`: bool; 开启且 `remote_mgmt_pass` 非空时执行
       `natfrp-service remote-kdf <pass>` 派生密钥 → `remote_management_key`，原密码 uci 清空
  4. procd 实例: `respawn`, `file /etc/config/natfrp`（配置变更自动重启）。
  5. 启动命令: `natfrp-service --daemon --force-root`，环境变量:
     - `NATFRP_SERVICE_WD=/etc/natfrp`
     - `NATFRP_FRPC_PATH=/usr/bin/natfrp-frpc`
     - `NATFRP_UPDATE_OVERRIDE=launcher-openwrt`
     - `LANG=en_US.UTF-8`
- `reload_service` = 完全重启; trigger: `procd_add_reload_trigger natfrp`。

**config.json 完整格式**（逆向自 init 脚本 + 二进制字符串）:

```json
{
  "token": "...",
  "log_file": "",
  "log_stdout": true,
  "webui_port": 4101,
  "webui_host": "0.0.0.0",
  "webui_pass": "...",
  "update_interval": 604800,
  "remote_management": true,
  "remote_management_key": "..."
}
```

补充字段（二进制中出现）: `frpc_force_tls`, `frpc_log_level`, `frpc_state`, `frpc_traffic_opt`,
`frpc_version`, `update_url`, `multiaccount`, `api`。

## 4. natfrp-service 二进制（Go, 静态链接, stripped）

- BuildID: `dd26ba82450e5ee9aab6804ccc943735ad5fe840`
- 技术栈: Go + gRPC + protobuf + 内嵌 Vue3 + Naive UI WebUI（SakuraLauncher Web 版，内嵌于 `webui/assets/`）
- 命令行: `-v` (版本), `--help`, `--daemon`, `--force-root`, `remote-kdf <plain text key>`
- 崩溃时提示 `natfrp-service (core dumped)`；日志目录模式 `Logs/%s.%s.log`

### 4.1 gRPC 服务 `NatfrpService` (service name `natfrp-launcher-grpc`)

12 个方法（内嵌 WebUI 通过 WS-Mux 调用）:

| 方法 | 功能 |
|---|---|
| `Login` | 使用 token 登录（User 返回） |
| `Logout` | 登出 |
| `ReloadTunnels` | 重新拉取隧道列表 |
| `UpdateTunnel` | 修改隧道配置 |
| `AuthTunnel` | 隧道认证/启动 |
| `ReloadNodes` | 重新拉取节点列表 |
| `UpdateConfig` | 更新本地配置 |
| `CheckUpdate` | 检查服务/frpc 更新 |
| `ConfirmUpdate` | 确认执行更新 |
| `OpenCWD` | 打开工作目录（桌面版遗留） |
| `ClearLog` | 清空日志 |
| `Shutdown` | 关闭服务 |

另: `/launcher/control`（远程控制入口）、`/debug/events`、`/debug/requests`。

### 4.2 通信协议：WebSocket 多路复用 (WS-Mux)

内嵌 WebUI ↔ service 之间走 WebSocket，自定义 Mux 帧协议（protobuf 二进制）:

```
MuxFrame {
  ctl        = 1  (enum Mux_Control: New / Data / Close ...)
  id         = 2  (uint32, 随机生成, 不为 0)
  payload    = 3  (bytes, protobuf 编码的请求/响应体)
  serviceCode  = 4 (string, "OK" / gRPC 错误码)
  methodMessage = 5 (string, 错误详情)
}
```

请求帧携带 `service.typeName`（如 `NatfrpService`）+ 方法名；响应帧同 id 复用。
多个逻辑流复用一条 WS 连接，`clientStreaming`/`duplex` 未实现（UNIMPLEMENTED），
即全部为 unary + server-streaming（日志/流量推送）。

### 4.3 远程管理通道 (rm-api.natfrp.com, `natfrp-remote-mgmt-v2`)

- 连接远程管理网关（WebSocket），流量用 **libsodium secretbox**（XSalsa20-Poly1305）加密:
  每帧前置 24 字节随机 nonce，`crypto_secretbox_easy(payload, nonce, rm_key)`。
- `rm_key` 由用户 E2E 密码经 `remote-kdf` 命令派生（KDF 参数含 `kdf_idx`，
  二进制提示 "unsupported KDF %04x"，即带算法版本的派生格式）。
- 浏览器端跳转链接使用自定义协议 `web+natfrpl://connect?...` 与
  `parentOrigin`/`launcherBridge`/`session` 参数桥接。
- 远程侧 gRPC 转发: `Service/Remote`。

### 4.4 上游 API

| 端点 | 用途 |
|---|---|
| `api.natfrp.com/connect` | gRPC 登录/隧道/节点（challenge 握手: `ilsf-1-challenge`，防重放质询） |
| `api.natfrp.com/v4/Web` | Web 侧辅助 API |
| `rm-api.natfrp.com` | 远程管理网关 |
| `www.natfrp.com/_launcher/create-tunnel` | 创建隧道跳转 |
| `launcher.natfrp.com` | 更新分发（`NATFRP_UPDATE_OVERRIDE=launcher-openwrt` 指定更新通道） |
| `doc.natfrp.com` | 文档 |

认证头: `Authorization: Bearer <token>`、`X-Natfrp-Identifier`（设备标识）、
`X-Installation-Id`。TLS 自带 CA bundle（Go x509，含 GlobalSign/TWCA/emSign 等根证书）。

### 4.5 protobuf 消息（逆向自 Go struct tag）

```
User        { status=1(enum User_Status), name=2, email=3, avatar=4,
              remote_management=5, ... }
User_Status { Unknown=0, NoLogin=1, Ok=2 }

Tunnel      { id=1, name=2, type/protocol=3, node=4, remote_port=5,
              ip_port=3?, state=9(enum Tunnel_State), local_ip=10,
              local_port=11, realname=7, enabled=8, connections=3,
              traffic=9(repeated, packed, {total_ul=1, total_dl=2}),
              frpc_state=13, frpc_traffic_opt=14, frpc_force_tls=15,
              frpc_log_level=16, extra=6, speed=5, ... }

Node        { name=1, host=4, band=7, ... }

UpdateInfo  { service_version=1, frpc_version=2, update_url=7,
              download_total=4, download_completed=5, ... }

Log         { category=1(enum), level=2(enum), content=4, ... }

MuxFrame    { ctl=1, id=2, payload=3, serviceCode=4, methodMessage=5 }
```

### 4.6 frpc 状态机（内嵌 WebUI 显示用）

```
Unknown / NoLogin / Pending / STARTED / RUNNING / CRASHED / deleted
```

隧道枚举相关字符串: `WritingConfig / Connecting / NetworkError / Loaded / Serving`。

## 5. natfrp-frpc 二进制

- 17.4 MB Go 静态二进制，frp(fatedier) 内核 + SakuraFrp 私有认证扩展。
- 与 `natfrp-service` 通过环境/配置文件对接（`NATFRP_FRPC_PATH` 指向）。
- 实际隧道数据面完全由它承担；service 仅负责配置下发与进程监督。
- SakuraFrp 的登录质询（`ilsf-1-challenge`）与私有认证协议未公开，无法也不应破解——
  数据面必须复用官方 frpc 二进制。

## 6. 安全观察

1. **凭据用后即焚**: token/webui_pass/remote_mgmt_pass 写入 config.json 后立即从 UCI 清除，
   config.json 权限为默认（工作目录 /etc/natfrp），运行后文件内长期持有明文 token。
2. `--force-root` 强制 root 运行。
3. WebUI 明文 HTTP（文档称"需 HTTPS"，由用户自行前置反代）。
4. prerm 卸载时直接 `rm -rf /etc/natfrp`，工作目录无保留。
5. 远程管理通道有 E2E 加密（XSalsa20-Poly1305 + KDF），设计尚可，但 KDF 密钥落在 config.json。

## 7. 重写移植方案（Rust/Tokio + JS/CSS）

### 架构

```
┌────────────────────────────────────────────────┐
│  HTML5 WebUI (白色毛玻璃, vanilla JS/CSS)        │
│  登录 / 概览 / 隧道 / 实时日志 / 设置             │
└──────────────┬─────────────────────────────────┘
               │ REST (JSON) + WebSocket
┌──────────────┴─────────────────────────────────┐
│  natfrpd  (Rust + Tokio + axum)                 │
│  · config.json 兼容读写                          │
│  · PBKDF2 会话认证                               │
│  · frpc 进程监督 (respawn / 状态机)              │
│  · 日志环形缓冲 + WS 推送                        │
│  · remote-kdf 兼容子命令                         │
└──────────────┬─────────────────────────────────┘
               │ spawn + 配置下发
┌──────────────┴─────────────────────────────────┐
│  natfrp-frpc (官方二进制, 数据面不动)             │
└────────────────────────────────────────────────┘
```

- **数据面不重造**: SakuraFrp 私有认证协议（challenge 握手）保留官方 frpc 二进制，
  我们的 service 层负责进程生命周期、配置、日志、UI——与原 natfrp-service 的角色划分一致。
- **配置兼容**: config.json 字段与原版一致，UCI 编译逻辑与 init 脚本语义一致，
  凭据同样"用后即焚"，可无缝替换。
- **API 面自洽**: 原版 WebUI↔service 用 gRPC-over-WS-Mux（protobuf 二进制），
  重写版改为 REST+JSON / WebSocket（更简单、可被任意前端消费），功能等价覆盖
  12 个 gRPC 方法对应的能力。
- **认证**: WebUI 密码 PBKDF2-HMAC-SHA256(≥100k 迭代) + 随机会话令牌，
  摆脱原版"明文密码落 config.json"的模式（仅存派生密钥）。
