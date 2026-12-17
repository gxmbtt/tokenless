// tokenless DeepSeek Harness (dsh) 插件
//
// dsh 的 `tools/post-execute` 可以替换工具结果内容（等价于 Claude Code 的
// PostToolUse.updatedToolOutput），因此这里是“主路径”而不是兜底。
//
// 安装：
//   tokenless install --host dsh                 # 解压插件到 $TOKENLESS_HOME/adapters/dsh
//   dsh plugin --profile default add link:<dir>
//   dsh --profile default                        # 重启会话后生效
//
// 失败一律放行：抛异常或返回非 replace 都保持原结果。

import { spawnSync } from "node:child_process"

export const name = "@tokenless/dsh"

const BIN = process.env.TOKENLESS_BIN || "tokenless"

function compress(call, result) {
  try {
    const payload = {
      v: 1,
      host: "dsh",
      event: "post-tool",
      tool: call?.name ?? "",
      input: call?.input ?? call?.args ?? {},
      session_id: call?.sessionId ?? call?.session_id ?? "",
      result: {
        text: typeof result?.content === "string" ? result.content : JSON.stringify(result?.content ?? ""),
        exit_code: typeof result?.exitCode === "number" ? result.exitCode : undefined,
      },
    }
    const res = spawnSync(BIN, ["hook", "--host", "dsh", "--event", "post-tool", "--protocol", "v1"], {
      input: JSON.stringify(payload),
      encoding: "utf8",
      timeout: 5000,
      maxBuffer: 8 * 1024 * 1024,
    })
    if (!res || res.status !== 0 || !res.stdout) return null
    const out = JSON.parse(res.stdout)
    if (!out || out.action !== "replace" || typeof out.output !== "string") return null
    return out.output
  } catch {
    return null
  }
}

export function apply(ctx) {
  ctx.on("tools/post-execute", async (call, result) => {
    const replaced = compress(call, result)
    if (replaced == null) return result
    return { ...result, content: replaced }
  })
}
