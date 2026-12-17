//! tokenless 内核。
//!
//! 分层：`config`（策略）→ `classify`（类别）→ `compress`（分级压缩）→
//! `guard`（不变量）→ `engine`（净收益门控 + stash + stats）。
//!
//! 设计原则：确定性（无网络、无模型、无随机）、失败即放行、只处理当前这一条结果。

pub mod classify;
pub mod compress;
pub mod config;
pub mod engine;
pub mod guard;
pub mod hook;
pub mod hosts;
pub mod mcp;
pub mod stash;
pub mod stats;
pub mod timeutil;
pub mod tokens;
pub mod types;
pub mod util;

pub use engine::Engine;
pub use types::*;
