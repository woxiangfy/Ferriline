//! 在线会话注册表与并发配额。
//!
//! 写入方是 `bridge`（接入与会话收尾），读取方是 `tunnel`/`udp`（数据面开流与配额）
//! 和 `admin`（踢下线、改流上限）。因此它不属于承载握手逻辑，独立成模块，
//! 避免数据面反向依赖 `bridge` 的内部实现。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use frl_proto::msg::ConfigSync;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::store::{ClientRow, now_ms};

/// 在线会话信息（管理面 `/api/sessions` 展示）
#[derive(Debug, Clone)]
pub struct OnlineSession {
    pub session_id: u64,
    pub client_id: i64,
    pub client_name: String,
    pub carrier: String,
    pub peer: String,
    pub since_ms: i64,
}

/// 在线会话注册表
#[derive(Clone, Default)]
pub struct Registry {
    inner: Arc<Mutex<HashMap<u64, OnlineSession>>>,
    /// 每个客户端当前最新的会话；presence 写入以它为准
    latest: Arc<Mutex<HashMap<i64, u64>>>,
    /// 每个客户端当前会话的数据面句柄与控制面配置推送通道
    sessions: Arc<Mutex<HashMap<i64, SessionSlot>>>,
    /// 每个客户端当前在途的数据流数（含 UDP 会话），用于 `max_streams` 配额
    streams: Arc<StdMutex<HashMap<i64, usize>>>,
    next_id: Arc<AtomicU64>,
}

/// 已接入会话的句柄
#[derive(Clone)]
struct SessionSlot {
    /// 隧道转发用它在会话上开流
    session: Arc<dyn frl_transport::Session>,
    /// 配置热更新：由控制面循环取出后写回控制流
    config_tx: mpsc::Sender<ConfigSync>,
    /// 管理面踢下线用；取消后控制面循环立即收尾
    kick: CancellationToken,
    /// 该客户端生效的并发流上限（握手时合并，策略变更时由管理面更新）
    max_streams: Arc<AtomicUsize>,
}

/// 数据流配额槽：随转发任务结束自动归还
pub struct StreamSlot {
    streams: Arc<StdMutex<HashMap<i64, usize>>>,
    client_id: i64,
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut map = self.streams.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(count) = map.get_mut(&self.client_id) {
            *count -= 1;
        }
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry").finish_non_exhaustive()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn insert(
        &self,
        client: &ClientRow,
        carrier: &str,
        peer: &str,
        session: Arc<dyn frl_transport::Session>,
        config_tx: mpsc::Sender<ConfigSync>,
        max_streams: u32,
    ) -> (SessionGuard, CancellationToken) {
        let session_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let kick = CancellationToken::new();
        let info = OnlineSession {
            session_id,
            client_id: client.id,
            client_name: client.name.clone(),
            carrier: carrier.to_string(),
            peer: peer.to_string(),
            since_ms: now_ms(),
        };
        self.inner.lock().await.insert(session_id, info);
        self.latest.lock().await.insert(client.id, session_id);
        self.sessions.lock().await.insert(
            client.id,
            SessionSlot {
                session,
                config_tx,
                kick: kick.clone(),
                max_streams: Arc::new(AtomicUsize::new(max_streams as usize)),
            },
        );
        (
            SessionGuard {
                inner: Arc::clone(&self.inner),
                latest: Arc::clone(&self.latest),
                sessions: Arc::clone(&self.sessions),
                streams: Arc::clone(&self.streams),
                session_id,
                client_id: client.id,
                finished: false,
            },
            kick,
        )
    }

    /// 当前在线会话
    pub async fn snapshot(&self) -> Vec<OnlineSession> {
        self.inner.lock().await.values().cloned().collect()
    }

    /// 在线会话数
    pub async fn len(&self) -> usize {
        self.inner.lock().await.len()
    }

    /// 取客户端当前会话的句柄（客户端不在线时返回 `None`）
    pub async fn session_of(&self, client_id: i64) -> Option<Arc<dyn frl_transport::Session>> {
        self.sessions
            .lock()
            .await
            .get(&client_id)
            .map(|slot| Arc::clone(&slot.session))
    }

    /// 在线客户端列表（用于配置变更后广播）
    pub async fn client_ids(&self) -> Vec<i64> {
        self.sessions.lock().await.keys().cloned().collect()
    }

    /// 向在线客户端推送新的配置快照；通道满或会话已结束则丢弃（下次握手会带来最新快照）
    pub async fn push_config(&self, client_id: i64, sync: ConfigSync) -> bool {
        let tx = self
            .sessions
            .lock()
            .await
            .get(&client_id)
            .map(|slot| slot.config_tx.clone());
        match tx {
            Some(tx) => tx.send(sync).await.is_ok(),
            None => false,
        }
    }

    /// 主动踢下线（停用/删除客户端时用）
    ///
    /// 只取消会话令牌，由控制面循环自己收尾。**不能**改成 `session.close()`：
    /// yamux 的优雅关闭会等待所有流关闭，而控制流正被该循环持有，双方互等会让会话变僵尸
    /// （仍在注册表里计数，却不再响应）。
    pub async fn kick(&self, client_id: i64) -> bool {
        let kick = self
            .sessions
            .lock()
            .await
            .get(&client_id)
            .map(|slot| slot.kick.clone());
        match kick {
            Some(kick) => {
                kick.cancel();
                true
            }
            None => false,
        }
    }

    /// 更新某客户端生效的并发流上限（单客户端策略变更后调用）
    pub async fn set_max_streams(&self, client_id: i64, max_streams: u32) {
        let limit = self
            .sessions
            .lock()
            .await
            .get(&client_id)
            .map(|slot| Arc::clone(&slot.max_streams));
        if let Some(limit) = limit {
            limit.store(max_streams as usize, Ordering::Relaxed);
        }
    }

    /// 申请一条数据流配额；超出上限返回 `None`（调用方应关闭连接）
    pub async fn try_acquire_stream(
        &self,
        client_id: i64,
        fallback_max: u32,
    ) -> Option<StreamSlot> {
        let limit = match self.sessions.lock().await.get(&client_id) {
            Some(slot) => slot.max_streams.load(Ordering::Relaxed),
            None => fallback_max as usize,
        };
        let mut map = self.streams.lock().unwrap_or_else(|err| err.into_inner());
        let count = map.entry(client_id).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(StreamSlot {
            streams: Arc::clone(&self.streams),
            client_id,
        })
    }
}

/// 会话守卫：随会话结束自动从注册表移除
pub struct SessionGuard {
    inner: Arc<Mutex<HashMap<u64, OnlineSession>>>,
    latest: Arc<Mutex<HashMap<i64, u64>>>,
    sessions: Arc<Mutex<HashMap<i64, SessionSlot>>>,
    streams: Arc<StdMutex<HashMap<i64, usize>>>,
    session_id: u64,
    client_id: i64,
    /// `finish()` 已收尾，Drop 不必再补一刀
    finished: bool,
}

impl SessionGuard {
    /// 正常收尾：移除在线记录，并返回「是否仍是最新会话」
    ///
    /// 判断与清除在同一把锁内完成。若在这里只做 Drop 再回头 `is_latest`，
    /// Drop 里清掉 `latest` 会让判断永远为假，客户端就再也写不回离线。
    pub async fn finish(mut self) -> bool {
        self.finished = true;
        self.inner.lock().await.remove(&self.session_id);
        let mut latest = self.latest.lock().await;
        if latest.get(&self.client_id) == Some(&self.session_id) {
            latest.remove(&self.client_id);
            drop(latest);
            self.sessions.lock().await.remove(&self.client_id);
            // 会话已结束：残留的流计数一并清掉，避免下次接入继承脏配额
            self.streams
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .remove(&self.client_id);
            true
        } else {
            false
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let latest = Arc::clone(&self.latest);
        let sessions = Arc::clone(&self.sessions);
        let streams = Arc::clone(&self.streams);
        let session_id = self.session_id;
        let client_id = self.client_id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                inner.lock().await.remove(&session_id);
                let mut latest = latest.lock().await;
                // 只有自己仍是最新会话时才清掉指针，避免顶掉后来者
                if latest.get(&client_id) == Some(&session_id) {
                    latest.remove(&client_id);
                    drop(latest);
                    sessions.lock().await.remove(&client_id);
                    streams
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .remove(&client_id);
                }
            });
        }
    }
}
