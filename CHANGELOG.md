# Changelog

包版本（`luci-app-natfrp`）与后端版本（`natfrpctl`）独立演进。
格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

## [Unreleased]

### Added

- `src/luci-app-natfrpd/`：独立变体的完整 OpenWrt 插件包（CI 同时产出
  `luci-app-natfrpd-*.apk`）。含 procd init（UCI `/etc/config/natfrpd` →
  config.json 渲染，凭据用后即焚与官方一致，`remote_mgmt_pass` 经
  `remote-kdf` 派生）、LuCI 服务页（状态轮询 / WebUI 一键入口 / 基础开关 /
  凭据字段）、只读状态白名单脚本 `natfrpd-status`、rpcd ACL、sysupgrade
  保留清单（`/etc/natfrpd/config.json` 与隧道清单）。默认端口 4102，
  与主包 `luci-app-natfrp` 二选一安装。
- `natfrpd/`：独立变体后端（Rust/Tokio + axum），内嵌白色毛玻璃 HTML5 WebUI
  （vanilla JS/CSS，编译期打包，零前端依赖）。REST + WebSocket 等价覆盖官方
  12 个 gRPC 方法；config.json 与官方格式兼容；WebUI 密码 PBKDF2-SHA256(600k)
  哈希存储（兼容旧明文密码，加载后自动迁移清零）；frpc 进程监督（respawn +
  指数退避）；`remote-kdf` / `-v` / `--help` CLI 兼容官方。
- CI：natfrpd 纳入 fmt/clippy/test 门禁与 musl 交叉编译，SDK 打包与
  冒烟检查（文件清单、ELF 架构核对）同时覆盖两个包，Release 同时发布双 APK。

### Changed

- `natfrpd/openwrt/` 精简为交叉编译与手工部署说明（init/UCI/Makefile 统一
  移交至 `src/luci-app-natfrpd/`，避免双份漂移）。

### Fixed

- 启动校验不再依赖 `stat`，兼容未预装该命令的精简镜像。

## [3.2.3] — 2026-12-18

包 `luci-app-natfrp 3.2.3-r1` · 后端 `natfrpctl 1.3.0`

### Fixed

- `set-token` 没有获取跨进程写锁（`set-pass`/`render`/`apply` 都拿了）：与开机 render
  并发时会丢更新，刚保存的访问密钥可能被旧配置写回覆盖。现与其它写路径共用同一把锁。
- `apply` 不再忽略 `init.d` 动作失败：start/reload/stop/enable/disable 任一失败时返回
  `ok:false` 与具体原因（此前只写日志，页面仍提示“配置已应用”）；状态体拆出 `status_json`
  以便复用。
- `set-pass remote` 在 `config.json` 保存失败时回滚已写入的 `remote_pass`，避免留下
  「新明文 + 旧派生密钥」的失配状态。
- init 脚本 `natfrpctl render >/dev/null` 把失败 JSON 一起吞掉，端口非法/隧道 ID 填错时
  日志只剩一句无信息的 “failed to generate config.json”；现把原因写进 syslog。
- 关闭 TLS 同时把端口改到 ≤1000 时，前端校验读的是 uci 里的旧 `webui_tls` 值会错误放行；
  改为读取表单当前开关状态。

### Changed

- WebUI 自签证书改用 ECDSA P-256（原 RSA 2048）：路由器上生成从数百毫秒~数秒降到毫秒级，
  缩短 `render` 全程持有的配置写锁时间，避免并发 `apply` 等锁 2 秒超时；证书体积更小。
- relay 工作线程改用固定 256 KiB 栈（原默认 2 MiB，32 并发 × 最多 3 线程虚占近 200 MiB）；
  请求头识别改为纯字节大小写无关扫描，不再整段 `utf8_lossy().to_lowercase()` 拷贝，也不会被
  body 里出现的 `upgrade: websocket` 字样误判。
- `set-token` / `set-pass` 清理旧版残留在 uci 的明文键前先用 `uci show` 快照判断是否存在，
  仅存在时才 `delete + commit`（干净状态下每次保存省 2~3 次 fork）；`inject.js` 的
  `sign`/`digest`/`importKey` 对未知算法显式 reject，不再静默按 SHA-256 算错。
- LuCI 轮询在标签页隐藏时暂停，切回立即刷新；`secrets` 读取失败区分无权限/配置损坏与
  瞬时失败，仅后者在后续轮询重试；`init.d` 不再每次重启都清空 `/tmp/luci-modulecache`，
  改为按前端文件指纹只在升级后首次启动清一次。
- `local_addresses` 在 `ip -o addr show` 不可用时退回不带 `-o` 的 `ip addr show`，兼容
  老 busybox 的 ip。
- 文档同步：README 版本号与测试数（64 组）、CHANGELOG 3.2.2 的用例数与错字修正。

### CI

- `actions/cache@v4 → v6`（Node 24 运行时，去掉最后一个 Node 20 action）。
- 发布说明不再硬编码 `aarch64_cortex-a53`，改为读取本次构建的 `OWRT_ARCH` / `TARGET_DIR`。
- `scripts/build.sh`、`scripts/deploy.sh` 补回可执行位（此前 Git 里是 100644，README 的
  `./scripts/build.sh` 克隆后直接 Permission denied）。
- 单元测试增至 48 例（新增 `parse_private_addrs` 覆盖单行与多行 `ip` 输出），
  `scripts/test-inject.js` 增至 64 例（新增非法算法拒绝用例）。

### Changed (CI / SDK)

- CI 的 SDK 下载改用 [FluxDown](https://github.com/zerx-lab/FluxDown) 分段下载器
  （`scripts/fetch-sdk.sh`），替代原先的 curl 单流方案。原因：SDK 实测 **270MB**，
  `downloads.openwrt.org` 偶发两种坏状态——HTTP/2 帧错误（`curl: (92)`，run #25）
  和「连接不断但速度掉到几十 KB/s」的坏链路（run #26/#27）；curl 单流 + 断点续传
  仍会在同一位置反复红。FluxDown 的多分段并发 + 慢段接管让单条连接卡死不拖死整包，
  Ubuntu runner 上实测 8 段拉满 270MB 可完整校验通过。
  - CLI 版本（`0.6.10`）与 SHA-256 钉死，下载器本身纳入供应链校验；
  - 外层保留三镜像轮流（官方 / 官方 CDN / USTC）、单镜像 600s 熔断、整步
    1200s 总预算、下完 `tar --zstd -t` 验完整再解包，绝不白烧 60 分钟；
  - 下载逻辑抽到 `scripts/fetch-sdk.sh`，CI 与本地跑同一份代码，并纳入
    `dash -n` 语法检查。
- CI 冒烟检查适配新 SDK 的 APK v3 格式：OpenWrt snapshots 换用 apk-tools 3.x
  （`apk mkpkg`），产物是带签名的二进制容器（魔数 `ADBd`），不再是 gzip 包着
  `data.tar.gz` 的老格式，旧的 `tar -xzO data.tar.gz` 会报 “not in gzip format”
  （run #29）。改用同一 SDK 自带的 `apk extract --allow-untrusted --destination`
  解包核对文件清单，并直接读包内 `natfrpctl` 的 ELF 机器码校验架构。
- CI 其余大文件下载（守护进程 ipk）仍加固：curl 统一加 `--http1.1 --retry-all-errors`
  避开 HTTP/2 协议错误不被 `--retry` 重试的问题。
- CI 获取守护进程二进制改为「CDN 优先、仓库存档兜底」：`vendor/blobs/` 内置解包后的
  `natfrp-service` / `natfrp-frpc`，CDN 拉取或解包失败时自动回退，并始终按
  `scripts/vendor-sha256.txt` 校验；存档损坏或与钉死值不符会直接失败。
- CI 增加 Cargo 依赖与构建缓存、同一 PR 的旧任务自动取消、任务超时保护，
  CDN 与 OpenWrt SDK 下载增加重试。

## [3.2.2] — 2026-12-09

包 `luci-app-natfrp 3.2.2-r1` · 后端 `natfrpctl 1.2.0`

### Added

- `natfrpctl set-pass <webui|remote> <口令> | --clear`：两个明口令改走专用子命令，
  和 `set-token` 同一套校验、同样不进 uci；清除远程管理时密钥与明文-file 一起抹掉。
- 页面新增「清除访问密钥」按钮（`set-token --clear` 以前只有后端实现，无调用入口）。
- 新增 `natfrpctl-web`：写会话的子命令白名单入口，不再把 `natfrpctl` 本体（含常驻的
  `relay`）直接授权给 rpcd。
- `uci` 新增可选 `webui_cert_name`：给自签证书固定一个域名 SAN，LAN 地址变动不再重签。
- `status.remote.pass_mismatch`：区分“密钥还在但明文口令丢了”这种失配状态，页面直接提示。
- 单元测试 47 例（原 15 例）：拒绝采样、指纹、SAN 集合比对、代理头改写、注入点、
  锁与临时文件等均有回归覆盖；`scripts/test-inject.js` 61 例保持。

### Changed

- **重载时机唯一化**：删掉 `procd_add_reload_trigger natfrp` 与两处
  `procd_set_param file /etc/config/natfrp`，一次保存不再触发 2～3 次 stop/start；
  `reload_service` 改为等旧实例真的退出再 start。命令行改配置现在需要
  `uci commit natfrp && natfrpctl apply`（README 已写）。
- `render_config()` 增加跨进程写锁（`/etc/natfrp/.lock`）与输入指纹短路：
  uci / config.json / 口令文件未变则整段跳过（含 openssl 与 kdf fork）。
- 临时文件改为带 pid 后缀（`config.json.tmp.<pid>`、`webui.crt.tmp.<pid>`），
  不再出现两个 `natfrpctl` 并发时“报失败但配置其实是好的”的假错误。
- relay：上游读写全程限时（响应头 20s / 空闲 30s / 总量 120s，WebSocket 空闲 600s）；
  非 HTML 响应改为流式转发，不再整段读进内存；HTML 上限 2MB，超限即截断回日得。
- relay：请求头解析全程走字节偏移，不再做有损 UTF-8 解码；头部超 64KB 回 431；
  子进程统一 `kill() + wait()` 不留僵尸。
- `inject()` 插入点：优先 `<head>` 后（不再误命中 `<header>`），无 `<head>` 时退到
  `<!DOCTYPE>` / `<html>` 后，不再插到 doctype 之前造成 quirks mode。
- JSON 解析：合并 UTF-16 代理对（不再把 emoji 重写成两个 U+FFFD）；顶层不是对象时
  按“配置损坏”处理，不再“保存成功但字段全丢”。
- 远程能力改为 fail-closed：`remote_management_allow_config/update` 无条件写入（缺省 false），
  `status` 默认值也从 true 改为 false；`postinst` / `deploy.sh` 会给旧配置补齐这两个键。
- `pid_of()` 改为扫 `/proc`（每 15s 一次的轮询不再 fork `pidof`）；`natfrp-service -V`
  失败也写负缓存，避免架构装错时每轮 fork 20MB 进程。
- 证书 SAN 判定改为按逗号切集合比对（`10.0.0.15` 不再冒充 `10.0.0.1`）；
  口令采样拆为纯函数；uci 快照一贯穿整个 `apply`（不再 fork 三次 `uci show`）。
- `/etc/natfrp` 创建时强制 `0700`（与 README 一致）；`init.d` 里 `mkdir -p -m 700`。
- `sh.rs`：syslog 级别改枚举（`err`/`error` 混用不再），`run()` 只在失败时回退 stderr；
  `uci show` 支持 list 取值；`is_executable()` / `set_mode()` 合并为单一实现。
- CI：顶层 `permissions: contents: read`，仅发布 job 拿到 `contents: write`；新增
  arch/blob/target 参数成套校验、`clippy -D warnings`、`dash -n` 脚本语法检查、
  ELF 机器码冒烟、APK 内容清单冒烟；LuCI 元数据 JSON 校验。
- `scripts/deploy.sh`：不再归档 `"."`（会改写设备根目录权限与属主），改为只归档
  `usr www etc lib` 并收尾 `chown/chmod`；新增 blob 部署、`/etc/natfrp` 0700、
  旧配置键迁移与“uci 是否残留明文”自检。

### Fixed

- **`webui_pass` / `remote_mgmt_pass` 明文写入 `/etc/config/natfrp`**：只读 LuCI 账号对整个
  `natfrp` 包有 `uci:get` 权限，可读到明文口令后进而登录 WebUI（root 级）。现在口令不进
  uci，且旧残留会被无条件抹掉并 `commit`（不再只在成功路径上删）。
- `sysupgrade` 保留配置刷机后会丢掉全部凭据（`/etc/natfrp/*` 与快照均不在保留清单）：
  新增 `/lib/upgrade/keep.d/luci-app-natfrp`，并把 `start_instance` 改为先 restore 再 render。
- 请求头含非法 UTF-8 时，`sanitize_request()` 用字符下标切字节数组，整段 POST body 被
  静默丢弃（上游一直等 body）。
- relay 读上游响应无超时 → 连接槽永久泄漏，满 32 条后管理页永远 503（procd 看进程还
  活着不会重启）。
- `depends` 未满足时 LuCI 会 `unset` 该选项：关掉 WebUI 再打开，监听端口/地址/口令被清空
  （涉及 `webui_tls`/`webui_port`/`webui_host`/`check_update`/`remote_allow_*`），现加 `retain`。
- 远程管理关掉再打开：明文口令文件被删但派生密钥保留，页面显示“未保存”而按钮仍是亮的。
- `apk del` 后进程仍在跑、`/etc/rc.d/S90natfrp` 悬空（无卸载钩子）：新增 `prerm`。
- “保存并应用”失败时同一个错误弹两处（`Map.save()` 的模态框 + 页面通知）；成功提示
  700ms 就被 reload 冲掉（现 1800ms）。
- 只读会话 `readSecrets()` 必然失败却仍按“等 700ms 重试一次”白跑 fork；现区分权限错误。
- `render` 失败时不再依赖“下一次成功 apply”才清掉明文（见 P1-1）。

### Removed

- 删掉 `is_executable()` / `set_mode()` 在 `main.rs` 与 `config.rs` 里的重复实现、
  无用常量 `BAK_PATH`、未使用的 `this.badgeEl` 字段、`build.sh` 里无效的宿主机 `strip`、
  `NATFRP_ARCH_MAP` 中永远不会命中的 mips/riscv/loong 条目、`main.rs` 里一份与实现
  相互矛盾的旧注释。

## [3.2.1] — 2026-11-24

### Added

- `natfrpctl` 1.1.0：新增 `set-token`、`restore` 子命令。
- WebUI 证书改由 `natfrpctl` 生成（带 SAN、825 天），路径写入 `config.json`。
- 配置快照 `/etc/natfrp-config.snapshot`（在 `/etc/natfrp` 之外），
  `postinst` 在配置丢失时自动 `restore`。
- `natfrpctl apply --restart`：只改 token 时也能强制重载。
- `natfrpctl status` 增加远程认证方式字段。

### Changed

- 访问密钥不再写入 uci，改由 `set-token` 直接写 `config.json`（0600）。
- 远程管理、远程改配置、远程触发更新默认关闭。
- relay：15 秒读写超时、32 连接上限（超出回 503）、请求 body 泵送、
  `openssl` 可执行位检查、WebSocket 退出时唤醒转发线程。
- init 脚本配置非法时不再返回失败（避免 procd 重启风暴）；启动时清 LuCI 缓存。
- 随机口令改用拒绝采样，消除模偏差。
- CI 增加 `cargo fmt --check`，预编译 Rust 组件并校验格式。

### Fixed

- 导入自签证书后浏览器仍报名称不匹配、iOS/macOS 直接拒绝（证书无 SAN、有效期 10 年）。
- 只修改访问密钥时服务不重载。
- IPv6 地址访问时「打开 WebUI」链接非法。
- `secrets` 失败时统一误报「需要写权限」，现区分配置损坏。
- `PKG_LICENSE` 只标注 MIT，未体现分发的 AGPL 二进制。
- relay 对大请求体只转发首块，可能截断。

## [3.2.0] — 2026-11-23

### Added

- 首个 Rust 后端 + 原生 LuCI JS 版本，移除对 Lua / `luci-compat` 的依赖。
- 单包 APK：守护进程、`frpc`、`natfrpctl`、页面、init 脚本。
- WebUI 默认 TLS；可关闭 TLS 改用明文 relay（含 WebCrypto 兼容层）。
- WebUI/远程管理口令自动生成；配置损坏保护与 `.bak` 恢复；
  只读账号专用 `natfrpctl-status` 入口。
- CI：Node 自测、Rust 交叉编译、官方二进制 sha256 校验、SDK 打包与 Releases 发布。

## [3.1.9] — 2026-11（官方基线）

- 守护进程 `natfrp-service 3.1.9`、`frpc 0.51.0-sakura-15.1`，取自官方 CDN。
