//! 输出分类：综合工具名、命令与内容判断类别。
//!
//! 只看前 8KB 内容做嗅探，避免大输出全量解析。

use serde_json::Value;

use crate::types::*;
use crate::util::split_lines;

/// 分类结果。
#[derive(Debug, Clone, Default)]
pub struct Classification {
    pub class: String,
    pub command: String,
    pub level: u8,
}

fn file_read_tools() -> &'static [&'static str] {
    &[
        "read",
        "read_file",
        "readfile",
        "readfiles",
        "read_multiple_files",
        "cat",
        "view",
        "bat",
        "notebookread",
        "get_file_contents",
        "get_file_text",
    ]
}

fn search_tools() -> &'static [&'static str] {
    &[
        "grep",
        "glob",
        "search",
        "find",
        "ripgrep",
        "file_search",
        "codebase_search",
        "list_files",
        "search_files",
        "grep_search",
        "semantic_search",
        "codesearch",
    ]
}

/// 综合工具名、命令与内容做分类。
pub fn classify(tool: &str, input: Option<&Value>, text: &str) -> Classification {
    let t = normalize_tool_name(tool);
    if file_read_tools().contains(&t.as_str()) {
        return Classification {
            class: CLASS_FILE_READ.to_string(),
            command: String::new(),
            level: 0,
        };
    }
    let cmd = extract_command(input);
    let mut class = classify_command(&cmd);
    if class.is_empty() {
        class = if search_tools().contains(&t.as_str()) {
            CLASS_SEARCH_LIST.to_string()
        } else {
            classify_content(text)
        };
    }
    Classification {
        level: class_default_level(&class),
        class,
        command: cmd,
    }
}

fn normalize_tool_name(tool: &str) -> String {
    let mut t = tool.trim().to_lowercase();
    if t.starts_with("mcp") {
        if let Some(i) = t.rfind("__") {
            t = t[i + 2..].to_string();
        }
    }
    t.replace('-', "_")
}

fn extract_command(input: Option<&Value>) -> String {
    let Some(Value::Object(map)) = input else {
        return String::new();
    };
    for key in ["command", "cmd", "script", "shell_command"] {
        match map.get(key) {
            Some(Value::String(s)) => return s.clone(),
            Some(Value::Array(items)) => {
                let parts: Vec<&str> = items.iter().filter_map(|v| v.as_str()).collect();
                return parts.join(" ");
            }
            _ => {}
        }
    }
    String::new()
}

/// 只看命令名与子命令，不做 shell 解析。
fn classify_command(cmd: &str) -> String {
    let mut fields: Vec<&str> = cmd.split_whitespace().collect();
    while let Some(f) = fields.first() {
        let f = *f;
        if (f.contains('=') && !f.starts_with('-'))
            || matches!(f, "sudo" | "env" | "time" | "nohup" | "command")
        {
            fields.remove(0);
            continue;
        }
        break;
    }
    if fields.is_empty() {
        return String::new();
    }
    let base = fields[0].rsplit('/').next().unwrap_or(fields[0]);
    let rest = &fields[1..];
    let has = |word: &str| rest.iter().any(|r| *r == word);

    match base {
        "git" => match git_subcommand(rest) {
            "status" => CLASS_GIT_STATUS,
            "log" | "shortlog" | "reflog" => CLASS_GIT_LOG,
            "diff" | "show" | "format-patch" => CLASS_GIT_DIFF,
            "ls-files" | "grep" => CLASS_SEARCH_LIST,
            _ => "",
        }
        .to_string(),
        "pytest" | "jest" | "vitest" | "mocha" | "phpunit" | "rspec" | "ctest" | "karma" | "ava"
        | "tap" | "tox" | "nose2" => CLASS_TEST.to_string(),
        "go" => {
            if has("test") || has("bench") {
                CLASS_TEST.to_string()
            } else if has("build") || has("install") {
                CLASS_BUILD.to_string()
            } else {
                String::new()
            }
        }
        "cargo" => {
            if has("test") || has("nextest") || has("bench") {
                CLASS_TEST.to_string()
            } else if has("build") || has("check") || has("clippy") || has("install") {
                CLASS_BUILD.to_string()
            } else {
                String::new()
            }
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            if has("test") || has("t") {
                CLASS_TEST.to_string()
            } else if has("build") || has("install") || has("add") || has("ci") || has("i") {
                CLASS_BUILD.to_string()
            } else {
                String::new()
            }
        }
        "npx" | "pnpx" | "bunx" => {
            if has("jest") || has("vitest") || has("mocha") {
                CLASS_TEST.to_string()
            } else if has("tsc") || has("webpack") || has("vite") || has("esbuild") {
                CLASS_BUILD.to_string()
            } else {
                String::new()
            }
        }
        "python" | "python3" | "py" => {
            if has("-m") && (has("pytest") || has("unittest")) {
                CLASS_TEST.to_string()
            } else {
                String::new()
            }
        }
        "make" | "cmake" | "ninja" | "gradle" | "gradlew" | "mvn" | "mvnw" | "tsc" | "webpack"
        | "vite" | "esbuild" | "rollup" | "gcc" | "g++" | "clang" | "clang++" | "rustc" | "dotnet"
        | "msbuild" | "bazel" | "ant" => CLASS_BUILD.to_string(),
        "docker" => {
            if has("build") || has("compose") {
                CLASS_BUILD.to_string()
            } else {
                String::new()
            }
        }
        "rg" | "grep" | "egrep" | "fgrep" | "ag" | "ack" | "fd" | "fdfind" | "find" | "ls"
        | "tree" | "locate" | "which" => CLASS_SEARCH_LIST.to_string(),
        "jq" => CLASS_JSON.to_string(),
        "cat" | "head" | "tail" | "less" | "more" | "bat" | "view" | "nvim" | "vim" | "nano" => {
            CLASS_FILE_READ.to_string()
        }
        _ => String::new(),
    }
}

fn git_subcommand<'a>(rest: &[&'a str]) -> &'a str {
    let mut i = 0usize;
    while i < rest.len() {
        let a = rest[i];
        if matches!(
            a,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
        ) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return a;
    }
    ""
}

/// 内容嗅探：结构特征看头 8KB，行级特征看“头 8KB + 尾 4KB”。
///
/// 只看头会漏掉 pytest 这类“失败摘要只在末尾”的输出，因此补一段尾部样本；
/// 仍然是常数级开销，不会全量解析。
fn classify_content(text: &str) -> String {
    if text.is_empty() {
        return CLASS_UNKNOWN.to_string();
    }
    let head = prefix_bytes(text, 8192);
    let trimmed = head.trim();
    if trimmed.is_empty() {
        return CLASS_UNKNOWN.to_string();
    }
    let first = trimmed.as_bytes()[0];
    if first == b'{' || first == b'[' {
        // 头部可能是被截断的 JSON，这里用全文判断（输入已被 1MB 硬闸门限制）。
        if serde_json::from_str::<Value>(text.trim()).is_ok() {
            return CLASS_JSON.to_string();
        }
    }
    let mut sample = head.to_string();
    if text.len() > head.len() {
        sample.push('\n');
        sample.push_str(suffix_bytes(text, 4096));
    }
    let lower = sample.to_lowercase();
    if lower.contains("<!doctype html") || lower.contains("<html") {
        return CLASS_HTML.to_string();
    }
    if sample.contains("diff --git ")
        || (sample.contains("\n--- ") && sample.contains("\n+++ ") && sample.contains("\n@@ "))
    {
        return CLASS_GIT_DIFF.to_string();
    }
    let lines = split_lines(&sample);
    if git_status_sniff(&lines) {
        return CLASS_GIT_STATUS.to_string();
    }
    if git_log_sniff(&lines) {
        return CLASS_GIT_LOG.to_string();
    }
    if search_sniff(&lines) {
        return CLASS_SEARCH_LIST.to_string();
    }
    if csv_sniff(&lines) {
        return CLASS_CSV.to_string();
    }
    if test_sniff(&lower, &lines) {
        return CLASS_TEST.to_string();
    }
    if build_sniff(&lower) {
        return CLASS_BUILD.to_string();
    }
    if log_sniff(&lines) {
        return CLASS_LOG.to_string();
    }
    CLASS_UNKNOWN.to_string()
}

fn prefix_bytes(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn suffix_bytes(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut start = s.len() - n;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn git_status_sniff(lines: &[String]) -> bool {
    let Some(first) = lines.first() else {
        return false;
    };
    if first.starts_with("On branch ")
        || first.starts_with("HEAD detached")
        || first.starts_with("Your branch is")
        || first.starts_with("nothing to commit")
        || first.starts_with("Changes not staged")
        || first.starts_with("Changes to be committed")
    {
        return true;
    }
    let mut sig = 0usize;
    for l in lines {
        let b = l.as_bytes();
        if b.len() >= 3
            && matches!(b[0], b' ' | b'M' | b'A' | b'D' | b'R' | b'?' | b'U')
            && b[1] != b' '
        {
            sig += 1;
        }
    }
    sig >= 3 && lines.join("\n").contains("Changes")
}

/// git log 嗅探：多行 `commit <sha>` 开头即可判定。
fn git_log_sniff(lines: &[String]) -> bool {
    let mut hits = 0usize;
    for l in lines {
        let Some(rest) = l.strip_prefix("commit ") else {
            continue;
        };
        let sha: String = rest
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if sha.len() >= 7 && sha.len() <= 40 {
            hits += 1;
        }
    }
    hits >= 2
}

fn search_sniff(lines: &[String]) -> bool {
    if lines.len() < 5 {
        return false;
    }
    let mut hits = 0usize;
    let mut path_only = 0usize;
    for l in lines {
        if l.is_empty() {
            continue;
        }
        if let Some(i) = l.find(':') {
            if i > 0 {
                let rest = &l[i + 1..];
                let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits > 0
                    && (digits == rest.len() || rest.as_bytes()[digits] == b':')
                    && looks_like_path(&l[..i])
                {
                    hits += 1;
                    continue;
                }
            }
        }
        if looks_like_path(l) && !l.contains(' ') {
            path_only += 1;
        }
    }
    hits >= 5 || (hits >= 2 && path_only >= 5) || path_only >= 10
}

pub(crate) fn looks_like_path(s: &str) -> bool {
    if s.is_empty() || s.contains([' ', '<', '>', '|', '"', '\'']) {
        return false;
    }
    if !s.contains('.') && !s.contains('/') {
        return false;
    }
    s.contains('/') || (s.contains('.') && !s.starts_with("http"))
}

fn csv_sniff(lines: &[String]) -> bool {
    if lines.len() < 3 {
        return false;
    }
    let want = lines[0].matches(',').count();
    if want < 2 {
        return false;
    }
    let same = lines.iter().filter(|l| l.matches(',').count() == want).count();
    same >= lines.len() * 3 / 4 && !lines[0].contains('{')
}

fn test_sniff(lower: &str, lines: &[String]) -> bool {
    const MARKERS: [&str; 11] = [
        "test suites:",
        "tests:",
        "=== run",
        "--- fail",
        "passed",
        "failed",
        "assertionerror",
        "traceback (most recent",
        "test files",
        "snapshots:",
        "✓",
    ];
    let mut hits = 0usize;
    for m in MARKERS {
        if lower.contains(m) {
            hits += 1;
        }
    }
    if hits >= 2 {
        return true;
    }
    lines
        .iter()
        .any(|l| l.starts_with("ok  ") && l.contains('\t'))
}

fn build_sniff(lower: &str) -> bool {
    const MARKERS: [&str; 17] = [
        "compiling ",
        "building ",
        "linking ",
        "webpack ",
        "vite v",
        "npm warn",
        "npm http",
        "successfully built",
        "build succeeded",
        "build success",
        "make[",
        "cmake",
        "gradle",
        "maven",
        "downloading ",
        "installing ",
        "collecting ",
    ];
    MARKERS.iter().filter(|m| lower.contains(**m)).count() >= 2
}

fn log_sniff(lines: &[String]) -> bool {
    if lines.len() < 3 {
        return false;
    }
    let mut hits = 0usize;
    for l in lines {
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        let b = t.as_bytes();
        if t.len() > 10 && b[0].is_ascii_digit() && (b[4] == b'-' || b[4] == b'/') {
            hits += 1;
            continue;
        }
        if t.starts_with("[INFO")
            || t.starts_with("[WARN")
            || t.starts_with("[ERROR")
            || t.starts_with("[DEBUG")
            || t.starts_with("INFO ")
            || t.starts_with("WARN ")
            || t.starts_with("ERROR ")
            || t.starts_with("DEBUG ")
        {
            hits += 1;
            continue;
        }
        if t.len() > 6
            && matches!(b[0], b'E' | b'I' | b'W' | b'D')
            && b[1] == b'/'
            && b[2].is_ascii_digit()
        {
            hits += 1; // Android logcat
        }
    }
    hits >= 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_classification() {
        assert_eq!(classify("Bash", Some(&serde_json::json!({"command": "pytest -q"})), "").class, CLASS_TEST);
        assert_eq!(classify("Bash", Some(&serde_json::json!({"command": "git log -n 5"})), "").class, CLASS_GIT_LOG);
        assert_eq!(classify("Bash", Some(&serde_json::json!({"command": "git status"})), "").class, CLASS_GIT_STATUS);
        assert_eq!(classify("Bash", Some(&serde_json::json!({"command": "cargo build"})), "").class, CLASS_BUILD);
        assert_eq!(classify("Read", None, "whatever").class, CLASS_FILE_READ);
        assert_eq!(classify("mcp__files__read_file", None, "x").class, CLASS_FILE_READ);
    }

    #[test]
    fn content_sniffing() {
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(classify("Bash", None, diff).class, CLASS_GIT_DIFF);
        let json = r#"[{"a":1},{"a":2}]"#;
        assert_eq!(classify("Bash", None, json).class, CLASS_JSON);
        let html = "<!doctype html><html><body>x</body></html>";
        assert_eq!(classify("Bash", None, html).class, CLASS_HTML);
    }
}
