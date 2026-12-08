//! GitFlow Manager 库入口：供集成测试与二进制共同使用。
pub mod app;
pub mod db;
pub mod delete;
mod delete_selection;
pub mod diag;
pub mod error;
pub mod gate;
pub mod git;
pub mod identity;
pub mod merge;
mod merge_selection;
pub mod model;
pub mod native_window;
pub mod porcelain;
pub mod process;
pub mod sched;
pub mod service;
pub mod tx;
