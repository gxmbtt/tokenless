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
| 桌面端 profile | `%DSH_HOME%\profiles\desktop`（`DSH_HOME` 默认 `%USERPROFILE%\.dsh`） |

Windows 没有 `0600` 权限位，stash/stats 的 `set_permissions` 仅 Unix 生效；敏感字段脱敏逻辑与平台无关。
慢速环境（CI / 模拟器 / 低配机）可临时放宽硬超时：`set TOKENLESS_TIMEOUT_MS=200`；默认仍是 50ms。

## 2. 桌面端接入（原生插件，主路径）

先确认扩展方式（**不要套用 CLI 步骤**）：

| 方式 | 桌面端是否可用 | 能否改写内置 shell/read 的输出 |
|---|---|---|
| 原生 Cordis 插件（`tools/post-execute` waterfall） | ✅ 插件 → 添加插件 / `dsh plugin --profile desktop` | ✅ 可返回 `{kind:'accept', content}` 替换展示内容 |
| hooks 配置 | ❌ 非内置；第三方 `dsh-plugin-hooks` 的 post-tool 只记录退出码，**不能改工具结果** | ❌ |
| 仅 MCP servers | ✅ 设置/MCP 或 profile 的 `cordis.patch.yml` | ❌ 只覆盖 MCP 工具结果 |

所以 tokenless 在桌面端必须走**原生插件**。桌面端固定使用 `desktop` profile，
配置在 `%USERPROFILE%\.dsh\profiles\desktop\cordis.patch.yml`。

**① 解压插件**

```powershell
tokenless.exe install --host dsh --dry-run
tokenless.exe install --host dsh --binary "$env:LOCALAPPDATA\tokenless\bin\tokenless.exe"
```

插件目录：`%LOCALAPPDATA%\tokenless\adapters\dsh`（`install` 不会自动改桌面端配置）。

**② 在桌面端安装**

- 图形界面：左侧「插件」→ 右上角「添加插件」→ 粘贴本地目录
  `%LOCALAPPDATA%\tokenless\adapters\dsh` → 安装 → 选「立即启用」→ 完全退出并重启桌面端。
- 命令行（用桌面端自带的 dsh CLI，而不是另装的）：
  ```powershell
  & "$env:LOCALAPPDATA\Programs\DSH\resources\runtime\cli\bin\dsh.cmd" `
      plugin --profile desktop add link:"$env:LOCALAPPDATA\tokenless\adapters\dsh"
  ```
  实际路径以安装目录为准（`dsh.cmd` 在 `resources\runtime\cli\bin\` 下）。

若「插件」列表里出现但未加载，检查 `profiles\desktop\cordis.patch.yml` 是否有这一行（没有就手动追加）：

```yaml
- insert:
    - id: tokenless
      name: '@tokenless/dsh'
```

卸载：`dsh plugin --profile desktop remove @tokenless/dsh`，或在插件页禁用。

**③ 限制**：`tools/post-execute` 替换的是进入会话的 `content` 投影，工具的规范 `value` 不变；
这对“省 token”足够，但不要指望它改写宿主内部保存的原始值。

## 3. TOKENLESS_BIN

插件默认在 `PATH` 里找 `tokenless`（Node 会按 `PATHEXT` 命中 `tokenless.exe`）。
二进制不在 `PATH` 时，在**桌面端启动时的用户环境**里设绝对路径：

```powershell
[Environment]::SetEnvironmentVariable(
  "TOKENLESS_BIN", "$env:LOCALAPPDATA\tokenless\bin\tokenless.exe", "User")
```

设完**完全退出并重启桌面端**（插件在加载时读取该变量）。路径写错不会中断 dsh：
插件静默 `accept` 原始结果（不压缩，但 MCP 兜底仍可用）。

## 4. 验证 tools/post-execute 真的生效

```powershell
# 1) 桌面端里让 agent 跑一次大输出工具（pytest / 构建 / rg）

# 2) 看统计（count 增长、replaced > 0 即插件生效）
tokenless.exe stats summary --json

# 3) 看当次工具结果：替换生效时会出现 [tokenless: ...] 标记
```

判定：`replaced > 0` 且 `latency` 正常（原生 Windows 应远低于 50ms）。若 `passed` 增长而
`replaced` 一直是 0：先在「插件」页确认 `@tokenless/dsh` 已启用，再检查 `TOKENLESS_BIN`
（设完必须重启桌面端），最后看 `profiles\desktop\cordis.patch.yml` 里是否有加载项。

## 5. MCP 兜底（桌面端）

桌面端的 MCP 服务器由 profile 管理，配置落在
`%USERPROFILE%\.dsh\profiles\desktop\cordis.patch.yml`。两种写法：

- 图形界面：设置 → MCP（或「插件」里的 MCP 管理页）新增 stdio server；
- 直接编辑 patch 文件：

```yaml
- insert:
    - id: mcp-tokenless
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: tokenless
        transport: stdio
        command: 'C:/Users/<你>/AppData/Local/tokenless/bin/tokenless.exe'
        args: ['mcp', '--', 'npx', '-y', '@modelcontextprotocol/server-filesystem', 'C:/repo']
```

`tokenless install --host dsh --upstream ...` 仍会写 `%USERPROFILE%\.dsh\mcp.json`，
但桌面端**不保证**读取该文件；桌面端请用上面的 UI 或 patch 行。

要点与边界：

* Windows 上 `npx` 实际是 `npx.cmd`；`tokenless mcp` 会检测 PATH，必要时用 `cmd /C` 包一层。
* 跨 framing 可用 `args` 追加 `--upstream-framing auto|ndjson|content-length`（放在 `mcp` 之后、`--` 之前）。
* **MCP 兜底只覆盖经 MCP 暴露的工具结果**（`mcp__<server>__<tool>`），
  **不覆盖内置 shell / read / grep 等工具**；这些只能靠原生插件改写。
* 兜底生效后，模型可用 `tokenless_retrieve` 取回原文；它本身也是一个 MCP 工具。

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
tokenless install --host dsh
dsh plugin --profile web add link:$HOME/.local/share/tokenless/adapters/dsh
export TOKENLESS_BIN="$HOME/bin/tokenless"
```

WSL 里没有桌面端的 `desktop` profile；Web/CLI 用 `web`（或你自建 profile）。
桌面端与 WSL 互不相通：给桌面端装的插件不会被 WSL 里的 dsh 加载，反之亦然。

不要混用：Windows 版 `tokenless.exe` 不能被 WSL 里的 dsh 直接调用（反之亦然）。

## 8. 已知限制

* 官方只在 Linux 上跑过全量回归；Windows 侧用 Wine 验证了 `version` 与 38/39 项 selftest
  （唯一失败是 1MB 整链延迟预算，Wine 模拟下 ~165ms，原生 Windows 不受影响）。
* dsh 仍是 developer preview，升级 dsh 后先跑 `tokenless.exe selftest`。
* 1MB 边缘整链 p99 约 31ms（原生 Linux）；5MB 以上输入中段不保留，输出明确 `NOT recoverable`。
