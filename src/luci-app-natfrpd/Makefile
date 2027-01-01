#
# luci-app-natfrpd —— SakuraFrp 启动器 Rust 变体（单包）
#
# natfrpd 是官方 natfrp-service 的 Rust/Tokio 重写版：config.json 格式兼容官方，
# 内嵌白色毛玻璃 WebUI（编译期打包，零前端依赖），数据面复用官方 natfrp-frpc。
#
# 与 luci-app-natfrp 的关系：**二选一安装**。两者都监听 WebUI 端口并管理 frpc
# 子进程；本包默认端口 4102（官方包用 4101），UCI 命名空间 /etc/config/natfrpd、
# 工作目录 /etc/natfrpd，互不干扰，但不要同时启用。
#
# 编译输入（由 CI / scripts/build.sh 生成，不入库）：
#   files/natfrpd-$(ARCH)            Rust 交叉编译产物（按 OpenWrt 的 ARCH 命名）
#   files/blobs/<blob-arch>/natfrp-frpc   官方数据面二进制（按上游 CDN 的架构命名）
#
include $(TOPDIR)/rules.mk

PKG_NAME:=luci-app-natfrpd
PKG_VERSION:=1.0.0
PKG_RELEASE:=1

PKG_LICENSE:=MIT AGPL-3.0-only
PKG_MAINTAINER:=LianXia233 <https://github.com/LianXia233>
PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_VERSION)

include $(INCLUDE_DIR)/package.mk

# 与 luci-app-natfrp 同一套映射：OpenWrt ARCH -> 上游 CDN 的架构名
NATFRP_ARCH_MAP := aarch64:arm64 arm:armv7 x86_64:amd64 i386:386 i686:386

natfrp_blob_arch = $(firstword $(foreach e,$(NATFRP_ARCH_MAP),\
	$(if $(findstring $(word 1,$(subst :, ,$(e))),$(1)),$(word 2,$(subst :, ,$(e))))))

define Package/luci-app-natfrpd
  SECTION:=net
  CATEGORY:=Network
  TITLE:=SakuraFrp launcher (Rust variant) with LuCI page
  URL:=https://www.natfrp.com/
  # natfrpd 是静态 musl 二进制；LuCI 页面用到 form/fs/uci。
  # 与 luci-app-natfrp 二选一安装：两者都管理 frpc 子进程并占用 WebUI 端口。
  DEPENDS:=+luci-base @(aarch64||arm||x86_64||i386)
endef

define Package/luci-app-natfrpd/description
 SakuraFrp 内网穿透（Rust 变体）：natfrpd 后端 + 内嵌 WebUI + LuCI 服务页。
 config.json 与官方 natfrp-service 兼容；数据面复用官方 natfrp-frpc。
endef

define Package/luci-app-natfrpd/conffiles
/etc/config/natfrpd
endef

define Build/Prepare
	$(if $(call natfrp_blob_arch,$(ARCH)),,\
		$(error 未支持的架构 "$(ARCH)"，请在 files/blobs/ 下放置 natfrp-frpc（已支持: aarch64/arm/x86_64/i386）))
	[ -f ./files/natfrpd-$(ARCH) ] \
		|| { echo "缺少 ./files/natfrpd-$(ARCH)，先跑 scripts/build.sh 或 CI"; exit 1; }
	[ -f ./files/blobs/$(call natfrp_blob_arch,$(ARCH))/natfrp-frpc ] \
		|| { echo "缺少 $(call natfrp_blob_arch,$(ARCH)) 的 natfrp-frpc"; exit 1; }
	mkdir -p $(PKG_BUILD_DIR)
endef

# 首次安装 / del+add 升级后：清 LuCI 缓存并让 rpcd 重新加载 ACL，
# 否则菜单与权限要等重启或重新登录。/etc/natfrpd 不在包文件清单里，
# apk 升级不会碰它，无需快照恢复逻辑（凭据与隧道清单都在那）。
define Package/luci-app-natfrpd/postinst
#!/bin/sh
[ -n "$IPKG_INSTROOT" ] && exit 0
rm -f /tmp/luci-indexcache.* 2>/dev/null
rm -rf /tmp/luci-modulecache 2>/dev/null
/etc/init.d/rpcd restart >/dev/null 2>&1 || true
exit 0
endef

# 停服务并摘掉自启；故意不清理 /etc/natfrpd，避免重装时凭据与隧道清单丢失。
define Package/luci-app-natfrpd/prerm
#!/bin/sh
[ -n "$IPKG_INSTROOT" ] && exit 0
/etc/init.d/natfrpd stop >/dev/null 2>&1 || true
/etc/init.d/natfrpd disable >/dev/null 2>&1 || true
rm -f /etc/rc.d/S90natfrpd /etc/rc.d/K10natfrpd
exit 0
endef

define Build/Compile
endef

define Package/luci-app-natfrpd/install
	# Rust 后端与官方数据面
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) ./files/natfrpd-$(ARCH) $(1)/usr/bin/natfrpd
	$(INSTALL_BIN) ./files/blobs/$(call natfrp_blob_arch,$(ARCH))/natfrp-frpc $(1)/usr/bin/natfrp-frpc
	# 只读状态入口：不含任何凭据，供 read ACL 单独授权轮询
	$(INSTALL_BIN) ./root/usr/bin/natfrpd-status $(1)/usr/bin/natfrpd-status

	# LuCI 页面
	$(INSTALL_DIR) $(1)/www/luci-static/resources/view/natfrpd
	$(INSTALL_DATA) ./htdocs/luci-static/resources/view/natfrpd/main.js \
		$(1)/www/luci-static/resources/view/natfrpd/main.js

	# 菜单与权限
	$(INSTALL_DIR) $(1)/usr/share/luci/menu.d
	$(INSTALL_DATA) ./root/usr/share/luci/menu.d/luci-app-natfrpd.json \
		$(1)/usr/share/luci/menu.d/luci-app-natfrpd.json

	$(INSTALL_DIR) $(1)/usr/share/rpcd/acl.d
	$(INSTALL_DATA) ./root/usr/share/rpcd/acl.d/luci-app-natfrpd.json \
		$(1)/usr/share/rpcd/acl.d/luci-app-natfrpd.json

	# sysupgrade 保留清单：凭据与隧道清单都在 /etc/natfrpd，不列进来刷机就没了
	$(INSTALL_DIR) $(1)/lib/upgrade/keep.d
	$(INSTALL_DATA) ./root/lib/upgrade/keep.d/luci-app-natfrpd \
		$(1)/lib/upgrade/keep.d/luci-app-natfrpd

	# uci 配置与 procd 脚本
	$(INSTALL_DIR) $(1)/etc/config
	$(INSTALL_CONF) ./root/etc/config/natfrpd $(1)/etc/config/natfrpd

	$(INSTALL_DIR) $(1)/etc/init.d
	$(INSTALL_BIN) ./root/etc/init.d/natfrpd $(1)/etc/init.d/natfrpd
endef

$(eval $(call BuildPackage,luci-app-natfrpd))
