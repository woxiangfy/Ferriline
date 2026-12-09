//! 会话抽象：把「字节通道 + 多路复用」与「原生多流」统一成同一组操作。
//!
//! `tcp`/`tls`/`ws`/`wss`/`httpupgrade` 在字节通道上跑 yamux；
//! `quic` 用 quinn 原生双向流，不再套 mux（ADR-001）。
//! 上层（服务端的隧道转发、客户端的数据面）只依赖本 trait，不感知承载差异。

use std::fmt::Debug;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::Error;

/// 双向字节流（兼容 tokio 读写接口即可）
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

/// 逻辑流
pub type BoxStream = Box<dyn AsyncStream>;

/// 一条会话：可开流、可接入站流
#[async_trait]
pub trait Session: Send + Sync + Debug {
    /// 主动开一条流
    ///
    /// yamux 是惰性建流：拿到流后必须立刻写入，否则对端 accept 不到它。
    async fn open_stream(&self) -> Result<BoxStream, Error>;

    /// 接入站建立的新流
    async fn accept_stream(&self) -> Result<BoxStream, Error>;

    /// 关闭会话（幂等）
    async fn close(&self);
}
