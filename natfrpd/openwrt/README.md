# natfrpd — 部署说明

## 1. 原理

```
浏览器 ── HTTP/WS ──▶ natfrpd (Rust/Tokio, 内嵌白色毛玻璃 WebUI)
                          │ spawn + TOML 配置下发
                          ▼
                     natfrp-frpc (官方二进制, 数据面不动)
```

- natfrpd 承担原 natfrp-service 的角色: 配置管理、进程监督、日志、WebUI。
- SakuraFrp 私有认证协议（challenge 握手）不做破解，数据面复用官方 `natfrp-frpc`。
- config.json 字段与原版 natfrp-service 兼容，UCI 编译逻辑与原 init 脚本语义一致，
  可与 luci-app-natfrp 互换（二选一运行，不要同时起 natfrp-service 与 natfrpd）。

## 2. 手动部署（任意 Linux/OpenWrt，含 1GB RAM 设备）

```sh
# 1) 放置二进制 (交叉编译产物或本机编译)
install -m 0755 natfrpd /usr/bin/natfrpd
install -m 0755 natfrp-frpc /usr/bin/natfrp-frpc   # 来自官方 luci-app-natfrp 包

# 2) 工作目录与配置
mkdir -p /etc/natfrp/tunnels
cat > /etc/natfrp/config.json <<'EOF'
{
  "token": "",
  "log_file": "",
  "log_stdout": true,
  "webui_port": 4101,
  "webui_host": "0.0.0.0",
  "webui_pass": "",            # 首次启动后在 WebUI 设置; 或 UCI/init 写入后自动迁移
  "update_interval": -1,
  "remote_management": false,
  "remote_management_key": ""
}
EOF
chmod 600 /etc/natfrp/config.json

# 3) init 脚本 (procd)
install -m 0755 openwrt/natfrpd.init /etc/init.d/natfrpd
/etc/init.d/natfrpd enable
/etc/init.d/natfrpd start
```

首次访问 `http://<设备IP>:4101` → 设置管理密码（PBKDF2 存储，≥8 字符）→ 登录。

## 3. UCI 配置（与原 luci-app-natfrp 完全同名同语义）

```sh
uci set natfrp.main.enabled='1'
uci set natfrp.main.token='<你的访问密钥>'      # 启动后自动清除
uci set natfrp.main.webui='1'
uci set natfrp.main.webui_port='4101'
uci set natfrp.main.webui_pass='<管理密码>'     # 启动后自动清除, 迁移为 PBKDF2
uci set natfrp.main.remote_mgmt='1'
uci set natfrp.main.remote_mgmt_pass='<E2E密码>' # 经 remote-kdf 派生后清除
uci commit natfrp
/etc/init.d/natfrpd restart
```

## 4. CLI 兼容命令

```sh
natfrpd -v                     # 版本 (原 natfrp-service -v)
natfrpd --help                 # 帮助 (输出含 natfrp-service, 原版 init 检查逻辑可用)
natfrpd remote-kdf <明文密钥>   # 派生远程管理密钥 (原版同名命令)
natfrpd serve                  # 前台运行 (procd 调用)
```

## 5. 构建方式

### 本机 (x86_64)
```sh
cargo build --release    # 产物 target/release/natfrpd
```

### OpenWrt aarch64 交叉编译（静态 musl）
```sh
rustup target add aarch64-unknown-linux-musl
# 需 musl 交叉工具链, 如 musl.cc 的 aarch64-linux-musl-cross
RUST_TARGET=aarch64-unknown-linux-musl \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-musl-gcc \
cargo build --release --target aarch64-unknown-linux-musl
```

产物为静态链接二进制，可直接跑在 ImmortalWrt/Debian 路由器上。

## 6. 与原版差异对照

| 能力 | 原版 natfrp-service | natfrpd 重写版 |
|---|---|---|
| 配置格式 | config.json (Go) | 同格式兼容 |
| UCI 凭据用后即焚 | 是 | 是（init 脚本同语义） |
| WebUI ↔ 服务协议 | gRPC over WS-Mux (protobuf) | REST JSON + WebSocket |
| WebUI 密码存储 | 明文落 config.json | PBKDF2-SHA256 600k 轮哈希 |
| 内嵌 UI | Vue3 + Naive UI（深色） | vanilla JS/CSS 白色毛玻璃 |
| frpc 监督 | Go 内部 + procd respawn | Tokio 监督循环 + 指数退避 + procd respawn |
| remote-kdf | 未公开 KDF 格式 | PBKDF2-SHA256(600k)，自洽使用 |
| 数据面 | natfrp-frpc | natfrp-frpc（同一官方二进制） |

## 7. 安全说明

- config.json 0600；隧道 TOML 配置 0600（含服务器 token）。
- WebUI 密码仅存哈希；明文密码在 sanitize 后立即从 config.json 清除。
- WebUI 为明文 HTTP，生产环境建议前置 HTTPS（与原版文档建议一致）。
