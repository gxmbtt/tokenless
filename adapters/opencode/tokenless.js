// tokenless OpenCode 插件
//
// 作用：在 `tool.execute.after` 之后调用 tokenless 内核，把压缩后的工具输出写回。
// 走协议 v1（stdin 收 JSON 请求，stdout 收 JSON 响应），因此插件本身不含任何策略。
//
// 安装：tokenless install --host opencode
//   → 写入 ~/.config/opencode/plugin/tokenless.js
// 生效：重启 OpenCode 或执行 /reload
//
// 失败一律放行：任何异常都返回原始 output，绝不影响会话。

import { spawnSync } from "node:child_process"

const BIN = process.env.TOKENLESS_BIN || "tokenless"
const HOST = "opencode"

function compress(payload) {
  try {
    const res = spawnSync(BIN, ["hook", "--host", HOST, "--event", "post-tool", "--protocol", "v1"], {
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

export const Tokenless = async () => ({
  "tool.execute.after": async (input, output) => {
    try {
      if (!output || typeof output.output !== "string") return
      if (output.output.length < 512) return
      const replaced = compress({
        v: 1,
        host: HOST,
        event: "post-tool",
        tool: input?.tool ?? "",
        input: input?.args ?? {},
        session_id: input?.sessionID ?? "",
        result: {
          text: output.output,
          exit_code: typeof output?.metadata?.exit === "number" ? output.metadata.exit : undefined,
        },
      })
      if (replaced) output.output = replaced
    } catch {
      // 放行
    }
  },
})
