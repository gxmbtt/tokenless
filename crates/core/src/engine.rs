//! 内核装配体：把分类、压缩、守卫、净收益门控、stash 与统计串起来。
//!
//! 无网络、无模型调用；所有 IO 都在本地数据目录。
//!
//! 三条硬约束：
//! 1. 50ms 硬超时是真的硬超时：compress / guard 内部都检查 deadline；
//! 2. 每次处理（包括早退放行）都记账，`stats` 才能看到最坏情况；
//! 3. 守卫的“可见性”判断基于**最终渲染出来的**内容与 facts，而不是内核内部数据。

use std::time::{Duration, Instant};

use tokenless_proto::{Request, Response, ResultPayload, ACTION_REPLACE, VERSION};

use crate::classify::classify;
use crate::compress::compress;
use crate::config::{self, Config};
use crate::guard::{guard, render_facts};
use crate::stash::Store as StashStore;
use crate::stats::{self, Record, Store as StatsStore};
use crate::tokens::{estimate, savings_pct};
use crate::types::*;

const PCT_PLACEHOLDER: &str = "{{pct}}";
const ID_PLACEHOLDER: &str = "00000000";

/// 内核装配体。
pub struct Engine {
    pub cfg: Config,
    pub stash: Option<StashStore>,
    pub stats: Option<StatsStore>,
}

struct Outcome {
    resp: Response,
    record: Option<Record>,
    cmd_hash: String,
    replaced: bool,
}

impl Outcome {
    fn pass() -> Self {
        Self {
            resp: Response::pass(),
            record: None,
            cmd_hash: String::new(),
            replaced: false,
        }
    }
}

impl Engine {
    /// 按配置装配内核。
    pub fn new(cfg: Config) -> Self {
        let stash = if cfg.stash.enabled {
            Some(StashStore::new(
                config::stash_dir(),
                cfg.stash.ttl_hours as i64 * 3600,
                cfg.stash.max_bytes,
                &cfg.policy.protect_patterns,
            ))
        } else {
            None
        };
        let stats = if cfg.stats.enabled {
            Some(StatsStore::new(config::stats_path(), config::session_dir()))
        } else {
            None
        };
        Self { cfg, stash, stats }
    }

    /// 内核唯一入口。任何异常都返回 pass（fail-open）。
    pub fn process(&self, req: &Request, mode: &str) -> Response {
        let start = Instant::now();
        let out = self.decide(req, mode, start);
        if let Some(mut rec) = out.record {
            rec.latency_ms = elapsed_ms(start);
            if let Some(st) = &self.stats {
                let _ = st.append(rec);
            }
        }
        // 窗口对“所有”命令推进：否则中间夹几条 echo/ls，重跑检测就永远命中。
        if !out.cmd_hash.is_empty() {
            self.note_command(req, &out.cmd_hash, out.replaced);
        }
        out.resp
    }

    fn decide(&self, req: &Request, mode: &str, start: Instant) -> Outcome {
        if !self.cfg.general.enabled || config::disabled_by_env() || req.event != "post-tool" {
            return Outcome::pass();
        }
        let combined = req.result.combined_view();
        let text: &str = combined.as_ref();
        if text.trim().is_empty() {
            return Outcome::pass();
        }
        if text.contains('\0') {
            let mut out = Outcome::pass();
            out.record = Some(self.record_base(req, mode, "binary", 0, 0, 0, "pass", "binary", 0, 0));
            return out;
        }

        let mut cls = classify(&req.tool, req.input.as_ref(), &text);
        if cls.class == CLASS_FILE_READ {
            if !self.cfg.policy.compress_file_reads {
                let mut out = Outcome::pass();
                out.record = Some(self.record_base(
                    req, mode, CLASS_FILE_READ, 0, 0, 0, "pass", "file_read", 0, 0,
                ));
                return out;
            }
            // 配置允许时，按内容重新分类（不走工具名的 file-read 直通）。
            cls = classify("bash", None, &text);
        }
        let cmd_hash = if cls.command.is_empty() {
            String::new()
        } else {
            stats::cmd_hash(&cls.command)
        };

        if cls.level == 0 || self.cfg.class_disabled(&cls.class) {
            let mut out = Outcome::pass();
            out.cmd_hash = cmd_hash;
            let tokens = quick_estimate(&text);
            out.record = Some(self.record_base(
                req,
                mode,
                &cls.class,
                cls.level,
                tokens,
                tokens,
                "pass",
                "class_skipped",
                text.len(),
                0,
            ));
            return out;
        }

        // 便宜的 token 下界：1MB 输入上先扫一遍只为判断“够不够阈值”不划算。
        // 字节数/4 一定不超过真实 token 数（ASCII 最多 4 字节/token，CJK 更少），
        // 下界都过不了阈值时才算精确值。
        if text.len() / 4 < self.cfg.policy.pass_through_under_tokens {
            let tokens = quick_estimate(&text);
            if tokens < self.cfg.policy.pass_through_under_tokens {
                let mut out = Outcome::pass();
                out.cmd_hash = cmd_hash;
                out.record = Some(self.record_base(
                    req,
                    mode,
                    &cls.class,
                    cls.level,
                    tokens,
                    tokens,
                    "pass",
                    "under_threshold",
                    text.len(),
                    0,
                ));
                return out;
            }
        }

        // 同命令重跑检测：上次压过、窗口内又跑同一命令 → 本次放行，避免模型反复执行。
        if !cmd_hash.is_empty() && !req.session_id.is_empty() {
            if let Some(st) = &self.stats {
                if st.seen_recently(&req.session_id, &cmd_hash, self.cfg.compress.rerun_window) {
                    let before = quick_estimate(&text);
                    let mut out = Outcome::pass();
                    out.cmd_hash = cmd_hash;
                    out.record = Some(self.record_base(
                        req,
                        mode,
                        &cls.class,
                        cls.level,
                        before,
                        before,
                        "pass",
                        "rerun",
                        text.len(),
                        0,
                    ));
                    return out;
                }
            }
        }

        let deadline = start + Duration::from_millis(self.cfg.fail_open.timeout_ms);
        // 宿主/快速解析已经截断过时，真实大小从 result.input_bytes 取，别按
        // “截断后的长度”记账，否则节省率会虚高。
        let total_bytes = req.result.input_bytes.unwrap_or(text.len()).max(text.len());
        // 上游已经丢掉中段：此时 `text` 不是完整原文，不能拿半截内容做 stash，
        // 否则 retrieve 会悄悄返回一份缺行的“原文”。
        let payload_cut = req.result.payload_truncated || req.result.truncated;
        // 只有超限时才复制一份截断版本；常路径直接借用原文，省掉 1MB 拷贝。
        let mut truncated_owned: Option<String> = None;
        let mut truncated = payload_cut;
        if text.len() > self.cfg.fail_open.max_input_bytes {
            truncated_owned = Some(head_tail(&text, self.cfg.fail_open.max_input_bytes));
            truncated = true;
        }
        let input_text: &str = truncated_owned.as_deref().unwrap_or(&text);
        // 统计口径跟“实际处理的部分”一致：截断时不要拿完整原文算节省。
        // 只算一次：上面的阈值判断走的是字节下界，这里才需要精确 token。
        let before = estimate(input_text);

        let mut level = cls.level.min(self.cfg.policy.level_max);
        // 没有 stash 就没有可逆性，只允许 L1（信息保持）。
        if self.stash.is_none() && level > 1 {
            level = 1;
        }
        let shadow = mode == "shadow" || self.cfg.general.shadow;
        // 事实索引预算：允许和输入一样大（再大就没有压缩收益了，由 net_win 拦下），
        // 上限 1MB 防止 4MB 输入把索引做成几 MB。
        let index_budget = input_text.len().clamp(8 * 1024, 1024 * 1024);

        let o = Options {
            level,
            max_lines: self.cfg.compress.max_lines,
            max_items: self.cfg.compress.max_items,
            dedupe: self.cfg.compress.dedupe,
            html_to_markdown: self.cfg.compress.html_to_markdown,
            exit_code: req.result.exit_code,
            has_stash: self.stash.is_some(),
            deadline: Some(deadline),
            index_budget,
        };
        let res = compress(&cls.class, input_text, &o);
        let mk_pass = |reason: &str| -> Outcome {
            let mut out = Outcome::pass();
            out.cmd_hash = cmd_hash.clone();
            out.record = Some(self.record_base(
                req,
                mode,
                &cls.class,
                level,
                before,
                before,
                "pass",
                reason,
                total_bytes,
                0,
            ));
            out
        };
        if expired(deadline) {
            return mk_pass("deadline");
        }
        // 事实索引装不下被省略区域的全部事实：宁可 pass，也不静默丢信息。
        if res.facts.index_overflow {
            return mk_pass("fact_budget");
        }
        if res.text.trim() == input_text.trim() {
            // 什么都没改（L1 无去重、或压缩放弃），直接放行，连守卫都不用跑。
            return mk_pass("no_change");
        }

        let mut facts = res.facts.clone();
        if truncated {
            // 这里还不知道 stash 能否成功（>4MB 会失败），所以不承诺可恢复；
            // 最终 banner 在拿到 stash id 之后再决定措辞。
            facts.notes.push(format!(
                "input truncated: kept {}B of {}B; middle lines not analyzed",
                input_text.len(),
                total_bytes
            ));
        }
        // 可见性判断必须用“最终会渲染出来的 facts 行”，守卫内部就按这个渲染校验。
        facts.notes.truncate(2);
        let g = guard(
            &cls.class,
            input_text,
            &res.text,
            facts,
            index_budget,
            Some(deadline),
        );
        if !g.ok {
            return mk_pass(if g.timed_out { "deadline" } else { &g.reason });
        }
        if expired(deadline) {
            return mk_pass("deadline");
        }
        let content = g.text.clone();
        if content.is_empty() || content.trim() == input_text.trim() {
            return mk_pass("no_change");
        }
        if estimate(&content) >= before {
            return mk_pass("no_gain");
        }

        let facts_line = render_facts(&g.facts);
        let kept = crate::util::count_kept(&content);
        // banner 必须基于“实际拿到的 stash id”：5MB 这类超过 stash 上限的输入，
        // 中间内容是真丢，不能写成“recoverable”。
        let banner = |id: &str| -> Option<String> {
            if !truncated {
                return None;
            }
            // 只说真话：分析范围写实际参与压缩的字节数，不是配置上限；
            // 中段是否可恢复取决于“原文是否完整 + stash 是否真的写成功”。
            let middle = if payload_cut {
                "NOT recoverable (input was cut before tokenless saw it)"
            } else if id.is_empty() {
                "NOT recoverable (stash disabled or too large)"
            } else {
                "recoverable: tokenless retrieve"
            };
            Some(format!(
                "[tokenless] input truncated: {total_bytes}B total, analyzed {}B (head+tail); middle {middle}",
                input_text.len(),
            ))
        };
        let build = |id: &str| -> String {
            if cls.class == CLASS_JSON {
                if let Some(json) = inject_json_marker(&content, id, &facts_line, truncated) {
                    return json;
                }
            }
            let marker = build_marker(
                id,
                &cls.class,
                req.result.exit_code,
                kept,
                res.total_lines,
                &facts_line,
            );
            match banner(id) {
                Some(b) => format!("{b}\n{content}\n{marker}"),
                None => format!("{content}\n{marker}"),
            }
        };

        let mut output = build(ID_PLACEHOLDER);
        let mut after = estimate(&output);
        if !self.net_win(before, after) {
            return mk_pass("net_win");
        }

        // 原文已被上游截断时，`text` 只是头尾拼接：写进 stash 会让 retrieve
        // 返回一份缺行的“原文”。宁可明确标注不可恢复，也不存半截内容。
        let stash_id = if payload_cut {
            String::new()
        } else {
            match &self.stash {
                Some(store) => match store.put(
                    &text,
                    &cls.class,
                    &req.tool,
                    &req.host,
                    &req.session_id,
                ) {
                    Ok(entry) => entry.id,
                    Err(_) => String::new(),
                },
                None => String::new(),
            }
        };
        // 落盘（stash）本身可能吃掉预算：超时同样要放行，不能让宿主等满硬超时。
        if expired(deadline) {
            return mk_pass("deadline");
        }
        output = if stash_id.is_empty() {
            build("")
        } else {
            build(&stash_id)
        };
        after = estimate(&output);
        let pct = savings_pct(before, after);
        if !self.net_win(before, after) {
            return mk_pass("net_win");
        }
        output = output.replace(PCT_PLACEHOLDER, &format!("{pct:.1}"));

        let meta = tokenless_proto::Meta {
            class: cls.class.clone(),
            level,
            tokens_before: before,
            tokens_after: after,
            saved_pct: pct,
            stash: stash_id.clone(),
            latency_ms: elapsed_ms(start),
            // 守卫的真实结论，不再硬编码：改成其他通过语义（如 repaired）时
            // 这里会自动跟着变，统计与排查不会说谎。
            guard: g.reason.clone(),
            removed_lines: res.removed_lines,
            kept_lines: kept,
            total_lines: res.total_lines,
            exit_code: req.result.exit_code,
            shadow,
            truncated,
            bytes_total: total_bytes,
            notes: g.facts.notes.clone(),
        };
        let mut rec = self.record_base(
            req,
            mode,
            &cls.class,
            level,
            before,
            after,
            if shadow { "pass" } else { ACTION_REPLACE },
            "pass",
            total_bytes,
            res.total_lines,
        );
        rec.stash = stash_id.clone();
        rec.shadow = shadow;
        rec.truncated = truncated;
        rec.kept = kept;
        // 命中缓存/统计的是“实际输出”的大小
        rec.saved_pct = pct;
        if shadow {
            // 灰度：只记账不改写，但把 meta 带上（`shadow=true`），
            // 否则调用方/统计看不到“这次本来能省多少”。
            return Outcome {
                resp: Response {
                    v: VERSION,
                    action: "pass".to_string(),
                    output: None,
                    meta: Some(meta),
                    ..Default::default()
                },
                record: Some(rec),
                cmd_hash: cmd_hash.clone(),
                replaced: false,
            };
        }
        Outcome {
            resp: Response {
                v: VERSION,
                action: ACTION_REPLACE.to_string(),
                output: Some(output),
                meta: Some(meta),
                facts: Vec::new(),
            },
            record: Some(rec),
            cmd_hash: cmd_hash.clone(),
            replaced: true,
        }
    }

    fn net_win(&self, before: usize, after: usize) -> bool {
        if before == 0 {
            return false;
        }
        let saved = before.saturating_sub(after);
        saved >= self.cfg.policy.net_win_min_tokens
            && savings_pct(before, after) >= self.cfg.policy.min_saved_pct
    }

    fn note_command(&self, req: &Request, cmd_hash: &str, replaced: bool) {
        let Some(st) = &self.stats else { return };
        if cmd_hash.is_empty() || req.session_id.is_empty() {
            return;
        }
        st.note_command(&req.session_id, cmd_hash, replaced);
    }

    /// 构造基础记录（未填 stash/kept/shadow 等细项）。
    #[allow(clippy::too_many_arguments)]
    fn record_base(
        &self,
        req: &Request,
        mode: &str,
        class: &str,
        level: u8,
        before: usize,
        after: usize,
        action: &str,
        guard: &str,
        bytes: usize,
        lines: usize,
    ) -> Record {
        let mode_name = if mode.is_empty() { "hook" } else { mode };
        Record {
            host: req.host.clone(),
            event: req.event.clone(),
            tool: req.tool.clone(),
            session: req.session_id.clone(),
            class: class.to_string(),
            level,
            mode: mode_name.to_string(),
            action: action.to_string(),
            tokens_before: before,
            tokens_after: after,
            saved_pct: savings_pct(before, after),
            guard: guard.to_string(),
            latency_ms: 0.0,
            lines,
            exit: req.result.exit_code,
            tag: self.cfg.general.tag.clone(),
            bytes,
            ..Default::default()
        }
    }

    /// 供 CLI 直接压缩一段文本（不写 stash/stats）。
    pub fn compress_only(&self, class: &str, text: &str, level: u8) -> CompressResult {
        let o = Options {
            level,
            max_lines: self.cfg.compress.max_lines,
            max_items: self.cfg.compress.max_items,
            dedupe: self.cfg.compress.dedupe,
            html_to_markdown: self.cfg.compress.html_to_markdown,
            exit_code: None,
            has_stash: false,
            deadline: None,
            index_budget: (text.len()).clamp(8 * 1024, 1024 * 1024),
        };
        compress(class, text, &o)
    }
}

fn expired(deadline: Instant) -> bool {
    Instant::now() > deadline
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_micros() as f64 / 1000.0
}

/// 大输入先粗估，避免为了记账再多扫一遍几 MB 文本。
fn quick_estimate(s: &str) -> usize {
    if s.len() > 2 * 1024 * 1024 {
        (s.len() / 4).max(1)
    } else {
        estimate(s)
    }
}

/// 生成恢复标记。`facts_line` 是已经渲染好的 facts（可能为空）。
fn build_marker(
    id: &str,
    class: &str,
    exit: Option<i32>,
    kept: usize,
    total: usize,
    facts_line: &str,
) -> String {
    let exit_str = match exit {
        Some(c) => c.to_string(),
        None => "?".to_string(),
    };
    let id_part = if id.is_empty() { "none" } else { id };
    let line = if id_part == "none" {
        format!(
            "[tokenless] {class} exit={exit_str} {kept}/{total} lines · saved={PCT_PLACEHOLDER}% (stash disabled)"
        )
    } else {
        format!(
            "[tokenless:{id_part}] {class} exit={exit_str} {kept}/{total} lines · saved={PCT_PLACEHOLDER}% · full: tokenless retrieve {id_part}"
        )
    };
    if facts_line.is_empty() {
        return line;
    }
    format!("{line}\n{facts_line}")
}

/// 把恢复信息注入 JSON 正文，保证“整段输出仍是合法 JSON”。
///
/// - 数组：patch 我们自己的 `{"_tokenless_omitted":N}` 元素；
/// - 对象：在最后一个 `}` 前插入 `_tokenless` 字段。
fn inject_json_marker(content: &str, id: &str, facts_line: &str, truncated: bool) -> Option<String> {
    const OMIT: &str = "{\"_tokenless_omitted\":";
    if let Some(idx) = content.rfind(OMIT) {
        let rest = &content[idx + OMIT.len()..];
        let close = rest.find('}')?;
        let n: usize = rest[..close].trim().parse().ok()?;
        let mut obj = format!("{{\"_tokenless_omitted\":{n}");
        if !id.is_empty() {
            obj.push_str(&format!(",\"_tokenless_retrieve\":\"{id}\""));
        }
        if !facts_line.is_empty() {
            obj.push_str(",\"_tokenless_facts\":");
            obj.push_str(&serde_json::to_string(facts_line).ok()?);
        }
        if truncated {
            obj.push_str(",\"_tokenless_truncated\":true");
        }
        obj.push('}');
        let mut out = String::with_capacity(content.len() + obj.len());
        out.push_str(&content[..idx]);
        out.push_str(&obj);
        out.push_str(&content[idx + OMIT.len() + close + 1..]);
        return Some(out);
    }
    let t = content.trim_end();
    if t.starts_with('{') && t.ends_with('}') {
        let idx = t.len() - 1;
        let prefix = t[..idx].trim_end();
        let empty = prefix.ends_with('{');
        let mut obj = String::from("\"_tokenless\":{");
        obj.push_str(&format!("\"retrieve\":\"{id}\""));
        if !facts_line.is_empty() {
            obj.push_str(",\"facts\":");
            obj.push_str(&serde_json::to_string(facts_line).ok()?);
        }
        if truncated {
            obj.push_str(",\"truncated\":true");
        }
        obj.push('}');
        let sep = if empty { "" } else { "," };
        return Some(format!("{prefix}{sep}{obj}{}", &t[idx..]));
    }
    None
}

/// 保留头尾，中间截断；按字符边界切片，绝不切断 UTF-8。
fn head_tail(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let half = limit / 2;
    let mut head_end = half;
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len() - half;
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n… [tokenless] input truncated …\n{}",
        &s[..head_end],
        &s[tail_start..]
    )
}

/// 便捷构造 `post-tool` 请求。
pub fn post_tool_request(host: &str, tool: &str, text: &str) -> Request {
    Request {
        v: VERSION,
        host: host.to_string(),
        event: "post-tool".to_string(),
        tool: tool.to_string(),
        result: ResultPayload {
            text: text.to_string(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokenless_proto::ACTION_PASS;

    fn test_engine() -> Engine {
        let dir = std::env::temp_dir().join(format!(
            "tl-engine-{}-{}-{}",
            std::process::id(),
            crate::timeutil::now_millis(),
            rand_suffix()
        ));
        std::env::set_var("TOKENLESS_HOME", &dir);
        let mut cfg = Config::default();
        cfg.policy.pass_through_under_tokens = 50;
        Engine::new(cfg)
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn small_output_passes() {
        let eng = test_engine();
        let req = post_tool_request("selftest", "Bash", "ok\n");
        assert_eq!(eng.process(&req, "hook").action, ACTION_PASS);
    }

    #[test]
    fn big_test_log_is_replaced_and_keeps_errors() {
        let eng = test_engine();
        let mut text =
            String::from("============================= test session starts ==============================\n");
        for i in 0..300 {
            text.push_str(&format!("tests/test_mod.py::test_case_{i:03} PASSED [ {i}%]\n"));
        }
        text.push_str("tests/test_auth.py:42: AssertionError: assert 401 == 200\n");
        text.push_str("========================= 1 failed, 299 passed in 12.3s ========================\n");
        let req = post_tool_request("selftest", "Bash", &text);
        let resp = eng.process(&req, "hook");
        assert_eq!(resp.action, ACTION_REPLACE);
        let out = resp.output.unwrap_or_default();
        assert!(out.contains("[tokenless:"), "必须带恢复标记");
        assert!(out.contains("AssertionError"), "错误行必须保留");
    }

    #[test]
    fn json_output_is_still_valid_json() {
        let eng = test_engine();
        let items: Vec<String> = (0..200)
            .map(|i| format!("{{\"id\":{i},\"sha\":\"abc{i:04}\"}}"))
            .collect();
        let text = format!("[{}]", items.join(","));
        let req = post_tool_request("selftest", "Bash", &text);
        let resp = eng.process(&req, "hook");
        assert_eq!(resp.action, ACTION_REPLACE);
        let out = resp.output.unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&out).expect("整段输出必须仍是合法 JSON");
        assert!(v.as_array().is_some());
        assert!(out.contains("_tokenless_omitted"));
        assert!(out.contains("_tokenless_retrieve"));
    }

    #[test]
    fn file_read_is_skipped() {
        let eng = test_engine();
        let req = post_tool_request("selftest", "Read", &"package main\n".repeat(400));
        assert_eq!(eng.process(&req, "hook").action, ACTION_PASS);
    }

    #[test]
    fn binary_is_skipped() {
        let eng = test_engine();
        let req = post_tool_request("selftest", "Bash", "abc\0def");
        assert_eq!(eng.process(&req, "hook").action, ACTION_PASS);
    }

    #[test]
    fn shadow_only_records() {
        let eng = test_engine();
        let mut text = String::new();
        for i in 0..400 {
            text.push_str(&format!("2026-12-17T10:00:00Z INFO step {i}\n"));
        }
        text.push_str("2026-12-17T10:01:00Z ERROR boom\n");
        let req = post_tool_request("selftest", "Bash", &text);
        let resp = eng.process(&req, "shadow");
        assert_eq!(resp.action, ACTION_PASS);
        assert!(resp.output.is_none());
    }
}
