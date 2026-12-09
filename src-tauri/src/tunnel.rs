use std::{
    collections::HashMap,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use russh::client::Handle;
use tauri::{AppHandle, Emitter};
use tokio::{
    io::{copy_bidirectional, AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{watch, Mutex, RwLock},
    time::MissedTickBehavior,
};
use tokio_util::sync::CancellationToken;

use crate::{
    model::{AuthType, ConnectionState, ProjectConfig, ProjectStatus, TunnelConfig, TunnelStatsSnapshot},
    ssh::connect::{connect_authenticated, ClientHandler, ConnectError, HostKeyPolicy},
    storage::{get_secret, ConfigStore},
};

/// Live counters for one listening local port. Written by the accept/forward tasks, read by `stats`.
pub struct TunnelStats {
    tunnel_id: String,
    name: String,
    local: String,
    remote: String,
    listening: AtomicBool,
    active: AtomicU32,
    total: AtomicU64,
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
    /// Millis of the last time the target accepted a channel (0 = never).
    last_ok_at: AtomicU64,
    /// Last failure to reach the target through the live session, with its time.
    last_error: StdMutex<Option<(u64, String)>>,
}

impl TunnelStats {
    /// Records whether the target could be reached. A later success clears the failure state.
    fn record(&self, result: std::result::Result<(), String>) {
        let now = now_millis();
        match result {
            Ok(()) => self.last_ok_at.store(now, Ordering::Relaxed),
            Err(message) => {
                let message: String = message.chars().take(200).collect();
                if let Ok(mut slot) = self.last_error.lock() {
                    *slot = Some((now, message));
                }
            }
        }
    }

    fn new(tunnel: &TunnelConfig) -> Self {
        Self {
            tunnel_id: tunnel.id.clone(),
            name: tunnel.name.clone(),
            local: format!("{}:{}", tunnel.local_host, tunnel.local_port),
            remote: format!("{}:{}", tunnel.remote_host, tunnel.remote_port),
            listening: AtomicBool::new(false),
            active: AtomicU32::new(0),
            total: AtomicU64::new(0),
            bytes_up: AtomicU64::new(0),
            bytes_down: AtomicU64::new(0),
            last_ok_at: AtomicU64::new(0),
            last_error: StdMutex::new(None),
        }
    }
}

/// Counters of the current run of a project. Replaced when the project starts again.
struct ProjectStats {
    started_at: u64,
    tunnels: Vec<Arc<TunnelStats>>,
    /// The live SSH session; whether it is up is derived on demand so there is no flag to keep in sync.
    live: watch::Receiver<LiveSession>,
}

/// Marks a port as listening for as long as its accept loop lives, however the loop ends.
struct ListeningGuard(Arc<TunnelStats>);

impl ListeningGuard {
    fn new(stats: Arc<TunnelStats>) -> Self {
        stats.listening.store(true, Ordering::Relaxed);
        Self(stats)
    }
}

impl Drop for ListeningGuard {
    fn drop(&mut self) {
        self.0.listening.store(false, Ordering::Relaxed);
    }
}

struct ActiveGuard(Arc<TunnelStats>);

impl ActiveGuard {
    fn new(stats: Arc<TunnelStats>) -> Self {
        stats.total.fetch_add(1, Ordering::Relaxed);
        stats.active.fetch_add(1, Ordering::Relaxed);
        Self(stats)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Counts bytes passing through the local side: reads are upload, writes are download.
struct Counted<'a> {
    inner: &'a mut TcpStream,
    stats: &'a TunnelStats,
}

impl AsyncRead for Counted<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut *self.inner).poll_read(cx, buf);
        if poll.is_ready() {
            let read = buf.filled().len().saturating_sub(before) as u64;
            self.stats.bytes_up.fetch_add(read, Ordering::Relaxed);
        }
        poll
    }
}

impl AsyncWrite for Counted<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut *self.inner).poll_write(cx, data);
        if let Poll::Ready(Ok(written)) = &poll {
            self.stats.bytes_down.fetch_add(*written as u64, Ordering::Relaxed);
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

pub struct TunnelManager {
    runtimes: Mutex<HashMap<String, CancellationToken>>,
    statuses: RwLock<HashMap<String, ProjectStatus>>,
    // A std mutex is enough: it only guards lookups and swaps and is never held across an await.
    stats: StdMutex<HashMap<String, Arc<ProjectStats>>>,
}

impl TunnelManager {
    pub fn new() -> Self {
        Self {
            runtimes: Mutex::new(HashMap::new()),
            statuses: RwLock::new(HashMap::new()),
            stats: StdMutex::new(HashMap::new()),
        }
    }

    /// Opens one short channel to every distinct target through the live session and records the result.
    /// User-triggered only: a bare TCP connect can count as a connection error on some servers.
    pub async fn probe(&self, project_id: &str) -> std::result::Result<Vec<TunnelStatsSnapshot>, String> {
        let run = self
            .stats
            .lock()
            .ok()
            .and_then(|map| map.get(project_id).cloned())
            .ok_or_else(|| "실행 중인 프로젝트가 아닙니다".to_owned())?;
        let current = run.live.borrow().clone();
        let Some((session, cycle)) = current.filter(|(handle, _)| !handle.is_closed()) else {
            return Err("SSH 세션이 연결되어 있지 않습니다".into());
        };

        // One probe per distinct target; the result applies to every tunnel that uses it.
        let mut groups: Vec<(String, Vec<Arc<TunnelStats>>)> = Vec::new();
        for tunnel in &run.tunnels {
            match groups.iter_mut().find(|(remote, _)| *remote == tunnel.remote) {
                Some((_, members)) => members.push(Arc::clone(tunnel)),
                None => groups.push((tunnel.remote.clone(), vec![Arc::clone(tunnel)])),
            }
        }
        let mut tasks = tokio::task::JoinSet::new();
        for (remote, members) in groups {
            let Some((host, port)) = remote.rsplit_once(':').and_then(|(host, port)| Some((host.to_owned(), port.parse::<u32>().ok()?))) else {
                continue;
            };
            let session = Arc::clone(&session);
            let cycle = cycle.clone();
            tasks.spawn(async move {
                let opened = tokio::select! {
                    _ = cycle.cancelled() => return,
                    result = tokio::time::timeout(
                        Duration::from_secs(8),
                        session.channel_open_direct_tcpip(host, port, "127.0.0.1".to_owned(), 0),
                    ) => result,
                };
                let outcome = match opened {
                    Ok(Ok(channel)) => {
                        let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
                        Ok(())
                    }
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("응답 없음(8초)".to_owned()),
                };
                for member in members {
                    member.record(outcome.clone());
                }
            });
        }
        while tasks.join_next().await.is_some() {}
        Ok(self.stats(project_id))
    }

    pub fn stats(&self, project_id: &str) -> Vec<TunnelStatsSnapshot> {
        let Some(run) = self.stats.lock().ok().and_then(|map| map.get(project_id).cloned()) else {
            return Vec::new();
        };
        let sampled_at = now_millis();
        let session_up = run
            .live
            .borrow()
            .as_ref()
            .is_some_and(|(handle, _)| !handle.is_closed());
        run.tunnels
            .iter()
            .map(|tunnel| {
                let error = tunnel.last_error.lock().ok().and_then(|slot| slot.clone());
                TunnelStatsSnapshot {
                tunnel_id: tunnel.tunnel_id.clone(),
                name: tunnel.name.clone(),
                local: tunnel.local.clone(),
                remote: tunnel.remote.clone(),
                listening: tunnel.listening.load(Ordering::Relaxed),
                active: tunnel.active.load(Ordering::Relaxed),
                total: tunnel.total.load(Ordering::Relaxed),
                bytes_up: tunnel.bytes_up.load(Ordering::Relaxed),
                bytes_down: tunnel.bytes_down.load(Ordering::Relaxed),
                run_started_at: run.started_at,
                sampled_at,
                session_up,
                last_ok_at: tunnel.last_ok_at.load(Ordering::Relaxed),
                last_error_at: error.as_ref().map_or(0, |(at, _)| *at),
                last_error: error.map(|(_, message)| message),
                }
            })
            .collect()
    }

    pub async fn start(
        self: &Arc<Self>,
        app: AppHandle,
        store: Arc<StdMutex<ConfigStore>>,
        project: ProjectConfig,
    ) -> Result<()> {
        let mut runtimes = self.runtimes.lock().await;
        if runtimes.contains_key(&project.id) {
            anyhow::bail!("이미 실행 중인 프로젝트입니다");
        }

        let secret = get_secret(&project.id, project.bastion.auth_type)?;
        if project.bastion.auth_type == AuthType::Password && secret.is_none() {
            anyhow::bail!("저장된 SSH 비밀번호가 없습니다. 프로젝트를 저장한 뒤 다시 연결하세요");
        }

        let cancel = CancellationToken::new();
        runtimes.insert(project.id.clone(), cancel.clone());
        drop(runtimes);

        let manager = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            run_project(
                Arc::clone(&manager),
                app.clone(),
                store,
                project.clone(),
                secret,
                cancel,
            )
            .await;
            manager.runtimes.lock().await.remove(&project.id);
        });
        Ok(())
    }

    pub async fn stop(&self, app: &AppHandle, project_id: &str) {
        if let Some(cancel) = self.runtimes.lock().await.get(project_id) {
            cancel.cancel();
        }
        self.set_status(
            app,
            ProjectStatus::stopped(project_id.to_owned()),
        )
        .await;
    }

    pub async fn statuses(&self, project_ids: &[String]) -> Vec<ProjectStatus> {
        let statuses = self.statuses.read().await;
        project_ids
            .iter()
            .map(|id| {
                statuses
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| ProjectStatus::stopped(id.clone()))
            })
            .collect()
    }

    async fn set_status(&self, app: &AppHandle, status: ProjectStatus) {
        self.statuses
            .write()
            .await
            .insert(status.project_id.clone(), status.clone());
        let _ = app.emit("tunnel-status", status);
    }
}

type LiveSession = Option<(Arc<Handle<ClientHandler>>, CancellationToken)>;

/// A connection that stayed up this long counts as healthy, so the next failure starts the backoff over.
const STABLE_AFTER: Duration = Duration::from_secs(60);
const PING_TIMEOUT: Duration = Duration::from_secs(10);
const PING_MAX_FAILURES: u32 = 2;
/// How long a local client waits for the tunnel to come back before its connection is closed.
const SESSION_WAIT: Duration = Duration::from_secs(10);

/// Exponential backoff in seconds: base, 2x, 4x ... capped at max(base, 60).
fn backoff_secs(base: u64, attempt: u32) -> u64 {
    let base = base.max(1);
    let exponent = attempt.saturating_sub(1).min(16);
    base.saturating_mul(1u64 << exponent).min(base.max(60))
}

/// Backoff with +-20% jitter so several projects do not hammer the server in lockstep.
fn backoff_delay(base: u64, attempt: u32) -> Duration {
    let jitter = u64::from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
            % 41,
    );
    Duration::from_millis(backoff_secs(base, attempt) * 1000 * (80 + jitter) / 100)
}

async fn run_project(
    manager: Arc<TunnelManager>,
    app: AppHandle,
    store: Arc<StdMutex<ConfigStore>>,
    project: ProjectConfig,
    secret: Option<String>,
    cancel: CancellationToken,
) {
    let fail = |message: String| ProjectStatus {
        project_id: project.id.clone(),
        state: ConnectionState::Error,
        message,
        retry_count: 0,
        connected_since: None,
    };

    let enabled: Vec<_> = project
        .tunnels
        .iter()
        .filter(|tunnel| tunnel.enabled)
        .cloned()
        .collect();
    if enabled.is_empty() {
        manager.set_status(&app, fail("활성화된 터널이 없습니다".into())).await;
        return;
    }

    // Bind once for the whole run so local ports stay open while the SSH session reconnects.
    // A port that cannot be bound is a configuration problem, so nothing starts.
    if let Ok(mut map) = manager.stats.lock() {
        map.remove(&project.id);
    }
    let mut listeners = Vec::with_capacity(enabled.len());
    for tunnel in enabled {
        let address = format!("{}:{}", tunnel.local_host, tunnel.local_port);
        match TcpListener::bind(&address).await {
            Ok(listener) => listeners.push((listener, tunnel)),
            Err(error) => {
                manager
                    .set_status(&app, fail(format!("로컬 포트를 열 수 없습니다: {address} ({error})")))
                    .await;
                return;
            }
        }
    }

    let (live_tx, live_rx) = watch::channel::<LiveSession>(None);
    // Stops the accept loops however this function returns.
    let run_cancel = cancel.child_token();
    let _stop_listeners = run_cancel.clone().drop_guard();
    let tunnel_count = listeners.len();
    let run_stats = Arc::new(ProjectStats {
        started_at: now_millis(),
        tunnels: listeners.iter().map(|(_, tunnel)| Arc::new(TunnelStats::new(tunnel))).collect(),
        live: live_rx.clone(),
    });
    if let Ok(mut map) = manager.stats.lock() {
        map.insert(project.id.clone(), Arc::clone(&run_stats));
    }
    for ((listener, tunnel), stats) in listeners.into_iter().zip(run_stats.tunnels.iter().cloned()) {
        let rx = live_rx.clone();
        let token = run_cancel.clone();
        tauri::async_runtime::spawn(async move {
            accept_connections(listener, tunnel, stats, rx, token).await;
        });
    }

    let mut retry_count = 0;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let state = if retry_count == 0 {
            ConnectionState::Connecting
        } else {
            ConnectionState::Retrying
        };
        manager
            .set_status(
                &app,
                ProjectStatus {
                    project_id: project.id.clone(),
                    state,
                    message: format!("{}:{}에 연결 중", project.bastion.host, project.bastion.port),
                    retry_count,
                    connected_since: None,
                },
            )
            .await;

        let mut connected_at = None;
        let result = connect_and_forward(
            &manager,
            &app,
            &project,
            secret.as_deref(),
            retry_count,
            tunnel_count,
            &cancel,
            &store,
            &live_tx,
            &mut connected_at,
        )
        .await;
        if cancel.is_cancelled() {
            break;
        }
        if connected_at.is_some_and(|since: Instant| since.elapsed() >= STABLE_AFTER) {
            retry_count = 0;
        }
        retry_count += 1;

        let (message, retryable) = match result {
            Ok(()) => ("SSH 연결이 종료되었습니다".to_owned(), true),
            Err(error) => {
                // Host key and credential problems do not fix themselves; retrying would keep
                // talking to a suspicious server or risk locking the account.
                let retryable = error
                    .downcast_ref::<ConnectError>()
                    .is_none_or(ConnectError::is_retryable);
                (format!("{error:#}"), retryable)
            }
        };
        let retrying = project.auto_reconnect && retryable;
        // stop() may have landed after the check above; do not overwrite its Stopped status.
        if cancel.is_cancelled() {
            break;
        }
        manager
            .set_status(
                &app,
                ProjectStatus {
                    project_id: project.id.clone(),
                    state: if retrying {
                        ConnectionState::Retrying
                    } else {
                        ConnectionState::Error
                    },
                    message,
                    retry_count,
                    connected_since: None,
                },
            )
            .await;
        if !retrying {
            return;
        }
        if cancel.is_cancelled() {
            break;
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(backoff_delay(project.retry_interval_secs, retry_count)) => {}
        }
    }

    manager
        .set_status(&app, ProjectStatus::stopped(project.id))
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn connect_and_forward(
    manager: &Arc<TunnelManager>,
    app: &AppHandle,
    project: &ProjectConfig,
    secret: Option<&str>,
    retry_count: u32,
    tunnel_count: usize,
    cancel: &CancellationToken,
    store: &Arc<StdMutex<ConfigStore>>,
    live: &watch::Sender<LiveSession>,
    connected_at: &mut Option<Instant>,
) -> Result<()> {
    // Race the handshake against stop so a slow server cannot keep a stopped project alive.
    let connected = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        result = connect_authenticated(store, &project.id, secret, HostKeyPolicy::AutoAccept) => result?,
    };
    let session = Arc::new(connected);
    let cycle = cancel.child_token();
    live.send_replace(Some((Arc::clone(&session), cycle.clone())));
    *connected_at = Some(Instant::now());

    manager
        .set_status(
            app,
            ProjectStatus {
                project_id: project.id.clone(),
                state: ConnectionState::Connected,
                message: format!(
                    "{}개 터널 연결됨 · {}@{}",
                    tunnel_count, project.bastion.username, project.bastion.host
                ),
                retry_count,
                connected_since: Some(now_millis()),
            },
        )
        .await;

    let result = async {
        let mut interval = tokio::time::interval(Duration::from_secs(
            project.health_check_interval_secs.max(3),
        ));
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        interval.tick().await;
        let mut failures = 0;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = interval.tick() => {
                    if session.is_closed() {
                        anyhow::bail!("SSH 연결이 끊어졌습니다");
                    }
                    // Awaiting the ping inside the arm would block cancellation, so race it too.
                    let ping = tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        result = tokio::time::timeout(PING_TIMEOUT, session.send_ping()) => result,
                    };
                    match ping {
                        Ok(Ok(())) => failures = 0,
                        _ => {
                            failures += 1;
                            if failures >= PING_MAX_FAILURES {
                                anyhow::bail!("SSH 상태 확인에 {failures}회 연속 실패했습니다");
                            }
                        }
                    }
                }
            }
        }
    }
    .await;

    // Every exit path ends the cycle so in-flight forwards and the dead session are dropped.
    cycle.cancel();
    live.send_replace(None);
    result
}

async fn accept_connections(
    listener: TcpListener,
    tunnel: TunnelConfig,
    stats: Arc<TunnelStats>,
    live: watch::Receiver<LiveSession>,
    cancel: CancellationToken,
) {
    let _listening = ListeningGuard::new(Arc::clone(&stats));
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => return,
            result = listener.accept() => result,
        };
        let (local, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                // Transient errors (for example too many open files) must not end the tunnel.
                eprintln!("[{}] accept failed: {error}", tunnel.name);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let live = live.clone();
        let tunnel = tunnel.clone();
        let cancel = cancel.clone();
        let stats = Arc::clone(&stats);
        tauri::async_runtime::spawn(async move {
            forward(local, peer, tunnel, stats, live, cancel).await;
        });
    }
}

async fn forward(
    mut local: TcpStream,
    peer: SocketAddr,
    tunnel: TunnelConfig,
    stats: Arc<TunnelStats>,
    mut live: watch::Receiver<LiveSession>,
    cancel: CancellationToken,
) {
    // While the SSH session is down, hold the client briefly instead of refusing it.
    let current = tokio::select! {
        _ = cancel.cancelled() => return,
        waited = tokio::time::timeout(
            SESSION_WAIT,
            live.wait_for(|state| state.as_ref().is_some_and(|(handle, _)| !handle.is_closed())),
        ) => match waited {
            Ok(Ok(state)) => (*state).clone(),
            _ => return,
        },
    };
    let Some((session, cycle)) = current else {
        return;
    };

    let opened = tokio::select! {
        _ = cycle.cancelled() => return,
        result = session.channel_open_direct_tcpip(
            tunnel.remote_host.clone(),
            tunnel.remote_port.into(),
            peer.ip().to_string(),
            peer.port().into(),
        ) => result,
    };
    match opened {
        Ok(channel) => {
            stats.record(Ok(()));
            let mut remote = channel.into_stream();
            // Only connections that actually got a channel count as active.
            let _active = ActiveGuard::new(Arc::clone(&stats));
            let mut counted = Counted { inner: &mut local, stats: &stats };
            tokio::select! {
                _ = cycle.cancelled() => {}
                _ = copy_bidirectional(&mut counted, &mut remote) => {}
            }
        }
        Err(error) => {
            // A dead session also fails here; that is a reconnect, not a problem with the target.
            if !cycle.is_cancelled() && !session.is_closed() {
                stats.record(Err(error.to_string()));
            }
            eprintln!(
                "[{}] channel open failed to {}:{}: {error}",
                tunnel.name, tunnel.remote_host, tunnel.remote_port
            );
        }
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let steps: Vec<u64> = (1..=7).map(|attempt| backoff_secs(5, attempt)).collect();
        assert_eq!(steps, [5, 10, 20, 40, 60, 60, 60]);
    }

    #[test]
    fn backoff_respects_a_long_user_interval() {
        assert_eq!(backoff_secs(120, 1), 120);
        assert_eq!(backoff_secs(120, 5), 120);
    }

    #[test]
    fn backoff_handles_zero_and_huge_attempts() {
        assert_eq!(backoff_secs(0, 0), 1);
        assert_eq!(backoff_secs(5, u32::MAX), 60);
    }

    fn sample_stats() -> TunnelStats {
        TunnelStats::new(&TunnelConfig {
            id: "t".into(),
            name: "t".into(),
            local_host: "127.0.0.1".into(),
            local_port: 1,
            remote_host: "h".into(),
            remote_port: 2,
            enabled: true,
            ssh: None,
        })
    }

    #[test]
    fn record_keeps_the_latest_outcome_and_truncates_errors() {
        let stats = sample_stats();
        stats.record(Err("x".repeat(500)));
        let (error_at, message) = stats.last_error.lock().unwrap().clone().unwrap();
        assert_eq!(message.chars().count(), 200);
        assert_eq!(stats.last_ok_at.load(Ordering::Relaxed), 0);
        stats.record(Ok(()));
        assert!(stats.last_ok_at.load(Ordering::Relaxed) >= error_at);
    }

    #[tokio::test]
    async fn counted_tallies_up_and_down_bytes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let stats = TunnelStats::new(&TunnelConfig {
            id: "t".into(),
            name: "t".into(),
            local_host: "127.0.0.1".into(),
            local_port: 1,
            remote_host: "h".into(),
            remote_port: 2,
            enabled: true,
            ssh: None,
        });

        client.write_all(&[7u8; 1000]).await.unwrap();
        let mut counted = Counted { inner: &mut server, stats: &stats };
        let mut buf = [0u8; 1000];
        counted.read_exact(&mut buf).await.unwrap();
        counted.write_all(&[1u8; 300]).await.unwrap();
        let mut back = [0u8; 300];
        client.read_exact(&mut back).await.unwrap();

        assert_eq!(stats.bytes_up.load(Ordering::Relaxed), 1000);
        assert_eq!(stats.bytes_down.load(Ordering::Relaxed), 300);
    }

    #[test]
    fn jitter_stays_within_twenty_percent() {
        for _ in 0..50 {
            let millis = backoff_delay(10, 1).as_millis();
            assert!((8_000..=12_000).contains(&millis), "{millis}");
        }
    }

    /// Drives the real accept/forward path against a live sshd: bytes and connections must be counted,
    /// and a target that refuses the channel must be recorded as an error.
    #[tokio::test]
    #[ignore]
    async fn forward_path_counts_traffic_and_records_target_errors() {
        use crate::{
            e2e_test::{env, project_input, temp_dir},
            storage::ConfigStore,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(StdMutex::new(ConfigStore::in_dir(dir.join("data"))));
        let mut input = project_input(None);
        input.tunnels[0].remote_port = env("E2E_PORT").parse().unwrap();
        let project = store.lock().unwrap().save_project(input).unwrap();
        let good = project.tunnels[0].clone();
        let mut bad = good.clone();
        bad.remote_port = 1;

        let session = connect_authenticated(&store, &project.id, None, HostKeyPolicy::AutoAccept)
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let (_live_tx, live_rx) = watch::channel::<LiveSession>(Some((Arc::new(session), cancel.child_token())));

        let mut addresses = Vec::new();
        let mut all_stats = Vec::new();
        for tunnel in [good, bad] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            addresses.push(listener.local_addr().unwrap());
            let stats = Arc::new(TunnelStats::new(&tunnel));
            all_stats.push(Arc::clone(&stats));
            tokio::spawn(accept_connections(listener, tunnel, stats, live_rx.clone(), cancel.clone()));
        }

        // Reachable target: sshd sends its banner (download) and we send ours (upload).
        let mut client = TcpStream::connect(addresses[0]).await.unwrap();
        let mut banner = [0u8; 8];
        tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut banner)).await.unwrap().unwrap();
        assert_eq!(&banner[..4], b"SSH-");
        client.write_all(b"SSH-2.0-probe\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let good_stats = &all_stats[0];
        assert!(good_stats.listening.load(Ordering::Relaxed));
        assert_eq!(good_stats.total.load(Ordering::Relaxed), 1);
        assert_eq!(good_stats.active.load(Ordering::Relaxed), 1);
        assert!(good_stats.bytes_down.load(Ordering::Relaxed) >= 8);
        assert!(good_stats.bytes_up.load(Ordering::Relaxed) >= 15);
        assert!(good_stats.last_ok_at.load(Ordering::Relaxed) > 0);
        drop(client);
        for _ in 0..50 {
            if good_stats.active.load(Ordering::Relaxed) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(good_stats.active.load(Ordering::Relaxed), 0);

        // Refused target: the channel cannot be opened, which must show up as an error.
        let _ = TcpStream::connect(addresses[1]).await.unwrap();
        let bad_stats = &all_stats[1];
        for _ in 0..50 {
            if bad_stats.last_error.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(bad_stats.last_error.lock().unwrap().is_some(), "refused target was not recorded");
        assert_eq!(bad_stats.last_ok_at.load(Ordering::Relaxed), 0);
        cancel.cancel();
    }
}
