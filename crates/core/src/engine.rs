//! 内核装配体：把分类、压缩、守卫、净收益门控、stash 与统计串起来。
//!
//! 无网络、无模型调用；所有 IO 都在本地数据目录。

use std::time::{Duration, Instant};

use tokenless_proto::{
    Request, Response, ResultPayload, ACTION_PASS, ACTION_REPLACE, VERSION,
};

use crate::classify::{classify, Classification};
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
        if !self.cfg.general.enabled || config::disabled_by_env() || req.event != "post-tool" {
            return Response::pass();
        }
        let text = req.result.combined();
        if text.trim().is_empty() || text.contains('\0') {
            return Response::pass();
        }
        let cls = classify(&req.tool, req.input.as_ref(), &text);
        if cls.class == CLASS_FILE_READ || cls.level == 0 || self.cfg.class_disabled(&cls.class) {
            return Response::pass();
        }
        let before = estimate(&text);
        if before < self.cfg.policy.pass_through_under_tokens {
            return Response::pass();
        }

        // 同命令重跑检测：上次压过、窗口内又跑同一命令 → 本次放行，避免模型反复执行。
        let mut cmd_hash = String::new();
        if !cls.command.is_empty() && !req.session_id.is_empty() {
            if let Some(st) = &self.stats {
                cmd_hash = stats::cmd_hash(&cls.command);
                if st.seen_recently(&req.session_id, &cmd_hash, self.cfg.compress.rerun_window) {
                    return Response::pass();
                }
            }
        }

        let deadline = start + Duration::from_millis(self.cfg.fail_open.timeout_ms);
        // 只有超限时才复制一份截断版本；常路径直接借用原文，省掉 1MB 拷贝。
        let mut truncated_owned: Option<String> = None;
        let mut truncated_input = false;
        if text.len() > self.cfg.fail_open.max_input_bytes {
            truncated_owned = Some(head_tail(&text, self.cfg.fail_open.max_input_bytes));
            truncated_input = true;
        }
        let input_text: &str = truncated_owned.as_deref().unwrap_or(&text);

        let mut level = cls.level;
        if level > self.cfg.policy.level_max {
            level = self.cfg.policy.level_max;
        }
        // 没有 stash 就没有可逆性，只允许 L1（信息保持）。
        if self.stash.is_none() && level > 1 {
            level = 1;
        }
        let shadow = mode == "shadow" || self.cfg.general.shadow;

        let o = Options {
            level,
            max_lines: self.cfg.compress.max_lines,
            max_items: self.cfg.compress.max_items,
            dedupe: self.cfg.compress.dedupe,
            html_to_markdown: self.cfg.compress.html_to_markdown,
            exit_code: req.result.exit_code,
            has_stash: self.stash.is_some(),
            deadline: Some(deadline),
        };
        let res = compress(&cls.class, input_text, &o);
        if Instant::now() > deadline {
            return Response::pass();
        }
        let mut g = guard(&cls.class, input_text, &res.text, res.facts.clone(), level);
        if truncated_input {
            g.facts.notes.push("input truncated".to_string());
        }
        if !g.ok {
            self.record(
                req, mode, &cls, level, before, before, ACTION_PASS, &g.reason, "", &res, false, start,
            );
            return Response::pass();
        }
        let content = g.text.clone();
        if content.is_empty() || content.trim() == input_text.trim() {
            return Response::pass();
        }
        if estimate(&content) >= before {
            return Response::pass();
        }

        let mut marker = build_marker(
            ID_PLACEHOLDER,
            &cls.class,
            req.result.exit_code,
            crate::util::count_kept(&content),
            res.total_lines,
            &g.facts,
        );
        let mut after = estimate(&format!("{content}\n{marker}"));
        if !self.net_win(before, after) {
            self.note_command(req, &cmd_hash, false);
            return Response::pass();
        }

        let stash_id = match &self.stash {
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
        };
        if stash_id.is_empty() {
            marker = build_marker(
                "",
                &cls.class,
                req.result.exit_code,
                crate::util::count_kept(&content),
                res.total_lines,
                &g.facts,
            );
        } else {
            marker = marker.replace(ID_PLACEHOLDER, &stash_id);
        }

        let mut output = format!("{content}\n{marker}");
        after = estimate(&output);
        let pct = savings_pct(before, after);
        if !self.net_win(before, after) {
            self.note_command(req, &cmd_hash, false);
            return Response::pass();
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
            guard: "pass".to_string(),
            removed_lines: res.removed_lines,
            kept_lines: crate::util::count_kept(&content),
            total_lines: res.total_lines,
            exit_code: req.result.exit_code,
            shadow,
            notes: g.facts.notes.clone(),
        };
        if shadow {
            self.record(
                req, mode, &cls, level, before, after, ACTION_PASS, "pass", &stash_id, &res, true, start,
            );
            return Response::pass();
        }
        self.record(
            req, mode, &cls, level, before, after, ACTION_REPLACE, "pass", &stash_id, &res, false, start,
        );
        self.note_command(req, &cmd_hash, true);
        Response {
            v: VERSION,
            action: ACTION_REPLACE.to_string(),
            output: Some(output),
            meta: Some(meta),
            facts: Vec::new(),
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

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        req: &Request,
        mode: &str,
        cls: &Classification,
        level: u8,
        before: usize,
        after: usize,
        action: &str,
        guard_reason: &str,
        stash_id: &str,
        res: &CompressResult,
        shadow: bool,
        start: Instant,
    ) {
        let Some(st) = &self.stats else { return };
        if !self.cfg.stats.enabled {
            return;
        }
        let mode_name = if mode.is_empty() { "hook" } else { mode };
        let _ = st.append(Record {
            host: req.host.clone(),
            event: req.event.clone(),
            tool: req.tool.clone(),
            session: req.session_id.clone(),
            class: cls.class.clone(),
            level,
            mode: mode_name.to_string(),
            action: action.to_string(),
            tokens_before: before,
            tokens_after: after,
            saved_pct: savings_pct(before, after),
            guard: guard_reason.to_string(),
            stash: stash_id.to_string(),
            latency_ms: elapsed_ms(start),
            lines: res.total_lines,
            kept: crate::util::count_kept(&res.text),
            exit: req.result.exit_code,
            tag: self.cfg.general.tag.clone(),
            shadow,
            ..Default::default()
        });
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
        };
        compress(class, text, &o)
    }
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_micros() as f64 / 1000.0
}

/// 生成恢复标记。标记计入压缩成本，且必须 ≤40 token（有错误时放宽）。
fn build_marker(
    id: &str,
    class: &str,
    exit: Option<i32>,
    kept: usize,
    total: usize,
    f: &Facts,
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
    let facts = render_facts(f);
    if facts.is_empty() {
        return line;
    }
    let with_facts = format!("{line}\n{facts}");
    if estimate(&with_facts) <= 40 || !f.errors.is_empty() {
        return with_facts;
    }
    line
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

    fn test_engine() -> Engine {
        let dir = std::env::temp_dir().join(format!(
            "tl-engine-{}-{}",
            std::process::id(),
            crate::timeutil::now_millis()
        ));
        std::env::set_var("TOKENLESS_HOME", &dir);
        let mut cfg = Config::default();
        cfg.policy.pass_through_under_tokens = 50;
        Engine::new(cfg)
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
        let mut text = String::from("============================= test session starts ==============================\n");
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
}
