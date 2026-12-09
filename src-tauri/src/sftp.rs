use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use russh_sftp::{client::SftpSession, protocol::FileType};
use serde::Serialize;
use tauri::ipc::Channel;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Mutex,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::ssh::pool::SshHandle;

const CHUNK_BYTES: usize = 128 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Serialize, Clone, Copy, Debug)]
#[serde(rename_all = "camelCase")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEntry {
    pub name: String,
    /// 원격 경로는 항상 `/`로 이어 붙인 POSIX 경로다. Windows의 `std::path`를 쓰지 않는다.
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    /// 수정 시각(유닉스 초). 서버가 알려 주지 않으면 없다.
    pub modified: Option<u64>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SftpOpened {
    pub session_id: String,
    pub home: String,
}

#[cfg_attr(test, derive(serde::Deserialize))]
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TransferEvent {
    Started { total: u64 },
    Progress { done: u64, total: u64 },
    Completed,
    Failed { message: String },
    Cancelled,
}

#[derive(Clone)]
struct SftpEntry {
    /// 목록 조회와 파일 조작용. 전송 중에도 막히지 않도록 전송은 별도 채널을 쓴다.
    session: Arc<SftpSession>,
    handle: SshHandle,
}

struct Transfer {
    session_id: String,
    cancel: CancellationToken,
}

#[derive(Default)]
pub struct SftpManager {
    sessions: Mutex<HashMap<String, SftpEntry>>,
    transfers: Mutex<HashMap<String, Transfer>>,
}

async fn open_sftp(handle: &SshHandle) -> Result<SftpSession> {
    let channel = timeout(OPEN_TIMEOUT, handle.channel_open_session())
        .await
        .context("SFTP 채널 열기가 시간 초과되었습니다")?
        .context("SFTP 채널을 열지 못했습니다")?;
    timeout(OPEN_TIMEOUT, channel.request_subsystem(true, "sftp"))
        .await
        .context("SFTP 요청이 시간 초과되었습니다")?
        .context("서버가 SFTP를 지원하지 않습니다")?;
    timeout(OPEN_TIMEOUT, SftpSession::new(channel.into_stream()))
        .await
        .context("SFTP 세션 시작이 시간 초과되었습니다")?
        .context("SFTP 세션을 시작하지 못했습니다")
}

impl SftpManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn open(&self, handle: SshHandle) -> Result<SftpOpened> {
        let session = open_sftp(&handle).await?;
        let home = session
            .canonicalize(".")
            .await
            .context("홈 디렉터리를 확인하지 못했습니다")?;
        let session_id = uuid::Uuid::new_v4().to_string();
        self.sessions.lock().await.insert(
            session_id.clone(),
            SftpEntry {
                session: Arc::new(session),
                handle,
            },
        );
        Ok(SftpOpened { session_id, home })
    }

    async fn entry(&self, session_id: &str) -> Result<SftpEntry> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .context("SFTP 세션을 찾을 수 없습니다")
    }

    pub async fn list(&self, session_id: &str, path: &str) -> Result<Vec<RemoteEntry>> {
        let entry = self.entry(session_id).await?;
        let mut entries: Vec<RemoteEntry> = entry
            .session
            .read_dir(path)
            .await
            .with_context(|| format!("디렉터리를 읽지 못했습니다: {path}"))?
            .map(|item| {
                let metadata = item.metadata();
                RemoteEntry {
                    name: item.file_name(),
                    path: item.path(),
                    kind: match item.file_type() {
                        FileType::Dir => EntryKind::Dir,
                        FileType::File => EntryKind::File,
                        FileType::Symlink => EntryKind::Symlink,
                        FileType::Other => EntryKind::Other,
                    },
                    size: metadata.len(),
                    modified: metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|elapsed| elapsed.as_secs()),
                }
            })
            .collect();
        // 폴더를 먼저, 그다음 이름순(대소문자 무시).
        entries.sort_by(|a, b| {
            let a_dir = matches!(a.kind, EntryKind::Dir);
            let b_dir = matches!(b.kind, EntryKind::Dir);
            b_dir
                .cmp(&a_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    pub async fn mkdir(&self, session_id: &str, path: &str) -> Result<()> {
        let entry = self.entry(session_id).await?;
        entry
            .session
            .create_dir(path)
            .await
            .with_context(|| format!("폴더를 만들지 못했습니다: {path}"))
    }

    pub async fn rename(&self, session_id: &str, from: &str, to: &str) -> Result<()> {
        let entry = self.entry(session_id).await?;
        entry
            .session
            .rename(from, to)
            .await
            .with_context(|| format!("이름을 바꾸지 못했습니다: {from}"))
    }

    /// 파일 또는 빈 디렉터리를 지운다. 비어 있지 않은 디렉터리는 서버가 거부한다.
    /// 재귀 삭제는 심볼릭 링크 처리와 확인 절차가 필요해서 아직 지원하지 않는다.
    pub async fn remove(&self, session_id: &str, path: &str, is_dir: bool) -> Result<()> {
        let entry = self.entry(session_id).await?;
        let result = if is_dir {
            entry.session.remove_dir(path).await
        } else {
            entry.session.remove_file(path).await
        };
        result.with_context(|| format!("삭제하지 못했습니다: {path}"))
    }

    pub async fn close(&self, session_id: &str) {
        let cancelled: Vec<CancellationToken> = {
            let mut transfers = self.transfers.lock().await;
            let ids: Vec<String> = transfers
                .iter()
                .filter(|(_, transfer)| transfer.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter()
                .filter_map(|id| transfers.remove(id))
                .map(|transfer| transfer.cancel)
                .collect()
        };
        for token in cancelled {
            token.cancel();
        }
        if let Some(entry) = self.sessions.lock().await.remove(session_id) {
            let _ = entry.session.close().await;
        }
    }

    pub async fn cancel(&self, transfer_id: &str) {
        if let Some(transfer) = self.transfers.lock().await.get(transfer_id) {
            transfer.cancel.cancel();
        }
    }

    pub async fn download(
        self: &Arc<Self>,
        session_id: &str,
        remote: String,
        local: String,
        overwrite: bool,
        on_event: Channel<TransferEvent>,
    ) -> Result<String> {
        let entry = self.entry(session_id).await?;
        self.spawn_transfer(session_id, on_event, move |cancel, on_event| async move {
            download_file(&entry.handle, &remote, Path::new(&local), overwrite, &cancel, &on_event)
                .await
        })
        .await
    }

    pub async fn upload(
        self: &Arc<Self>,
        session_id: &str,
        local: String,
        remote: String,
        overwrite: bool,
        on_event: Channel<TransferEvent>,
    ) -> Result<String> {
        let entry = self.entry(session_id).await?;
        self.spawn_transfer(session_id, on_event, move |cancel, on_event| async move {
            upload_file(&entry.handle, Path::new(&local), &remote, overwrite, &cancel, &on_event)
                .await
        })
        .await
    }

    async fn spawn_transfer<F, Fut>(
        self: &Arc<Self>,
        session_id: &str,
        on_event: Channel<TransferEvent>,
        work: F,
    ) -> Result<String>
    where
        F: FnOnce(CancellationToken, Channel<TransferEvent>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Outcome>> + Send + 'static,
    {
        let transfer_id = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        self.transfers.lock().await.insert(
            transfer_id.clone(),
            Transfer {
                session_id: session_id.to_owned(),
                cancel: cancel.clone(),
            },
        );

        let manager = Arc::clone(self);
        let id = transfer_id.clone();
        tauri::async_runtime::spawn(async move {
            let event = match work(cancel, on_event.clone()).await {
                Ok(Outcome::Completed) => TransferEvent::Completed,
                Ok(Outcome::Cancelled) => TransferEvent::Cancelled,
                Err(error) => TransferEvent::Failed {
                    message: format!("{error:#}"),
                },
            };
            manager.transfers.lock().await.remove(&id);
            let _ = on_event.send(event);
        });
        Ok(transfer_id)
    }
}

enum Outcome {
    Completed,
    Cancelled,
}

/// 같은 폴더에 만드는 고유한 임시 파일 경로. `<이름>.part`처럼 예측 가능한 이름을 쓰면
/// 사용자의 실제 파일을 잘라 버리거나 지울 수 있다.
fn local_part_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = format!(".{name}.{}.part", uuid::Uuid::new_v4().simple());
    path.with_file_name(temp)
}

fn remote_sibling(path: &str, suffix: &str) -> String {
    let unique = uuid::Uuid::new_v4().simple();
    match path.rsplit_once('/') {
        Some((dir, name)) => format!("{dir}/.{name}.{unique}.{suffix}"),
        None => format!(".{path}.{unique}.{suffix}"),
    }
}

/// 원격의 기존 파일을 안전하게 `part`로 교체한다. 실패하면 원본이 그대로 남는다.
async fn replace_remote(sftp: &SftpSession, part: &str, remote: &str) -> Result<()> {
    // posix-rename은 대상을 원자적으로 덮어쓴다. 서버가 지원하지 않을 때만 대체 경로를 쓴다.
    if sftp.posix_rename(part, remote).await? {
        return Ok(());
    }
    let backup = remote_sibling(remote, "bak");
    sftp.rename(remote, backup.as_str())
        .await
        .context("기존 원격 파일을 옮기지 못했습니다")?;
    match sftp.rename(part, remote).await {
        Ok(()) => {
            let _ = sftp.remove_file(backup.as_str()).await;
            Ok(())
        }
        Err(error) => {
            let _ = sftp.rename(backup.as_str(), remote).await;
            Err(error).context("업로드한 파일로 교체하지 못해 원본을 복구했습니다")
        }
    }
}

async fn download_file(
    handle: &SshHandle,
    remote: &str,
    local: &Path,
    overwrite: bool,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    if !overwrite && tokio::fs::try_exists(local).await? {
        anyhow::bail!("같은 이름의 파일이 이미 있습니다: {}", local.display());
    }
    let sftp = open_sftp(handle).await?;
    let result = download_inner(&sftp, remote, local, cancel, on_event).await;
    let _ = sftp.close().await;
    result
}

async fn download_inner(
    sftp: &SftpSession,
    remote: &str,
    local: &Path,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let mut source = sftp
        .open(remote)
        .await
        .with_context(|| format!("원격 파일을 열 수 없습니다: {remote}"))?;
    let total = source.metadata().await.map(|m| m.len()).unwrap_or(0);

    let part = local_part_path(local);
    let mut target = tokio::fs::File::create(&part)
        .await
        .with_context(|| format!("로컬 파일을 만들 수 없습니다: {}", part.display()))?;
    let copied = copy_stream(&mut source, &mut target, total, cancel, on_event).await;
    let outcome = match copied {
        Ok(Outcome::Completed) => target
            .flush()
            .await
            .map(|()| Outcome::Completed)
            .map_err(anyhow::Error::from),
        other => other,
    };
    drop(target);
    let _ = source.close().await;

    match outcome {
        Ok(Outcome::Completed) => {
            // std의 rename은 Windows에서도 기존 파일을 덮어쓰므로 먼저 지울 필요가 없다.
            // 지우고 rename이 실패하면 원본을 잃는다.
            if let Err(error) = tokio::fs::rename(&part, local).await {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(error).with_context(|| {
                    format!("다운로드한 파일 이름을 바꾸지 못했습니다: {}", local.display())
                });
            }
            Ok(Outcome::Completed)
        }
        other => {
            let _ = tokio::fs::remove_file(&part).await;
            other
        }
    }
}

async fn upload_file(
    handle: &SshHandle,
    local: &Path,
    remote: &str,
    overwrite: bool,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let sftp = open_sftp(handle).await?;
    let result = upload_inner(&sftp, local, remote, overwrite, cancel, on_event).await;
    let _ = sftp.close().await;
    result
}

async fn upload_inner(
    sftp: &SftpSession,
    local: &Path,
    remote: &str,
    overwrite: bool,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    // Dropped items can be folders; only files are supported, so fail before touching the server.
    if tokio::fs::metadata(local).await.is_ok_and(|meta| meta.is_dir()) {
        anyhow::bail!("폴더는 업로드할 수 없습니다. 파일만 올릴 수 있습니다: {}", local.display());
    }
    let exists = sftp.try_exists(remote).await.unwrap_or(false);
    if exists && !overwrite {
        anyhow::bail!("원격에 같은 이름의 파일이 이미 있습니다: {remote}");
    }
    let mut source = tokio::fs::File::open(local)
        .await
        .with_context(|| format!("로컬 파일을 열 수 없습니다: {}", local.display()))?;
    let total = source.metadata().await?.len();

    let part = remote_sibling(remote, "part");
    let mut target = sftp
        .create(part.as_str())
        .await
        .with_context(|| format!("원격 파일을 만들 수 없습니다: {part}"))?;
    let copied = copy_stream(&mut source, &mut target, total, cancel, on_event).await;
    let outcome = match copied {
        Ok(Outcome::Completed) => target
            .flush()
            .await
            .map(|()| Outcome::Completed)
            .map_err(anyhow::Error::from),
        other => other,
    };
    let _ = target.close().await;

    match outcome {
        Ok(Outcome::Completed) => {
            let renamed = if exists {
                replace_remote(sftp, &part, remote).await
            } else {
                sftp.rename(part.as_str(), remote)
                    .await
                    .with_context(|| format!("업로드한 파일 이름을 바꾸지 못했습니다: {remote}"))
            };
            if let Err(error) = renamed {
                let _ = sftp.remove_file(part.as_str()).await;
                return Err(error);
            }
            Ok(Outcome::Completed)
        }
        other => {
            let _ = sftp.remove_file(part.as_str()).await;
            other
        }
    }
}

async fn copy_stream<R, W>(
    source: &mut R,
    target: &mut W,
    total: u64,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let _ = on_event.send(TransferEvent::Started { total });
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut done: u64 = 0;
    let mut last_report = Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let read = tokio::select! {
            _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
            result = source.read(&mut buffer) => result.context("읽는 중 오류가 발생했습니다")?,
        };
        if read == 0 {
            let _ = on_event.send(TransferEvent::Progress { done, total: total.max(done) });
            return Ok(Outcome::Completed);
        }
        target
            .write_all(&buffer[..read])
            .await
            .context("쓰는 중 오류가 발생했습니다")?;
        done += read as u64;
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            let _ = on_event.send(TransferEvent::Progress { done, total: total.max(done) });
            last_report = Instant::now();
        }
    }
}
