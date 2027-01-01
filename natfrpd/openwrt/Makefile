# natfrpd — OpenWrt 软件包定义
# 用法: 放入 OpenWrt buildroot 的 package/natfrpd/ 目录, make menuconfig 启用
#
# 数据面 natfrp-frpc 二进制由 luci-app-natfrp 或手动安装至 /usr/bin/natfrp-frpc,
# 或单独打包 (见 openwrt/README.md)

include $(TOPDIR)/rules.mk

PKG_NAME:=natfrpd
PKG_VERSION:=1.0.0
PKG_RELEASE:=1
PKG_LICENSE:=AGPL-3.0-only
PKG_MAINTAINER:=LX233

include $(INCLUDE_DIR)/package.mk

define Package/natfrpd
  SECTION:=net
  CATEGORY:=Network
  TITLE:=SakuraFrp launcher service (Rust rewrite)
  DEPENDS:=+libc
  # aarch64 交叉编译: RUST_TARGET=aarch64-unknown-linux-musl
endef

define Package/natfrpd/description
  SakuraFrp 启动器服务的 Rust/Tokio 重写版。
  兼容原 luci-app-natfrp 的 UCI 配置与 config.json 格式,
  内嵌白色毛玻璃 WebUI, 数据面复用官方 natfrp-frpc。
endef

define Build/Compile
	$(call GoBinHost?,,)cd $(PKG_BUILD_DIR) && \
	RUSTFLAGS="" CARGO_TARGET_$(RUST_TARGET_UC)_LINKER=$(TARGET_CROSS)gcc \
	cargo build --release --target $(RUST_TARGET) --offline
endef

define Package/natfrpd/install
	$(INSTALL_DIR) $(1)/usr/bin $(1)/etc/init.d $(1)/etc/config
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/target/$(RUST_TARGET)/release/natfrpd $(1)/usr/bin/natfrpd
	$(INSTALL_BIN) ./files/natfrpd.init $(1)/etc/init.d/natfrpd
	$(INSTALL_CONF) ./files/natfrpd.config $(1)/etc/config/natfrpd
endef

$(eval $(call BuildPackage,natfrpd))
