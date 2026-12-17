#!/usr/bin/env bash
# 把 Rust 工具链与链接器加入 PATH。用法：source scripts/env.sh
#
# 背景：本机没有系统 gcc / libc-dev，musl 静态链接改用 rustc 自带的 rust-lld，
# 非 musl（host）构建用 zig cc 作为 C 编译器（见 scripts/setup-toolchain.sh）。

set -u

if ! command -v rustc >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

# 1) zig cc 包装器（~/.local/bin/cc）与 rust-lld 所在目录
export PATH="$HOME/.local/bin:$(rustc --print sysroot 2>/dev/null)/lib/rustlib/x86_64-unknown-linux-gnu/bin:$PATH"
export PATH="$HOME/.cargo/bin:$PATH"

# 2) 无系统 gcc 时，让 cc-rs / linker 都走 zig cc
if [ -x "$HOME/.local/bin/cc" ]; then
  export CC="${CC:-cc}"
  export CXX="${CXX:-c++}"
fi
