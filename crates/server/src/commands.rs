//! 管理子命令实现（一域一文件）。
//!
//! 每个 `frl <域> <动作>` 的子命令只碰自己域的规则与表：客户端列表、接入点、设置项、
//! 隧道、定时规则、API 令牌、配置导入导出、管理员口令、数据库快照、服务管理、流量聚合、
//! GeoIP 库。参数解析与分发在 `cli.rs` 与 `main.rs`，这里只负责「写库 + 打印结果」。
//!
//! 拆文件的理由：原先 500+ 行单文件里七个域互相交叠，改一个域的子命令要滚过其余六个，
//! 而它们之间**没有共享状态**（只有 `Store` 与几个打印工具），是天然的分片边界。

mod admin;
mod api_token;
mod client;
mod config;
mod db;
mod endpoint;
mod geoip;
mod schedule;
mod service;
mod setting;
mod stats;
mod tunnel;

pub(super) use admin::admin_command;
pub(super) use api_token::api_token_command;
pub(super) use client::client_command;
pub(super) use config::config_command;
pub(super) use db::db_command;
pub(super) use endpoint::endpoint_command;
pub(super) use geoip::geoip_command;
pub(super) use schedule::schedule_command;
pub(super) use service::service_command;
pub(super) use setting::setting_command;
pub(super) use stats::stats_command;
pub(super) use tunnel::tunnel_command;
