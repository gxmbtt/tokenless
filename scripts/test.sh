#!/usr/bin/env bash
# 跑单元/集成测试 + 二进制端到端自测。
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck disable=SC1091
. scripts/env.sh

cargo test --workspace --release
scripts/build.sh

echo
echo "== tokenless selftest =="
TOKENLESS_HOME="$(mktemp -d)" ./tokenless selftest --verbose
