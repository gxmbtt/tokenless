#!/usr/bin/env bash
# 构建 tokenless：默认产出 x86_64-unknown-linux-musl 静态单文件二进制。
#
# 用法：
#   scripts/build.sh            # release + musl（推荐，产物可直接拷走）
#   scripts/build.sh --host     # 本机目标（开发调试更快）
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck disable=SC1091
. scripts/env.sh

TARGET=x86_64-unknown-linux-musl
if [ "${1:-}" = "--host" ]; then
  cargo build --release -p tokenless-cli
  cp target/release/tokenless ./tokenless
else
  cargo build --release -p tokenless-cli --target "$TARGET"
  cp "target/$TARGET/release/tokenless" ./tokenless
fi
ls -lh ./tokenless
