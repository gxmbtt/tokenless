// Package tokenless 只承载仓库内可分发资源的嵌入入口（宿主配置模板与黄金样本）。
package tokenless

import "embed"

// Assets 内含 adapters/（各宿主配置与插件模板）与 fixtures/（黄金样本）。
//
//go:embed all:adapters all:fixtures
var Assets embed.FS
