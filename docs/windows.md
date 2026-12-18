# Windows 落地指南（dsh / DeepSeek Harness）

> 适用：Windows 10/11 x64，原生 dsh（Node ≥ 24.9）。
> 若 dsh 跑在 WSL 里，请用 Linux 版二进制，插件目录也留在 WSL（见文末）。

## 1. 放二进制

推荐目录（任选，只要在 `PATH` 里）：

```powershell
mkdir "$env:LOCALAPPDATA\tokenless\bin" -Force
copy tokenless.exe "$env:LOCALAPPDATA\tokenless\bin\"
[Environment]::SetEnvironmentVariable(
  "Path", "$env:LOCALAPPDATA\tokenless\bin;" + $env:Path, "User")
```

验证（新开一个 PowerShell）：

```powershell
tokenless.exe version     # tokenless 0.1.0
tokenless.exe selftest    # 39 项；原生 Windows 应 39/39
```

数据目录（可用 `TOKENLESS_HOME` 覆盖）：

| 内容 | 默认路径 |
|---|---|
| stash / stats / 插件 | `%LOCALAPPDATA%\tokenless`（`stash\`、`stats.jsonl`、`adapters\dsh`） |
| 配置 | `%USERPROFILE%\.config\tokenless\config.toml`（或 `TOKENLESS_CONFIG`） |
| dsh MCP 兜底 | `%USERPROFILE%\.dsh\mcp.json` |

Windows 没有 `0600` 权限位，stash/stats 的 `set_permissions` 仅 Unix 生效；敏感字段脱敏逻辑与平台无关。
慢速环境（CI / 模拟器 / 低配机）可临时放宽硬超时：`set TOKENLESS_TIMEOUT_MS=200`；默认仍是 50ms。

## 2. 安装 dsh 插件（主路径）

```powershell
tokenless.exe install --host dsh --dry-run
tokenless.exe install --host dsh `
  --binary "$env:LOCALAPPDATA\tokenless\bin\tokenless.exe" `
  --upstream "npx -y @modelcontextprotocol/server-filesystem C:\repo"
```

`install --host dsh` 的实际行为：

1. 把 Cordis 插件（`index.js` / `package.json` 等）解压到
   `%LOCALAPPDATA%\tokenless\adapters\dsh`；
2. 打印后续命令（不会自动执行 dsh）：
   `dsh plugin --profile default add link:<上面那个目录>`；
3. 若给了 `--upstream`，再写 `%USERPROFILE%\.dsh\mcp.json`：
   `mcpServers.tokenless = { command: <--binary 或 "tokenless">, args: ["mcp","--",<upstream 拆分后的参数>] }`；
   未给 `--upstream` 时只装插件，并在输出里提示没有兜底。

常用参数：`--dry-run`（只看要写什么）、`--json`（机器可读）、`--profile <名>`（默认 `default`）、
`--binary <绝对路径>`（写进 MCP 配置与提示）、`--mcp-config-path <文件>`、`--config-path <文件>`。

注册插件（PowerShell 注意引号）：

```powershell
dsh plugin --profile default add link:"$env:LOCALAPPDATA\tokenless\adapters\dsh"
dsh --profile default
```

卸载：`dsh plugin --profile default remove @tokenless/dsh`。

## 3. TOKENLESS_BIN

插件默认在 `PATH` 里找 `tokenless`（Node 会按 `PATHEXT` 命中 `tokenless.exe`）。
二进制不在 `PATH` 时，在**启动 dsh 的同一个环境**里设绝对路径：

```powershell
[Environment]::SetEnvironmentVariable(
  "TOKENLESS_BIN", "$env:LOCALAPPDATA\tokenless\bin\tokenless.exe", "User")
# 当前窗口立即生效：
$env:TOKENLESS_BIN = "$env:LOCALAPPDATA\tokenless\bin\tokenless.exe"
dsh --profile default
```

路径写错不会中断 dsh：插件静默 `accept` 原始结果（不压缩，但 MCP 兜底仍可用）。

## 4. 验证 tools/post-execute 真的生效

```powershell
# 1) 让 dsh 跑一次会产生大输出的工具（pytest / 构建 / rg）
dsh --profile default
> 帮我跑 pytest -q

# 2) 看统计（count 增长、replaced > 0 即生效）
tokenless.exe stats summary --json

# 3) 看当次输出：替换生效时首行/尾部会有 [tokenless: ...] 标记
```

判定：`replaced > 0` 且 `latency` 正常（原生 Windows 应远低于 50ms）；若 `passed` 增长而
`replaced` 一直是 0，优先检查 `TOKENLESS_BIN` 与插件是否被 dsh 加载（`dsh plugin list`）。

## 5. MCP 兜底 `%USERPROFILE%\.dsh\mcp.json`

`install --upstream` 会写成下面这样（也可手写）：

```json
{
  "mcpServers": {
    "tokenless": {
      "command": "C:\\Users\\<你>\\AppData\\Local\\tokenless\\bin\\tokenless.exe",
      "args": [
        "mcp",
        "--",
        "npx", "-y", "@modelcontextprotocol/server-filesystem", "C:\\repo"
      ]
    }
  }
}
```

要点：

* Windows 上 `npx` 实际是 `npx.cmd`；`tokenless mcp` 会检测 PATH，必要时用 `cmd /C` 包一层，
  无需手写 `cmd /C`。
* 跨 framing 仍可用 `args` 追加 `--upstream-framing auto|ndjson|content-length`（放在 `mcp` 之后、
  `--` 之前）。
* 兜底生效后，模型可用 `tokenless_retrieve` 工具按 id 取回原文。

## 6. 从源码构建（可选）

```powershell
# 推荐 MSVC 工具链（安装 VS Build Tools + Rust MSVC target）
cargo build --release
# 产物：target\release\tokenless.exe

# 或与发布包一致的 GNU 交叉构建（Linux 上）：
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
```

发布用 `x86_64-pc-windows-gnu` 构建只依赖系统 DLL（KERNEL32 / msvcrt / ntdll 等），
不需要额外安装 MinGW 运行库。

## 7. WSL 场景

dsh 跑在 WSL 里时，插件与二进制都必须放在 WSL 内（Windows 的 `%LOCALAPPDATA%` 插件目录对 WSL 里的 dsh 不可见）：

```bash
# WSL 内
cargo build --release            # 或使用发布的 Linux 二进制
tokenless install --host dsh --upstream "npx -y <server>"
dsh plugin --profile default add link:$HOME/.local/share/tokenless/adapters/dsh
export TOKENLESS_BIN="$HOME/bin/tokenless"
```

不要混用：Windows 版 `tokenless.exe` 不能被 WSL 里的 dsh 直接调用（反之亦然）。

## 8. 已知限制

* 官方只在 Linux 上跑过全量回归；Windows 侧用 Wine 验证了 `version` 与 38/39 项 selftest
  （唯一失败是 1MB 整链延迟预算，Wine 模拟下 ~165ms，原生 Windows 不受影响）。
* dsh 仍是 developer preview，升级 dsh 后先跑 `tokenless.exe selftest`。
* 1MB 边缘整链 p99 约 31ms（原生 Linux）；5MB 以上输入中段不保留，输出明确 `NOT recoverable`。
