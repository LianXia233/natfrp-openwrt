#!/bin/sh
# 本地交叉编译 natfrpctl（Linux / WSL；用官方 Rust 工具链）
#
#   ./scripts/build.sh              # 默认 aarch64
#   ARCH=x86_64 ./scripts/build.sh
#   ARCH=arm ./scripts/build.sh
#   CHECK=1 ./scripts/build.sh      # 只做 fmt/clippy/test，不出包
#
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
crate="$root/rust"
out="$root/src/luci-app-natfrp/files"
arch=${ARCH:-aarch64}

case "$arch" in
	aarch64) target=aarch64-unknown-linux-musl ;;
	x86_64)  target=x86_64-unknown-linux-musl ;;
	arm)     target=armv7-unknown-linux-musleabihf ;;
	i386)    target=i686-unknown-linux-musl ;;
	*) echo "不支持的架构: $arch（可选 aarch64 / x86_64 / arm / i386）" >&2; exit 1 ;;
esac

cd "$crate"

# 静态检查放在编译前面：CI 与本地走同一套判定，免得两边规则漂移
if [ "${CHECK:-0}" = "1" ]; then
	cargo fmt --all -- --check
	cargo clippy --all-targets --locked -- -D warnings
	cargo test --locked
	echo "检查通过"
	exit 0
fi

rustup target add "$target" >/dev/null 2>&1 || true

# link-self-contained + rust-lld：不依赖宿主机的 clang/gcc 与 musl 头文件
RUSTFLAGS="-C link-self-contained=yes -C linker=rust-lld" \
	cargo build --release --locked --target "$target"

mkdir -p "$out"
src="target/$target/release/natfrpctl"
# Cargo.toml 里 [profile.release] strip = true 已经生效，
# 这里不再用宿主机 strip 去碰交叉产物（宿主机 strip 认不了 ARM ELF，只是白跑）
cp "$src" "$out/natfrpctl-$arch"
chmod 755 "$out/natfrpctl-$arch"

echo "已生成: $out/natfrpctl-$arch"
ls -l "$out/natfrpctl-$arch"
file "$out/natfrpctl-$arch" 2>/dev/null || true
