//! 内置资源：宿主配置片段（adapters/）与黄金样本（fixtures/）。
//!
//! 用 `include_str!` 编进二进制，保证 `tokenless selftest` / `install` 在任何机器上
//! 都能直接工作，不依赖仓库目录。

/// 一个黄金样本。
pub struct Fixture {
    pub class: &'static str,
    pub name: &'static str,
    pub text: &'static str,
}

macro_rules! fixture {
    ($class:expr, $name:expr) => {
        Fixture {
            class: $class,
            name: $name,
            text: include_str!(concat!("../../../fixtures/", $name)),
        }
    };
}

/// 全部样本（按类别覆盖）。
pub static FIXTURES: &[Fixture] = &[
    fixture!("test", "test/pytest_fail.txt"),
    fixture!("build", "build/npm_build.txt"),
    fixture!("search-list", "search-list/rg_hits.txt"),
    fixture!("json", "json/api_response.json"),
    fixture!("csv", "csv/rows.csv"),
    fixture!("log", "log/app.log"),
    fixture!("html", "html/page.html"),
    fixture!("git-status", "git-status/large.txt"),
    fixture!("git-log", "git-log/long.txt"),
    fixture!("git-diff", "git-diff/large.diff"),
    fixture!("unknown", "unknown/sql.txt"),
];

/// OpenCode 插件源码。
pub const OPENCODE_PLUGIN: &str = include_str!("../../../adapters/opencode/tokenless.js");

/// dsh 插件文件（文件名 → 内容）。
pub static DSH_FILES: &[(&str, &str)] = &[
    (
        "package.json",
        include_str!("../../../adapters/dsh/package.json"),
    ),
    (
        "cordis.patch.yml",
        include_str!("../../../adapters/dsh/cordis.patch.yml"),
    ),
    ("index.js", include_str!("../../../adapters/dsh/index.js")),
];
