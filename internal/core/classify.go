package core

import (
	"encoding/json"
	"path/filepath"
	"strings"
)

// ClassFileRead 表示文件正文读取，不属于压缩目标（设计文档 1.2）。
const ClassFileRead = "file-read"

// Classification 是分类结果。
type Classification struct {
	Class   string
	Command string
	Level   int
}

var fileReadTools = map[string]bool{
	"read": true, "read_file": true, "readfile": true, "readfiles": true,
	"read_multiple_files": true, "cat": true, "view": true, "bat": true,
	"notebookread": true, "get_file_contents": true, "get_file_text": true,
}

var searchTools = map[string]bool{
	"grep": true, "glob": true, "search": true, "find": true, "ripgrep": true,
	"file_search": true, "codebase_search": true, "list_files": true, "search_files": true,
	"grep_search": true, "semantic_search": true, "codesearch": true,
}

// Classify 综合工具名、命令与内容做分类。
func Classify(tool string, input json.RawMessage, text string) Classification {
	t := normalizeToolName(tool)
	if fileReadTools[t] {
		return Classification{Class: ClassFileRead}
	}
	cmd := extractCommand(input)
	class := classifyCommand(cmd)
	if class == "" {
		if searchTools[t] {
			class = ClassSearchList
		} else {
			class = classifyContent(text)
		}
	}
	return Classification{Class: class, Command: cmd, Level: classDefaultLevel(class)}
}

func normalizeToolName(tool string) string {
	t := strings.ToLower(strings.TrimSpace(tool))
	if i := strings.LastIndex(t, "__"); i >= 0 && strings.HasPrefix(t, "mcp") {
		t = t[i+2:]
	}
	t = strings.ReplaceAll(t, "-", "_")
	return t
}

func extractCommand(input json.RawMessage) string {
	if len(input) == 0 {
		return ""
	}
	var m map[string]any
	if err := json.Unmarshal(input, &m); err != nil {
		return ""
	}
	for _, key := range []string{"command", "cmd", "script", "shell_command"} {
		v, ok := m[key]
		if !ok {
			continue
		}
		switch val := v.(type) {
		case string:
			return val
		case []any:
			parts := make([]string, 0, len(val))
			for _, p := range val {
				if s, ok := p.(string); ok {
					parts = append(parts, s)
				}
			}
			return strings.Join(parts, " ")
		}
	}
	return ""
}

// classifyCommand 只看命令名与子命令，不做 shell 解析。
func classifyCommand(cmd string) string {
	fields := strings.Fields(cmd)
	for len(fields) > 0 {
		f := fields[0]
		if (strings.Contains(f, "=") && !strings.HasPrefix(f, "-")) || f == "sudo" || f == "env" || f == "time" || f == "nohup" || f == "command" {
			fields = fields[1:]
			continue
		}
		break
	}
	if len(fields) == 0 {
		return ""
	}
	base := filepath.Base(fields[0])
	rest := fields[1:]
	has := func(word string) bool {
		for _, r := range rest {
			if r == word {
				return true
			}
		}
		return false
	}

	switch base {
	case "git":
		sub := gitSubcommand(rest)
		switch sub {
		case "status":
			return ClassGitStatus
		case "log", "shortlog", "reflog":
			return ClassGitLog
		case "diff", "show", "format-patch":
			return ClassGitDiff
		case "ls-files", "grep":
			return ClassSearchList
		}
		return ""
	case "pytest", "jest", "vitest", "mocha", "phpunit", "rspec", "ctest", "karma", "ava", "tap", "tox", "nose2":
		return ClassTest
	case "go":
		switch {
		case has("test"), has("bench"):
			return ClassTest
		case has("build"), has("install"):
			return ClassBuild
		}
		return ""
	case "cargo":
		switch {
		case has("test"), has("nextest"), has("bench"):
			return ClassTest
		case has("build"), has("check"), has("clippy"), has("install"):
			return ClassBuild
		}
		return ""
	case "npm", "pnpm", "yarn", "bun":
		switch {
		case has("test"), has("t"):
			return ClassTest
		case has("build"), has("install"), has("add"), has("ci"), has("i"):
			return ClassBuild
		}
		return ""
	case "npx", "pnpx", "bunx":
		switch {
		case has("jest"), has("vitest"), has("mocha"):
			return ClassTest
		case has("tsc"), has("webpack"), has("vite"), has("esbuild"):
			return ClassBuild
		}
		return ""
	case "python", "python3", "py":
		if has("-m") && (has("pytest") || has("unittest")) {
			return ClassTest
		}
		return ""
	case "make", "cmake", "ninja", "gradle", "gradlew", "mvn", "mvnw", "tsc", "webpack", "vite",
		"esbuild", "rollup", "gcc", "g++", "clang", "clang++", "rustc", "dotnet", "msbuild", "bazel", "ant":
		return ClassBuild
	case "docker":
		if has("build") || has("compose") {
			return ClassBuild
		}
		return ""
	case "rg", "grep", "egrep", "fgrep", "ag", "ack", "fd", "fdfind", "find", "ls", "tree", "locate", "which":
		return ClassSearchList
	case "jq":
		return ClassJSON
	case "cat", "head", "tail", "less", "more", "bat", "view", "nvim", "vim", "nano":
		return ClassFileRead
	}
	return ""
}

func gitSubcommand(rest []string) string {
	skipWithValue := map[string]bool{"-C": true, "-c": true, "--git-dir": true, "--work-tree": true, "--namespace": true}
	for i := 0; i < len(rest); i++ {
		a := rest[i]
		if skipWithValue[a] {
			i++
			continue
		}
		if strings.HasPrefix(a, "-") {
			continue
		}
		return a
	}
	return ""
}

// classifyContent 只看前 8KB，避免大输出全量解析。
func classifyContent(text string) string {
	if text == "" {
		return ClassUnknown
	}
	head := text
	if len(head) > 8192 {
		head = head[:8192]
	}
	trimmed := strings.TrimSpace(head)
	if trimmed == "" {
		return ClassUnknown
	}
	if (trimmed[0] == '{' || trimmed[0] == '[') && json.Valid([]byte(trimmed)) {
		return ClassJSON
	}
	lower := strings.ToLower(head)
	if strings.Contains(lower, "<!doctype html") || strings.Contains(lower, "<html") {
		return ClassHTML
	}
	if strings.Contains(head, "diff --git ") ||
		(strings.Contains(head, "\n--- ") && strings.Contains(head, "\n+++ ") && strings.Contains(head, "\n@@ ")) {
		return ClassGitDiff
	}
	lines := splitLines(head)
	if gitStatusSniff(lines) {
		return ClassGitStatus
	}
	if searchSniff(lines) {
		return ClassSearchList
	}
	if csvSniff(lines) {
		return ClassCSV
	}
	if testSniff(lower, lines) {
		return ClassTest
	}
	if buildSniff(lower) {
		return ClassBuild
	}
	if logSniff(lines) {
		return ClassLog
	}
	return ClassUnknown
}

func gitStatusSniff(lines []string) bool {
	if len(lines) == 0 {
		return false
	}
	first := lines[0]
	if strings.HasPrefix(first, "On branch ") || strings.HasPrefix(first, "HEAD detached") ||
		strings.HasPrefix(first, "Your branch is") || strings.HasPrefix(first, "nothing to commit") ||
		strings.HasPrefix(first, "Changes not staged") || strings.HasPrefix(first, "Changes to be committed") {
		return true
	}
	sig := 0
	for _, l := range lines {
		if len(l) >= 3 && (l[0] == ' ' || l[0] == 'M' || l[0] == 'A' || l[0] == 'D' || l[0] == 'R' || l[0] == '?' || l[0] == 'U') && l[1] != ' ' {
			sig++
		}
	}
	return sig >= 3 && strings.Contains(strings.Join(lines, "\n"), "Changes")
}

func searchSniff(lines []string) bool {
	if len(lines) < 5 {
		return false
	}
	hits, pathOnly := 0, 0
	for _, l := range lines {
		if l == "" {
			continue
		}
		// path:line:content 或 path:line
		if i := strings.IndexByte(l, ':'); i > 0 {
			rest := l[i+1:]
			digits := 0
			for digits < len(rest) && rest[digits] >= '0' && rest[digits] <= '9' {
				digits++
			}
			if digits > 0 && (digits == len(rest) || rest[digits] == ':') && looksLikePath(l[:i]) {
				hits++
				continue
			}
		}
		if looksLikePath(l) && !strings.Contains(l, " ") {
			pathOnly++
		}
	}
	return hits >= 5 || (hits >= 2 && pathOnly >= 5) || pathOnly >= 10
}

func looksLikePath(s string) bool {
	if s == "" || strings.ContainsAny(s, " <>|\"'") {
		return false
	}
	if !strings.Contains(s, ".") && !strings.Contains(s, "/") {
		return false
	}
	return strings.Contains(s, "/") || strings.Contains(s, ".") && !strings.HasPrefix(s, "http")
}

func csvSniff(lines []string) bool {
	if len(lines) < 3 {
		return false
	}
	want := strings.Count(lines[0], ",")
	if want < 2 {
		return false
	}
	same := 0
	for _, l := range lines {
		if strings.Count(l, ",") == want {
			same++
		}
	}
	return same >= len(lines)*3/4 && !strings.Contains(lines[0], "{")
}

func testSniff(lower string, lines []string) bool {
	markers := []string{
		"test suites:", "tests:", "=== run", "--- fail", "passed", "failed", "assertionerror",
		"traceback (most recent", "test files", "snapshots:", "✓", "✗",
	}
	hits := 0
	for _, m := range markers {
		if strings.Contains(lower, m) {
			hits++
		}
	}
	if hits >= 2 {
		return true
	}
	for _, l := range lines {
		if strings.HasPrefix(l, "ok  ") && strings.Contains(l, "\t") {
			return true
		}
	}
	return false
}

func buildSniff(lower string) bool {
	markers := []string{
		"compiling ", "building ", "linking ", "webpack ", "vite v", "npm warn", "npm http",
		"successfully built", "build succeeded", "build success", "make[", "cmake", "gradle", "maven",
		"downloading ", "installing ", "collecting ", "created wheel",
	}
	hits := 0
	for _, m := range markers {
		if strings.Contains(lower, m) {
			hits++
		}
	}
	return hits >= 2
}

func logSniff(lines []string) bool {
	if len(lines) < 3 {
		return false
	}
	hits := 0
	for _, l := range lines {
		t := strings.TrimSpace(l)
		if t == "" {
			continue
		}
		if len(t) > 10 && t[0] >= '0' && t[0] <= '9' && (t[4] == '-' || t[4] == '/') {
			hits++
			continue
		}
		if strings.HasPrefix(t, "[INFO") || strings.HasPrefix(t, "[WARN") || strings.HasPrefix(t, "[ERROR") ||
			strings.HasPrefix(t, "[DEBUG") || strings.HasPrefix(t, "INFO ") || strings.HasPrefix(t, "WARN ") ||
			strings.HasPrefix(t, "ERROR ") || strings.HasPrefix(t, "DEBUG ") {
			hits++
			continue
		}
		if len(t) > 6 && (t[0] == 'E' || t[0] == 'I' || t[0] == 'W' || t[0] == 'D') && t[1] == '/' && t[2] >= '0' && t[2] <= '9' {
			hits++ // Android logcat
		}
	}
	return hits >= 3
}
