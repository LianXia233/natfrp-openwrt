#!/bin/sh
# 把仓库里的文件直接铺到设备（不打包，适合开发调试）
#
#   HOST=root@192.168.1.1 ./scripts/deploy.sh
#
# 认证方式二选一：
#   - SSH 密钥（推荐，直接 ssh 即可）
#   - SSH_ASKPASS 脚本（export SSH_ASKPASS=/path/to/askpass）
#
# 需要先跑过 ./scripts/build.sh 生成 src/luci-app-natfrp/files/natfrpctl-<arch>。
set -eu

HOST=${HOST:-root@192.168.1.1}
ARCH=${ARCH:-aarch64}
BLOB_ARCH=${BLOB_ARCH:-arm64}
root=$(cd "$(dirname "$0")/.." && pwd)
S="$root/src/luci-app-natfrp"
BIN="$S/files/natfrpctl-$ARCH"
BLOBDIR="$S/files/blobs/$BLOB_ARCH"

[ -f "$BIN" ] || { echo "缺少 $BIN，先运行 ./scripts/build.sh" >&2; exit 1; }
[ -f "$BLOBDIR/natfrp-service" ] || [ "$SKIP_BLOBS" = "1" ] || {
	echo "缺少 $BLOBDIR/natfrp-service（设备上已有可加 SKIP_BLOBS=1）" >&2; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/usr/bin" \
         "$stage/usr/share/luci/menu.d" \
         "$stage/usr/share/rpcd/acl.d" \
         "$stage/lib/upgrade/keep.d" \
         "$stage/www/luci-static/resources/view/natfrp" \
         "$stage/etc/config" "$stage/etc/init.d"

cp "$BIN"                                                  "$stage/usr/bin/natfrpctl"
cp "$S/root/usr/bin/natfrpctl-status"                      "$stage/usr/bin/natfrpctl-status"
cp "$S/root/usr/bin/natfrpctl-web"                         "$stage/usr/bin/natfrpctl-web"
cp "$S/root/usr/share/luci/menu.d/luci-app-natfrp.json"    "$stage/usr/share/luci/menu.d/"
cp "$S/root/usr/share/rpcd/acl.d/luci-app-natfrp.json"     "$stage/usr/share/rpcd/acl.d/"
cp "$S/root/lib/upgrade/keep.d/luci-app-natfrp"            "$stage/lib/upgrade/keep.d/"
cp "$S/htdocs/luci-static/resources/view/natfrp/main.js"   "$stage/www/luci-static/resources/view/natfrp/"
cp "$S/root/etc/config/natfrp"                             "$stage/etc/config/natfrp.default"
cp "$S/root/etc/init.d/natfrp"                             "$stage/etc/init.d/natfrp"

if [ "$SKIP_BLOBS" != "1" ]; then
	mkdir -p "$stage/usr/bin"
	cp "$BLOBDIR/natfrp-service" "$BLOBDIR/natfrp-frpc" "$stage/usr/bin/"
fi

# 注意 `-C "$stage" usr www etc lib`：**不要**归档 "."。
# mktemp -d 出来的目录是 0700/开发者 uid，归档 "." 会把这条条目一起写进流里，
# 远端 `tar -x -C /` 会照着它去 chmod/chown 根目录（/ 变 0700、属主变普通用户），
# 服务起不来，基本等于自砖。
tar -cf - -C "$stage" usr www etc lib | \
ssh -o StrictHostKeyChecking=accept-new "$HOST" '
	set -e
	tar -xf - -C /

	# tar 会保留归档里的属主/权限，把被覆盖到的系统目录收回 root
	chown root:root /usr /www /etc /lib 2>/dev/null || true
	chmod 755 /usr /www /etc /lib /etc/config /etc/init.d /usr/bin 2>/dev/null || true
	chown -R root:root /usr/share/luci /usr/share/rpcd /lib/upgrade \
		/www/luci-static/resources/view/natfrp /usr/bin

	# 若从旧版 Lua 前端迁移，顺手清掉遗留文件
	rm -f /usr/lib/lua/luci/controller/natfrp.lua \
	      /usr/lib/lua/luci/model/cbi/natfrp.lua
	rm -rf /usr/lib/lua/luci/view/natfrp

	chmod 755 /usr/bin/natfrpctl /usr/bin/natfrpctl-status /usr/bin/natfrpctl-web \
		/etc/init.d/natfrp
	chmod 644 /usr/share/luci/menu.d/luci-app-natfrp.json \
		/usr/share/rpcd/acl.d/luci-app-natfrp.json \
		/lib/upgrade/keep.d/luci-app-natfrp
	[ -f /usr/bin/natfrp-service ] && chmod 755 /usr/bin/natfrp-service /usr/bin/natfrp-frpc

	# 凭据目录：token、口令、私钥都在这里
	mkdir -p -m 700 /etc/natfrp
	chmod 700 /etc/natfrp

	# 配置文件只在缺失时创建，不覆盖已有设置
	if [ -f /etc/config/natfrp ]; then
		rm -f /etc/config/natfrp.default
		# 老文件不会自动获得新增键，而缺键会让远程能力回落到守护进程默认（fail-open）：
		# 这里显式补齐并抹掉旧版残留的明文凭据，与包 postinst 保持一致
		uci -q delete natfrp.main.token 2>/dev/null || true
		uci -q delete natfrp.main.webui_pass 2>/dev/null || true
		uci -q delete natfrp.main.remote_mgmt_pass 2>/dev/null || true
		for k in remote_allow_config remote_allow_update; do
			[ -n "$(uci -q get natfrp.main.$k)" ] || uci -q set natfrp.main.$k=0
		done
		uci -q commit natfrp 2>/dev/null || true
	else
		mv /etc/config/natfrp.default /etc/config/natfrp
		chmod 600 /etc/config/natfrp
	fi

	# ACL 里写入口从 natfrpctl 换成了 natfrpctl-web，必须让 rpcd 重读
	rm -f /tmp/luci-indexcache.* /tmp/natfrp-service.ok
	rm -rf /tmp/luci-modulecache
	/etc/init.d/rpcd restart 2>/dev/null || true
	/usr/bin/natfrpctl restore >/dev/null 2>&1 || true
	/etc/init.d/natfrp restart >/dev/null 2>&1 || true

	sleep 2
	echo "部署完成：服务 > SakuraFrp 内网穿透"
	/usr/bin/natfrpctl status
	echo "uci 里是否还有明文凭据（应为空）:"
	uci -q show natfrp | grep -E "token|pass" || echo "  (无)"
'
