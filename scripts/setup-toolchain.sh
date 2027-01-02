#!/usr/bin/env bash
# 一次性安装 Rust stable 工具链（含 cargo）与 musl 目标，并配置无 gcc 环境的链接器。
#
# 环境事实（本仓库的自测环境）：
#   - 系统没有 gcc / libc-dev，apt 镜像不可达；
#   - 因此：musl 静态构建用 rustc 自带 rust-lld；host 构建用 zig cc 充当 C 编译器。
#
# 用法：
#   scripts/setup-toolchain.sh          # 安装 rustup（若缺失）+ stable + musl target
#   scripts/setup-toolchain.sh --zig    # 额外准备 zig cc 包装器（无系统 gcc 时需要）
set -euo pipefail

need_zig=0
[ "${1:-}" = "--zig" ] && need_zig=1

# 1) rustup / cargo
if ! command -v cargo >/dev/null 2>&1; then
  if [ -f "$HOME/.cargo/env" ]; then
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
  else
    echo "== 安装 rustup（stable，minimal profile）=="
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
      sh -s -- -y --profile minimal --default-toolchain stable --component rustfmt
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
  fi
fi

rustc --version
cargo --version

# 2) musl 目标（静态单文件二进制，便于拷到任意机器）
rustup target add x86_64-unknown-linux-musl

# 3) 无系统 gcc 时的 C 编译器兜底：zig cc 包装器
if [ "$need_zig" = "1" ]; then
  if ! command -v zig >/dev/null 2>&1; then
    echo "== 安装 zig（仅本地开发需要；musl 发布构建不依赖它）=="
    python3 -m venv "$HOME/.local/zig-venv"
    "$HOME/.local/zig-venv/bin/pip" install --quiet ziglang
    ln -sf "$HOME/.local/zig-venv/bin/python" "$HOME/.local/bin/zig-python"
  fi
  mkdir -p "$HOME/.local/bin"
  ZIG_BIN="$(command -v zig || echo "$HOME/.local/zig-venv/lib/python3.13/site-packages/ziglang/zig")"
  cat >"$HOME/.local/bin/cc" <<EOF
#!/usr/bin/env bash
exec "$ZIG_BIN" cc "\$@"
EOF
  chmod +x "$HOME/.local/bin/cc"
  ln -sf cc "$HOME/.local/bin/c++"
fi

echo
echo "完成。后续每次开新 shell 执行："
echo "  source scripts/env.sh"
echo "  scripts/build.sh"
echo "  scripts/test.sh"
