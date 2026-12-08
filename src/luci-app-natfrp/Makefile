#
# luci-app-natfrp —— SakuraFrp 内网穿透（单包）
#
# 一个包里包含：守护进程二进制、Rust 后端 natfrpctl、LuCI 页面与运行脚本。
# 目标是 OpenWrt 25.12+（apk 包管理），默认针对 aarch64_cortex-a53 编译。
#
# 编译输入（由 CI / scripts/build.sh 生成，不入库）：
#   files/natfrpctl-$(ARCH)          官方 Rust 工具链交叉编译产物
#   files/blobs/<blob-arch>/*        守护进程与 frpc 预编译二进制
#
include $(TOPDIR)/rules.mk

PKG_NAME:=luci-app-natfrp
PKG_VERSION:=3.2.2
PKG_RELEASE:=1

PKG_LICENSE:=MIT AGPL-3.0-only
PKG_MAINTAINER:=LianXia233 <https://github.com/LianXia233>
PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_VERSION)

include $(INCLUDE_DIR)/package.mk

# 发布包使用的架构名。在 install 展开时求值：解析阶段 $(ARCH) 可能还没定义。
# 只保留 CI 与 vendor/blobs 真正覆盖得到的架构；mips/riscv/loong 以前列在表里
# 但既没有 blob 也被 DEPENDS 拦住，属于永远不会命中的死配置。
NATFRP_ARCH_MAP := aarch64:arm64 arm:armv7 x86_64:amd64 i386:386 i686:386

natfrp_blob_arch = $(firstword $(foreach e,$(NATFRP_ARCH_MAP),\
	$(if $(findstring $(word 1,$(subst :, ,$(e))),$(1)),$(word 2,$(subst :, ,$(e))))))

define Package/luci-app-natfrp
  SECTION:=net
  CATEGORY:=Network
  TITLE:=SakuraFrp launcher with LuCI page
  URL:=https://www.natfrp.com/
  # luci-base: 页面用到 form/fs/uci；openssl-util: 关闭 WebUI TLS 时明文入口靠 s_client 转发
  DEPENDS:=+luci-base +openssl-util @(aarch64||arm||x86_64||i386)
endef

define Package/luci-app-natfrp/description
 SakuraFrp 内网穿透：守护进程、Rust 状态后端与 LuCI 页面（状态展示、配置同步、
 WebUI 与远程管理入口、可选明文入口）。
endef

define Package/luci-app-natfrp/conffiles
/etc/config/natfrp
endef

# 预编译二进制与产物必须提前存在，否则等到 install 阶段才报错已经白跑一轮 SDK。
# 命名约定：
#   files/natfrpctl-$(ARCH)      Rust 交叉编译产物（按 OpenWrt 的 ARCH 命名）
#   files/blobs/<blob-arch>/…    守护进程与 frpc（按上游 CDN 的架构命名）
define Build/Prepare
	$(if $(call natfrp_blob_arch,$(ARCH)),,\
		$(error 未支持的架构 "$(ARCH)"，请在 files/blobs/ 下放置二进制（已支持: aarch64/arm/x86_64/i386）))
	[ -f ./files/natfrpctl-$(ARCH) ] \
		|| { echo "缺少 ./files/natfrpctl-$(ARCH)，先跑 scripts/build.sh 或 CI"; exit 1; }
	[ -f ./files/blobs/$(call natfrp_blob_arch,$(ARCH))/natfrp-service ] \
		|| { echo "缺少 $(call natfrp_blob_arch,$(ARCH)) 的 natfrp-service"; exit 1; }
	mkdir -p $(PKG_BUILD_DIR)
endef

# 首次安装 / del+add 升级后：
#   1. 配置可能被旧包的 pre-deinstall（rm -rf /etc/natfrp）删掉，先按快照恢复；
#   2. 清 LuCI 缓存并让 rpcd 重新加载 ACL，否则菜单与权限要等重启或重新登录。
define Package/luci-app-natfrp/postinst
#!/bin/sh
[ -n "$IPKG_INSTROOT" ] && exit 0
/usr/bin/natfrpctl restore >/dev/null 2>&1 || true
# 老配置里可能残留明文凭据（<=3.2.1 把 token/口令写进 uci）：补上默认键并抹掉明文
uci -q delete natfrp.main.token 2>/dev/null
uci -q delete natfrp.main.webui_pass 2>/dev/null
uci -q delete natfrp.main.remote_mgmt_pass 2>/dev/null
for k in remote_allow_config remote_allow_update; do
	[ -n "$(uci -q get natfrp.main.$$k)" ] || uci -q set natfrp.main.$$k=0
done
uci -q commit natfrp 2>/dev/null
# del+add 升级后服务处于停止状态；之前启用过就顺手拉起来（内部会先 restore 再 render）
[ -x /etc/rc.d/S90natfrp ] && /etc/init.d/natfrp start >/dev/null 2>&1 || true
rm -f /tmp/luci-indexcache.* 2>/dev/null
rm -rf /tmp/luci-modulecache 2>/dev/null
/etc/init.d/rpcd restart >/dev/null 2>&1 || true
exit 0
endef

# apk 没有卸载钩子？有的：pre-deinstall。不留钩子的话卸载后进程仍在跑、
# /etc/rc.d/S90natfrp 悬空（下次开机 boot 报错）。故意不清理 /etc/natfrp，
# 避免重装时凭据丢失。
define Package/luci-app-natfrp/prerm
#!/bin/sh
[ -n "$IPKG_INSTROOT" ] && exit 0
/etc/init.d/natfrp stop >/dev/null 2>&1 || true
/etc/init.d/natfrp disable >/dev/null 2>&1 || true
rm -f /etc/rc.d/S90natfrp /etc/rc.d/K10natfrp /tmp/natfrp-service.ok
exit 0
endef

define Build/Compile
endef

define Package/luci-app-natfrp/install
	# 守护进程与后端
	$(INSTALL_DIR) $(1)/usr/bin
	$(if $(call natfrp_blob_arch,$(ARCH)),,$(error 未支持的架构 "$(ARCH)"，请在 files/blobs/ 下放置二进制))
	$(INSTALL_BIN) ./files/blobs/$(call natfrp_blob_arch,$(ARCH))/natfrp-service $(1)/usr/bin/natfrp-service
	$(INSTALL_BIN) ./files/blobs/$(call natfrp_blob_arch,$(ARCH))/natfrp-frpc $(1)/usr/bin/natfrp-frpc
	$(INSTALL_BIN) ./files/natfrpctl-$(ARCH) $(1)/usr/bin/natfrpctl
	# 只读入口：只允许 status/version，供 read ACL 单独授权
	$(INSTALL_BIN) ./root/usr/bin/natfrpctl-status $(1)/usr/bin/natfrpctl-status
	# 写入口白名单：不让 relay 这种常驻子命令从 rpcd 可达
	$(INSTALL_BIN) ./root/usr/bin/natfrpctl-web $(1)/usr/bin/natfrpctl-web

	# LuCI 页面
	$(INSTALL_DIR) $(1)/www/luci-static/resources/view/natfrp
	$(INSTALL_DATA) ./htdocs/luci-static/resources/view/natfrp/main.js \
		$(1)/www/luci-static/resources/view/natfrp/main.js

	# 菜单与权限
	$(INSTALL_DIR) $(1)/usr/share/luci/menu.d
	$(INSTALL_DATA) ./root/usr/share/luci/menu.d/luci-app-natfrp.json \
		$(1)/usr/share/luci/menu.d/luci-app-natfrp.json

	$(INSTALL_DIR) $(1)/usr/share/rpcd/acl.d
	$(INSTALL_DATA) ./root/usr/share/rpcd/acl.d/luci-app-natfrp.json \
		$(1)/usr/share/rpcd/acl.d/luci-app-natfrp.json

	# sysupgrade 保留清单：凭据全在 /etc/natfrp 与仓外快照里，不列进来刷机就没了
	$(INSTALL_DIR) $(1)/lib/upgrade/keep.d
	$(INSTALL_DATA) ./root/lib/upgrade/keep.d/luci-app-natfrp \
		$(1)/lib/upgrade/keep.d/luci-app-natfrp

	# uci 配置与 procd 脚本
	$(INSTALL_DIR) $(1)/etc/config
	$(INSTALL_CONF) ./root/etc/config/natfrp $(1)/etc/config/natfrp

	$(INSTALL_DIR) $(1)/etc/init.d
	$(INSTALL_BIN) ./root/etc/init.d/natfrp $(1)/etc/init.d/natfrp
endef

$(eval $(call BuildPackage,luci-app-natfrp))
