#!/bin/sh
# 下载并解压最新 OpenWrt SDK，使用 FluxDown 分段并发下载器。
#
#   ./scripts/fetch-sdk.sh [target_dir] [dest_dir]
#
# 默认 target_dir=mediatek/filogic，dest_dir=/opt/sdk。
# 环境变量：
#   FLUXDOWN_BIN   指定已安装的 fluxdown（CI 缓存命中时用）
#   SDK_TIMEOUT    单镜像熔断秒数（默认 600）
#   SDK_BUDGET     整步总预算秒数（默认 1200）
#
# 依赖：curl、tar(--zstd)、sha256sum、timeout。
# FluxDown CLI 按需安装到 ${TMPDIR:-/tmp}/fluxdown-<版本>，并校验 SHA-256。
#
# 为什么不用 curl：SDK 约 270MB，downloads.openwrt.org 偶发 HTTP/2 帧错误
# (curl 92) 和「连接不断但速度掉到几十 KB/s」的坏链路。FluxDown 的分段并发 +
# 慢段接管让单条连接卡死不会拖死整个下载；外层仍保留 timeout 熔断、三镜像
# 轮流和完整性校验，绝不把 20 分钟预算白烧在一个坏连接上。

set -eu

# 完整性校验依赖 zstd。缺失时必须在下载 270MB 之前 fail fast：
# 否则 tar --zstd 会报「zstd: Cannot exec」，被当成镜像坏而反复重下三遍。
if ! command -v zstd >/dev/null 2>&1; then
	echo "缺少 zstd 命令，无法校验 SDK 完整性。请先安装：apt-get install -y zstd" >&2
	exit 1
fi

target=${1:-mediatek/filogic}
dest=${2:-/opt/sdk}

# CLI 版本与 SHA-256 钉死：下载器本身也属供应链，不能跟着上游漂移。
FD_VER=0.6.10
FD_SHA=30e81586a11c7030378f625c82f3a34dbd5b0142727cb885f09a5c2c9beddcac
FD_DIR=${TMPDIR:-/tmp}/fluxdown-${FD_VER}
FD_BIN=${FLUXDOWN_BIN:-$FD_DIR/fluxdown}
FD_TGZ=FluxDown-CLI-${FD_VER}-linux-x64.tar.gz

install_fluxdown() {
	if [ -x "$FD_BIN" ]; then
		return 0
	fi
	mkdir -p "$FD_DIR"
	tgz=${TMPDIR:-/tmp}/$FD_TGZ
	curl -fsSL --retry 5 --retry-delay 5 --retry-all-errors \
		--connect-timeout 15 --max-time 180 \
		-o "$tgz" \
		"https://github.com/zerx-lab/FluxDown/releases/download/v${FD_VER}/${FD_TGZ}"
	got=$(sha256sum "$tgz" | awk '{print $1}')
	if [ "$got" != "$FD_SHA" ]; then
		echo "FluxDown CLI 校验失败：期望 $FD_SHA，实际 $got" >&2
		return 1
	fi
	tar -xzf "$tgz" -C "$FD_DIR" --strip-components=1
	chmod 755 "$FD_BIN"
}

install_fluxdown
"$FD_BIN" --version

sub="snapshots/targets/${target}/"
mirrors="
https://downloads.openwrt.org/$sub
https://downloads.cdn.openwrt.org/$sub
https://mirrors.ustc.edu.cn/openwrt/$sub
"

# 列目录拿 SDK 文件名：三镜像轮流，任一拿到即可。
sdk=
for base in $mirrors; do
	sdk=$(curl -fsSL --http1.1 --retry 3 --retry-all-errors \
		--connect-timeout 15 --max-time 60 "$base" \
		| grep -oE 'openwrt-sdk-[^"]+Linux-x86_64\.tar\.zst' | head -1) || true
	if [ -n "$sdk" ]; then
		echo "候选：$base$sdk" >&2
		break
	fi
	echo "跳过 $base（列表里没找到 SDK）" >&2
done
if [ -z "$sdk" ]; then
	echo "所有镜像都列不到 SDK" >&2
	exit 1
fi

budget=${SDK_BUDGET:-1200}
cap=${SDK_TIMEOUT:-600}
deadline=$(( $(date +%s) + budget ))
work=${TMPDIR:-/tmp}/openwrt-sdk-fetch
mkdir -p "$dest"

for base in $mirrors; do
	left=$(( deadline - $(date +%s) ))
	if [ "$left" -le 30 ]; then
		echo "超过 ${budget}s 总预算" >&2
		break
	fi
	limit=$cap
	if [ "$left" -lt "$limit" ]; then
		limit=$left
	fi
	rm -rf "$work"
	mkdir -p "$work/dl" "$work/data"
	echo "下载：$base$sdk（单镜像熔断 ${limit}s）" >&2
	rc=0
	# --local 内嵌引擎，阻塞到完成/失败；-s 8 分段并发抗卡死。
	# 外层 timeout 是最后兜底：FluxDown 的慢段接管扛得住单连接劣化，
	# 但整条链路都坏时得能换镜像，不能把预算耗在一个镜像上。
	FLUXDOWN_DATA_DIR="$work/data" \
		timeout "$limit" "$FD_BIN" add --local \
		-d "$work/dl" -o sdk.tar.zst -s 8 "$base$sdk" || rc=$?
	echo "  rc=$rc" >&2
	f="$work/dl/sdk.tar.zst"
	if [ -f "$f" ] && tar --zstd -tf "$f" >/dev/null 2>&1; then
		echo "SDK 完整可用（$(stat -c %s "$f") 字节，来源 $base）" >&2
		tar --zstd -xf "$f" -C "$dest" --strip-components=1
		stat -c %s "$f"
		exit 0
	fi
done

echo "所有镜像都没能拿到完整可用的 SDK" >&2
exit 1
