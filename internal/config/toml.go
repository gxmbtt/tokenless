package config

import (
	"fmt"
	"strconv"
	"strings"
)

// parseTOML 解析 TOML 的受限子集：section、key=value、字符串、数字、布尔、数组与注释。
// 实现刻意保守：无法识别的值直接报错，避免“配置写错了却静默生效”。
func parseTOML(src string) (map[string]map[string]any, error) {
	doc := map[string]map[string]any{"": {}}
	section := ""
	lines := strings.Split(src, "\n")
	for i := 0; i < len(lines); i++ {
		line := stripComment(lines[i])
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		if strings.HasPrefix(line, "[") {
			if !strings.HasSuffix(line, "]") {
				return nil, fmt.Errorf("line %d: bad section header", i+1)
			}
			section = strings.TrimSpace(line[1 : len(line)-1])
			if section == "" {
				return nil, fmt.Errorf("line %d: empty section", i+1)
			}
			if _, ok := doc[section]; !ok {
				doc[section] = map[string]any{}
			}
			continue
		}
		eq := indexOutsideQuotes(line, '=')
		if eq < 0 {
			return nil, fmt.Errorf("line %d: expected key = value", i+1)
		}
		key := strings.TrimSpace(line[:eq])
		val := strings.TrimSpace(line[eq+1:])
		// 多行数组：方括号未闭合时继续拼接后续行。
		for strings.HasPrefix(val, "[") && !balancedBrackets(val) && i+1 < len(lines) {
			i++
			val += " " + strings.TrimSpace(stripComment(lines[i]))
		}
		parsed, err := parseValue(val)
		if err != nil {
			return nil, fmt.Errorf("line %d: %w", i+1, err)
		}
		doc[section][key] = parsed
	}
	return doc, nil
}

func stripComment(line string) string {
	inDouble, inSingle, escaped := false, false, false
	for i := 0; i < len(line); i++ {
		c := line[i]
		if escaped {
			escaped = false
			continue
		}
		switch c {
		case '\\':
			if inDouble {
				escaped = true
			}
		case '"':
			if !inSingle {
				inDouble = !inDouble
			}
		case '\'':
			if !inDouble {
				inSingle = !inSingle
			}
		case '#':
			if !inDouble && !inSingle {
				return line[:i]
			}
		}
	}
	return line
}

func indexOutsideQuotes(s string, target byte) int {
	inDouble, inSingle, escaped := false, false, false
	for i := 0; i < len(s); i++ {
		c := s[i]
		if escaped {
			escaped = false
			continue
		}
		switch c {
		case '\\':
			if inDouble {
				escaped = true
			}
		case '"':
			if !inSingle {
				inDouble = !inDouble
			}
		case '\'':
			if !inDouble {
				inSingle = !inSingle
			}
		default:
			if c == target && !inDouble && !inSingle {
				return i
			}
		}
	}
	return -1
}

func balancedBrackets(s string) bool {
	depth := 0
	inDouble, inSingle := false, false
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch c {
		case '"':
			if !inSingle {
				inDouble = !inDouble
			}
		case '\'':
			if !inDouble {
				inSingle = !inSingle
			}
		case '[':
			if !inDouble && !inSingle {
				depth++
			}
		case ']':
			if !inDouble && !inSingle {
				depth--
			}
		}
	}
	return depth <= 0
}

func parseValue(v string) (any, error) {
	if v == "" {
		return nil, fmt.Errorf("empty value")
	}
	switch v[0] {
	case '"':
		s, err := strconv.Unquote(v)
		if err != nil {
			return nil, fmt.Errorf("bad string: %w", err)
		}
		return s, nil
	case '\'':
		if len(v) < 2 || v[len(v)-1] != '\'' {
			return nil, fmt.Errorf("bad literal string")
		}
		return v[1 : len(v)-1], nil
	case '[':
		if !strings.HasSuffix(v, "]") {
			return nil, fmt.Errorf("unterminated array")
		}
		body := strings.TrimSpace(v[1 : len(v)-1])
		out := []any{}
		if body == "" {
			return out, nil
		}
		for _, part := range splitTopLevel(body) {
			part = strings.TrimSpace(part)
			if part == "" {
				continue
			}
			item, err := parseValue(part)
			if err != nil {
				return nil, err
			}
			out = append(out, item)
		}
		return out, nil
	}
	switch strings.ToLower(v) {
	case "true":
		return true, nil
	case "false":
		return false, nil
	}
	num := strings.ReplaceAll(v, "_", "")
	if n, err := strconv.ParseInt(num, 10, 64); err == nil {
		return n, nil
	}
	if f, err := strconv.ParseFloat(num, 64); err == nil {
		return f, nil
	}
	return nil, fmt.Errorf("unsupported value %q", v)
}

func splitTopLevel(s string) []string {
	parts := []string{}
	depth := 0
	inDouble, inSingle := false, false
	start := 0
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch c {
		case '"':
			if !inSingle {
				inDouble = !inDouble
			}
		case '\'':
			if !inDouble {
				inSingle = !inSingle
			}
		case '[', '{':
			if !inDouble && !inSingle {
				depth++
			}
		case ']', '}':
			if !inDouble && !inSingle {
				depth--
			}
		case ',':
			if !inDouble && !inSingle && depth == 0 {
				parts = append(parts, s[start:i])
				start = i + 1
			}
		}
	}
	parts = append(parts, s[start:])
	return parts
}
