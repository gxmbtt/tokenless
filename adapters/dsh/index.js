// tokenless DeepSeek Harness (dsh) 插件
//
// dsh 的 `tools/post-execute` 是 **waterfall**：
//
//   (exec, result, next) => Promise<PostToolDecision>
//   PostToolDecision = { kind: 'accept', content: ContentBlock[] }
//                    | { kind: 'block', reason?: string }
//
// 因此插件必须：
//   1) 先 `await next()`，把决定权交给后续插件（不短路别人）；
//   2) 返回带 `kind` 的决策对象，而不是裸的 result；
//   3) 保持 `content` 为 ContentBlock[]，只改写 text 块，不要把数组 JSON.stringify。
//
// 安装（桌面端）：
//   tokenless install --host dsh --upstream "<MCP 命令>"
//   插件 → 添加插件 → 填本地目录 %LOCALAPPDATA%\tokenless\adapters\dsh（或）
//   dsh plugin --profile desktop add link:<dir>
//   重启桌面端后生效
//
// 安装（Web/CLI）：把 --profile 换成 web。
//
// 失败一律放行：任何异常/非 replace 都按原内容 accept，绝不改变工具结果。

import { spawnSync } from "node:child_process"

export const name = "@tokenless/dsh"

const BIN = process.env.TOKENLESS_BIN || "tokenless"

/** 把 dsh 的结果内容归一化成纯文本；无法识别时返回空串（表示放行）。 */
function extractText(content) {
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return ""
  const parts = []
  for (const block of content) {
    if (typeof block === "string") {
      parts.push(block)
    } else if (block && typeof block === "object") {
      if (block.type === "text" && typeof block.text === "string") parts.push(block.text)
    }
  }
  return parts.join("\n")
}

/** 统一成 ContentBlock[]：字符串结果也要按契约转成 text 块。 */
function asBlocks(content) {
  if (Array.isArray(content)) return content
  if (typeof content === "string") return content ? [{ type: "text", text: content }] : []
  return []
}

/** 只替换 text 块：非文本块（图片等）原样保留。`text` 为 null 时保持原样。 */
function replaceText(content, text) {
  const out = []
  let inserted = false
  for (const block of asBlocks(content)) {
    if (block && typeof block === "object" && block.type === "text") {
      if (typeof text !== "string") {
        out.push(block)
      } else if (!inserted) {
        out.push({ ...block, text })
        inserted = true
      }
      continue
    }
    out.push(block)
  }
  if (typeof text === "string" && !inserted) out.push({ type: "text", text })
  return out
}

function compress(exec, result) {
  try {
    const content = result?.content ?? result?.output ?? ""
    const text = extractText(content)
    if (!text) return null
    const payload = {
      v: 1,
      host: "dsh",
      event: "post-tool",
      tool: exec?.name ?? exec?.toolName ?? exec?.tool ?? "",
      input: exec?.input ?? exec?.args ?? {},
      session_id: exec?.sessionID ?? exec?.sessionId ?? exec?.session_id ?? "",
      result: {
        text,
        exit_code:
          typeof result?.exitCode === "number"
            ? result.exitCode
            : typeof exec?.exitCode === "number"
              ? exec.exitCode
              : undefined,
      },
    }
    const res = spawnSync(BIN, ["hook", "--host", "dsh", "--event", "post-tool", "--protocol", "v1"], {
      input: JSON.stringify(payload),
      encoding: "utf8",
      timeout: 5000,
      maxBuffer: 16 * 1024 * 1024,
    })
    if (!res || res.status !== 0 || !res.stdout) return null
    const out = JSON.parse(res.stdout)
    if (!out || out.action !== "replace" || typeof out.output !== "string") return null
    if (out.output === text) return null
    return out.output
  } catch {
    return null
  }
}

export function apply(ctx) {
  ctx.on("tools/post-execute", async (exec, result, next) => {
    // waterfall：先让后续插件处理；下游 block/reject 必须原样传递。
    let downstream = result
    if (typeof next === "function") {
      downstream = await next()
    }
    if (downstream && (downstream.kind === "block" || downstream.kind === "reject")) {
      return downstream
    }
    const base = downstream && "content" in Object(downstream) ? downstream : result
    const original = base?.content ?? base?.output ?? ""

    const replaced = compress(exec, base)
    if (replaced == null) {
      // 没有收益/不可压缩：原样 accept（字符串会被规整为 ContentBlock[]）。
      return { kind: "accept", content: replaceText(original, null) }
    }
    return { kind: "accept", content: replaceText(original, replaced) }
  })
}
