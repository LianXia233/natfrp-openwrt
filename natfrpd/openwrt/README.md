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
- config.json 字段与原版 natfrp-service 兼容。完整 OpenWrt 插件包见
  `src/luci-app-natfrpd/`（UCI 命名空间 `/etc/config/natfrpd`、工作目录
  `/etc/natfrpd`、默认端口 4102）；与 luci-app-natfrp **二选一安装**
  （两者都管理 frpc 子进程并占用 WebUI 端口）。

## 2. 手动部署（任意 Linux/OpenWrt，含 1GB RAM 设备）

```sh
# 1) 放置二进制 (交叉编译产物或本机编译)
install -m 0755 natfrpd /usr/bin/natfrpd
install -m 0755 natfrp-frpc /usr/bin/natfrp-frpc   # 来自官方 luci-app-natfrp 包

# 2) 工作目录与配置（命名空间与插件包一致）
mkdir -p /etc/natfrpd/tunnels
cat > /etc/natfrpd/config.json <<'EOF'
{
  "token": "",
  "log_file": "",
  "log_stdout": true,
  "webui_port": 4102,
  "webui_host": "0.0.0.0",
  "webui_pass": "",            # 首次启动后在 WebUI 设置; 或 UCI/init 写入后自动迁移
  "update_interval": -1,
  "remote_management": false,
  "remote_management_key": ""
}
EOF
chmod 600 /etc/natfrpd/config.json

# 3) init 脚本 (procd)：推荐直接安装完整插件包 ../src/luci-app-natfrpd/
#    （自带 init 脚本、UCI 配置、LuCI 页面与菜单）。手工部署时从插件包复制:
install -m 0755 ../../src/luci-app-natfrpd/root/etc/init.d/natfrpd /etc/init.d/natfrpd
/etc/init.d/natfrpd enable
/etc/init.d/natfrpd start
```

首次访问 `http://<设备IP>:4102` → 设置管理密码（PBKDF2 存储，≥8 字符）→ 登录。

## 3. UCI 配置（选项与原 luci-app-natfrp 同名同语义，命名空间独立为 natfrpd）

```sh
uci set natfrpd.main.enabled='1'
uci set natfrpd.main.token='<你的访问密钥>'      # 启动后自动清除
uci set natfrpd.main.webui='1'
uci set natfrpd.main.webui_port='4102'
uci set natfrpd.main.webui_pass='<管理密码>'     # 启动后自动清除, 迁移为 PBKDF2
uci set natfrpd.main.remote_mgmt='1'
uci set natfrpd.main.remote_mgmt_pass='<E2E密码>' # 经 remote-kdf 派生后清除
uci commit natfrpd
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
