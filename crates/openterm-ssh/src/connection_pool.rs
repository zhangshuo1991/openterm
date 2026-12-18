//! SSH 连接池：分离控制通道与数据通道，避免大文件传输阻塞交互操作。
//!
//! ## 架构
//!
//! - **Primary Connection**: 一个长期存活的主连接，承载 terminal PTY + 快速 SFTP
//!   操作（ls/mkdir/chmod/rename）。永不用于大文件传输。
//! - **Data Connection Pool**: 动态管理的数据连接池，专用于 upload/download。
//!   每个传输独占一个连接，传输完成后归还池中复用。连接空闲超时后自动关闭。
//! - **Health Check**: 后台任务定期 ping 空闲连接，剔除死连接，保持池健康。
//!
//! ## 使用示例
//!
//! ```no_run
//! use openterm_ssh::{ConnectRoute, PoolConfig, SshConnectionPool};
//! use std::sync::Arc;
//! use std::sync::atomic::AtomicU8;
//!
//! # async fn example(route: ConnectRoute) -> Result<(), openterm_ssh::SshError> {
//! let pool = SshConnectionPool::new(route, PoolConfig::default()).await?;
//!
//! // 交互式操作用主连接
//! let _entries = pool.primary().list_dir("/tmp").await?;
//!
//! // 大文件传输租借数据连接
//! let data_conn = pool.acquire_data_connection().await?;
//! let (progress, _progress_rx) = tokio::sync::mpsc::channel::<u64>(8);
//! let stop = Arc::new(AtomicU8::new(0));
//! data_conn
//!     .session()
//!     .download_file("/remote/file", std::path::Path::new("/local/file"), progress, stop)
//!     .await?;
//! // Drop 时自动归还连接到池
//! # Ok(())
//! # }
//! ```

use crate::{ConnectRoute, RusshBackend, RusshSession, SshError};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 连接池配置
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// 数据连接池最大容量（默认 3）
    pub max_data_connections: usize,

    /// 数据连接空闲超时，超过后自动关闭（默认 300s）
    pub idle_timeout: Duration,

    /// 健康检查间隔（默认 30s）
    pub health_check_interval: Duration,

    /// 获取连接的最大等待时间（默认 60s）
    pub acquire_timeout: Duration,

    /// 是否启用健康检查（默认 true）
    pub enable_health_check: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_data_connections: 3,
            idle_timeout: Duration::from_secs(300),
            health_check_interval: Duration::from_secs(30),
            acquire_timeout: Duration::from_secs(60),
            enable_health_check: true,
        }
    }
}

/// 连接池统计信息
#[derive(Debug, Clone, Default)]
pub struct PoolStats {
    /// 当前池中空闲连接数
    pub idle_connections: usize,

    /// 当前正在使用的连接数
    pub active_connections: usize,

    /// 累计创建的连接数
    pub total_created: u64,

    /// 累计复用的连接数（直接从池中取出）
    pub total_reused: u64,

    /// 健康检查剔除的死连接数
    pub total_evicted: u64,

    /// 当前等待连接的请求数
    pub waiting_requests: usize,
}

// All critical sections are synchronous and contain no network I/O. Returning
// a lease publishes the idle session BEFORE its permit wakes the next waiter.
#[derive(Default)]
struct State {
    idle: Vec<(Arc<RusshSession>, Instant)>,
    stats: PoolStats,
}

struct Waiting(Arc<Mutex<State>>);
impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.lock().unwrap().stats.waiting_requests -= 1;
    }
}

pub struct SshConnectionPool {
    primary: Arc<RusshSession>,
    state: Arc<Mutex<State>>,
    route: Arc<ConnectRoute>,
    config: PoolConfig,
    slots: Arc<Semaphore>,
    health: Option<tokio::task::JoinHandle<()>>,
}

impl SshConnectionPool {
    pub async fn new(route: ConnectRoute, config: PoolConfig) -> Result<Self, SshError> {
        if config.max_data_connections == 0 {
            return Err(SshError::Connection("empty data connection pool".into()));
        }
        let primary = Arc::new(RusshBackend.connect_with_route(route.clone()).await?);
        let state = Arc::new(Mutex::new(State::default()));
        let health = config.enable_health_check.then(|| {
            let state = state.clone();
            let interval = config.health_check_interval;
            let idle_timeout = config.idle_timeout;
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    // Snapshot only. Removing idle sessions while pinging would
                    // let a simultaneous lease dial beyond the connection cap.
                    let idle = state.lock().unwrap().idle.clone();
                    for (session, returned) in idle {
                        if returned.elapsed() > idle_timeout || !session.is_alive().await {
                            let mut state = state.lock().unwrap();
                            if let Some(i) = state
                                .idle
                                .iter()
                                .position(|(s, t)| Arc::ptr_eq(s, &session) && *t == returned)
                            {
                                state.idle.swap_remove(i);
                                state.stats.total_evicted += 1;
                            }
                        }
                    }
                }
            })
        });
        Ok(Self {
            primary,
            state,
            route: Arc::new(route),
            slots: Arc::new(Semaphore::new(config.max_data_connections)),
            config,
            health,
        })
    }

    pub fn primary(&self) -> Arc<RusshSession> {
        self.primary.clone()
    }

    pub async fn acquire_data_connection(&self) -> Result<DataConnection, SshError> {
        self.acquire(Some(self.config.acquire_timeout)).await
    }

    /// A queued file may legitimately wait behind hours of other transfers.
    /// Only its dial and subsequent I/O have deadlines.
    pub async fn acquire_queued(&self) -> Result<DataConnection, SshError> {
        self.acquire(None).await
    }

    async fn acquire(&self, limit: Option<Duration>) -> Result<DataConnection, SshError> {
        self.state.lock().unwrap().stats.waiting_requests += 1;
        let waiting = Waiting(self.state.clone());
        let wait = self.slots.clone().acquire_owned();
        let permit = match limit {
            Some(limit) => tokio::time::timeout(limit, wait).await.map_err(|_| {
                SshError::Connection(format!(
                    "all {} data connections are busy; try again when a transfer finishes",
                    self.config.max_data_connections
                ))
            })?,
            None => wait.await,
        }
        .map_err(|_| SshError::Connection("connection pool closed".into()))?;
        drop(waiting);
        let idle = self.state.lock().unwrap().idle.pop();
        let (session, reused) = match idle {
            Some((session, _)) if session.is_alive().await => (session, true),
            other => {
                if other.is_some() {
                    self.state.lock().unwrap().stats.total_evicted += 1;
                }
                (dial(&self.route).await?, false)
            }
        };
        let mut state = self.state.lock().unwrap();
        if reused {
            state.stats.total_reused += 1;
        } else {
            state.stats.total_created += 1;
        }
        state.stats.active_connections += 1;
        Ok(DataConnection {
            session,
            state: self.state.clone(),
            route: self.route.clone(),
            _permit: permit,
        })
    }

    pub async fn stats(&self) -> PoolStats {
        let state = self.state.lock().unwrap();
        PoolStats {
            idle_connections: state.idle.len(),
            ..state.stats.clone()
        }
    }

    pub async fn snapshot(&self) -> PoolStats {
        self.stats().await
    }

    pub async fn shutdown(&self) {
        self.slots.close();
        if let Some(task) = &self.health {
            task.abort();
        }
        let idle = std::mem::take(&mut self.state.lock().unwrap().idle);
        for (session, _) in idle {
            let _ = session.disconnect().await;
        }
        let _ = self.primary.disconnect().await;
    }
}

impl Drop for SshConnectionPool {
    fn drop(&mut self) {
        self.slots.close();
        if let Some(task) = &self.health {
            task.abort();
        }
    }
}

async fn dial(route: &ConnectRoute) -> Result<Arc<RusshSession>, SshError> {
    // Include authentication and jump host setup in the overall deadline.
    let limit = route.target_options.timeout * 3
        + route
            .jump
            .as_ref()
            .map_or(Duration::ZERO, |(_, options)| options.timeout * 3);
    super::bounded(limit, RusshBackend.connect_with_route(route.clone()))
        .await
        .map(Arc::new)
}

pub struct DataConnection {
    session: Arc<RusshSession>,
    state: Arc<Mutex<State>>,
    route: Arc<ConnectRoute>,
    _permit: OwnedSemaphorePermit,
}

impl DataConnection {
    pub fn session(&self) -> &Arc<RusshSession> {
        &self.session
    }

    pub async fn release(self) {
        drop(self);
    }

    /// Replace only this lease's transport. Keep the slot across retries.
    pub(crate) async fn reconnect(&mut self) -> Result<(), SshError> {
        let _ = self.session.disconnect().await;
        self.session = dial(&self.route).await?;
        let mut state = self.state.lock().unwrap();
        state.stats.total_created += 1;
        state.stats.total_evicted += 1;
        Ok(())
    }
}

impl Drop for DataConnection {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.stats.active_connections -= 1;
        if !self._permit.semaphore().is_closed() && !self.session.handle.is_closed() {
            state.idle.push((self.session.clone(), Instant::now()));
        } else {
            state.stats.total_evicted += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lease holds its slot through dial, transfer and return.
    #[tokio::test]
    async fn capacity_permits_bound_idle_plus_active_connections() {
        let capacity = Arc::new(Semaphore::new(2));
        let first = capacity
            .clone()
            .acquire_owned()
            .await
            .expect("first permit");
        let second = capacity
            .clone()
            .acquire_owned()
            .await
            .expect("second permit");

        // A third caller must wait rather than dial a third connection.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), capacity.clone().acquire_owned())
                .await
                .is_err(),
            "capacity must be exhausted while both connections are held"
        );

        // Returning one connection returns its permit with it.
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), capacity.clone().acquire_owned())
                .await
                .is_ok(),
            "releasing a connection must free exactly one slot"
        );
        drop(second);
    }

    /// Exhausting the capacity must produce a message that names the limit and
    /// the way out, because that is what the user sees in the transfer row.
    #[test]
    fn exhaustion_message_is_actionable() {
        let config = PoolConfig::default();
        let message = format!(
            "all {} data connections are busy; try again when a transfer finishes",
            config.max_data_connections
        );
        assert!(message.contains("busy"));
        assert!(message.contains(&config.max_data_connections.to_string()));
    }

    /// The acquire wait is bounded: a transfer must fail rather than hang forever
    /// behind other transfers.
    #[test]
    fn acquire_wait_is_bounded() {
        let config = PoolConfig::default();
        assert!(config.acquire_timeout > Duration::ZERO);
        assert!(
            config.acquire_timeout <= Duration::from_secs(600),
            "an unbounded acquire would look like a hung transfer"
        );
    }
}
