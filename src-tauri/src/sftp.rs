use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use russh_sftp::{
    client::{error::Error as SftpError, SftpSession},
    protocol::{FileType, StatusCode},
};
use serde::Serialize;
use tauri::ipc::Channel;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Mutex,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    remote_ops::{self, DeleteSummary, Eol, RemoteStat, SaveResult, Stamp, TextFile},
    ssh::pool::SshHandle,
    tree::{self, RemoteScan, Side, UploadCheck},
};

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
    /// An item of a folder transfer that was deliberately left out.
    Skipped { path: String, reason: String, count: u64 },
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

pub(crate) async fn open_sftp(handle: &SshHandle) -> Result<SftpSession> {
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

    /// Renames or moves. With `overwrite` a file may replace a file or link, never a folder.
    pub async fn rename(&self, session_id: &str, from: &str, to: &str, overwrite: bool) -> Result<()> {
        let entry = self.entry(session_id).await?;
        let sftp = &entry.session;
        let (from, to) = resolve(sftp, from, to).await?;
        if check_target(sftp, &from, &to, overwrite).await? {
            return tree::replace(sftp, &from, &to).await;
        }
        if let Err(error) = sftp.rename(from.as_str(), to.as_str()).await {
            let hint = if matches!(&error, SftpError::Status(status) if status.status_code == StatusCode::Failure) {
                " (다른 디스크(마운트)로는 이동하지 못할 수 있습니다. 복사한 뒤 원본을 지우세요)"
            } else {
                ""
            };
            return Err(error).with_context(|| format!("이름을 바꾸거나 옮기지 못했습니다: {from}{hint}"));
        }
        Ok(())
    }

    /// Copies a file or folder on the server by streaming it through this machine.
    pub async fn copy(
        self: &Arc<Self>,
        session_id: &str,
        from: String,
        to: String,
        overwrite: bool,
        on_event: Channel<TransferEvent>,
    ) -> Result<String> {
        let entry = self.entry(session_id).await?;
        self.spawn_transfer(session_id, on_event, move |cancel, on_event| async move {
            let sftp = open_sftp(&entry.handle).await?;
            let result = copy_remote(&sftp, &from, &to, overwrite, &cancel, &on_event).await;
            let _ = sftp.close().await;
            result
        })
        .await
    }

    pub async fn stat(&self, session_id: &str, path: &str) -> Result<RemoteStat> {
        remote_ops::stat(&self.entry(session_id).await?.session, path).await
    }

    pub async fn read_text(&self, session_id: &str, path: &str) -> Result<TextFile> {
        remote_ops::read_text(&self.entry(session_id).await?.session, path).await
    }

    pub async fn write_text(&self, session_id: &str, path: &str, text: &str, eol: Eol, expected: Stamp, force: bool) -> Result<SaveResult> {
        remote_ops::write_text(&self.entry(session_id).await?.session, path, text, eol, expected, force).await
    }

    /// Walking a large tree must not block listing, so it gets its own channel.
    pub async fn delete_scan(&self, session_id: &str, paths: Vec<String>) -> Result<DeleteSummary> {
        let sftp = open_sftp(&self.entry(session_id).await?.handle).await?;
        let summary = remote_ops::delete_scan(&sftp, &paths).await;
        let _ = sftp.close().await;
        summary
    }

    pub async fn delete(self: &Arc<Self>, session_id: &str, paths: Vec<String>, expected: u64, on_event: Channel<TransferEvent>) -> Result<String> {
        let entry = self.entry(session_id).await?;
        self.spawn_transfer(session_id, on_event, move |cancel, on_event| async move {
            let sftp = open_sftp(&entry.handle).await?;
            let result = remote_ops::delete(&sftp, &paths, expected, &cancel, &on_event).await;
            let _ = sftp.close().await;
            result
        })
        .await
    }

    pub async fn chmod(self: &Arc<Self>, session_id: &str, path: String, mode: u32, recursive: bool, on_event: Channel<TransferEvent>) -> Result<String> {
        let entry = self.entry(session_id).await?;
        self.spawn_transfer(session_id, on_event, move |cancel, on_event| async move {
            let sftp = open_sftp(&entry.handle).await?;
            let result = remote_ops::chmod(&sftp, &path, mode, recursive, &cancel, &on_event).await;
            let _ = sftp.close().await;
            result
        })
        .await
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
        merge: Option<Vec<String>>,
        on_event: Channel<TransferEvent>,
    ) -> Result<String> {
        check_upload_name(&remote)?;
        let entry = self.entry(session_id).await?;
        self.spawn_transfer(session_id, on_event, move |cancel, on_event| async move {
            upload_file(&entry.handle, Path::new(&local), &remote, overwrite, merge, &cancel, &on_event)
                .await
        })
        .await
    }

    pub async fn upload_check(&self, session_id: &str, local: String, remote: String) -> Result<UploadCheck> {
        check_upload_name(&remote)?;
        let entry = self.entry(session_id).await?;
        tree::upload_check(&entry.session, Path::new(&local), &remote).await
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

pub(crate) enum Outcome {
    Completed,
    Cancelled,
}

/// 같은 폴더에 만드는 고유한 임시 파일 경로. `<이름>.part`처럼 예측 가능한 이름을 쓰면
/// 사용자의 실제 파일을 잘라 버리거나 지울 수 있다.
pub(crate) fn local_part_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = format!(".{name}.{}.part", uuid::Uuid::new_v4().simple());
    path.with_file_name(temp)
}

/// An upload must name a new item inside a folder, never the folder itself.
fn check_upload_name(remote: &str) -> Result<()> {
    if remote.ends_with('/') || !tree::valid_remote_name(tree::split_remote(remote).1) {
        anyhow::bail!("올릴 수 없는 이름입니다: {remote}");
    }
    Ok(())
}

pub(crate) fn remote_sibling(path: &str, suffix: &str) -> String {
    let unique = uuid::Uuid::new_v4().simple();
    match path.rsplit_once('/') {
        Some((dir, name)) => format!("{dir}/.{name}.{unique}.{suffix}"),
        None => format!(".{path}.{unique}.{suffix}"),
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
        anyhow::bail!("같은 이름이 이미 있습니다: {}", local.display());
    }
    let sftp = open_sftp(handle).await?;
    let result = if sftp.metadata(remote).await.is_ok_and(|meta| meta.is_dir()) {
        download_folder(&sftp, remote, local, cancel, on_event).await
    } else {
        download_inner(&sftp, remote, local, cancel, on_event).await
    };
    let _ = sftp.close().await;
    result
}

async fn download_folder(
    sftp: &SftpSession,
    remote: &str,
    local: &Path,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let plan = tree::scan_remote(sftp, remote, RemoteScan::Download, cancel).await?;
    let source = Side::Remote(sftp, remote.to_string());
    tree::run(source, Side::Local(local.to_path_buf()), plan, false, cancel, on_event).await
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
    let metadata = source.metadata().await.ok();
    let total = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
    let mode = metadata.and_then(|m| m.permissions);

    let part = local_part_path(local);
    let mut target = tree::create_local(&part, mode.is_some())
        .await
        .with_context(|| format!("로컬 파일을 만들 수 없습니다: {}", part.display()))?;
    let copied = copy_file(&mut source, &mut target, total, cancel, on_event).await;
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
            if let Some(mode) = mode {
                if !tree::set_local_mode(&part, mode & 0o777).await {
                    tree::warn(on_event, local.display().to_string(), tree::MODE_WARNING);
                }
            }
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
    merge: Option<Vec<String>>,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let sftp = open_sftp(handle).await?;
    let result = upload_inner(&sftp, local, remote, overwrite, merge, cancel, on_event).await;
    let _ = sftp.close().await;
    result
}

async fn upload_inner(
    sftp: &SftpSession,
    local: &Path,
    remote: &str,
    overwrite: bool,
    merge: Option<Vec<String>>,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    if tokio::fs::metadata(local).await.is_ok_and(|meta| meta.is_dir()) {
        let plan = tree::scan_local(local, cancel).await?;
        // `merge` lists the files the user agreed to replace inside an existing folder.
        if let Some(replace) = merge {
            match tree::remote_type(sftp, remote).await? {
                Some(FileType::Dir) => {
                    let replace = replace.into_iter().collect();
                    return tree::merge_upload(sftp, local, remote, plan, replace, cancel, on_event).await;
                }
                Some(_) => anyhow::bail!("같은 이름의 파일이나 링크가 있습니다: {remote}"),
                None => {}
            }
        }
        let target = Side::Remote(sftp, remote.to_string());
        return tree::run(Side::Local(local.to_path_buf()), target, plan, false, cancel, on_event).await;
    }
    let exists = sftp.try_exists(remote).await.unwrap_or(false);
    if exists && sftp.symlink_metadata(remote).await.is_ok_and(|meta| meta.is_dir()) {
        anyhow::bail!("폴더는 덮어쓸 수 없습니다: {remote}");
    }
    if exists && !overwrite {
        anyhow::bail!("원격에 같은 이름의 파일이 이미 있습니다: {remote}");
    }
    let mut source = tokio::fs::File::open(local)
        .await
        .with_context(|| format!("로컬 파일을 열 수 없습니다: {}", local.display()))?;
    let metadata = source.metadata().await?;
    let total = metadata.len();
    let mode = tree::local_mode(&metadata);

    let kept = if exists { tree::replaced_mode(sftp, remote).await } else { None };
    let part = remote_sibling(remote, "part");
    let mut target = tree::create_remote(sftp, &part, mode.is_some() || exists)
        .await
        .with_context(|| format!("원격 파일을 만들 수 없습니다: {part}"))?;
    let copied = copy_file(&mut source, &mut target, total, cancel, on_event).await;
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
            if let Some(mode) = kept.or(mode.map(|mode| mode & 0o777)) {
                if !tree::set_remote_mode(sftp, &part, mode).await {
                    tree::warn(on_event, remote.to_string(), tree::MODE_WARNING);
                }
            }
            let renamed = if exists {
                tree::replace(sftp, &part, remote).await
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

/// Canonicalizes both parents so that "into itself" and "already exists" checks are reliable.
/// The names themselves stay unresolved: a symlink is moved as a link.
async fn resolve(sftp: &SftpSession, from: &str, to: &str) -> Result<(String, String)> {
    let mut resolved = Vec::with_capacity(2);
    for path in [from, to] {
        let (parent, name) = tree::split_remote(path);
        if !tree::valid_remote_name(name) {
            anyhow::bail!("올바르지 않은 이름입니다: {path}");
        }
        let parent = sftp
            .canonicalize(parent)
            .await
            .with_context(|| format!("폴더를 확인하지 못했습니다: {parent}"))?;
        resolved.push(tree::join_remote(&parent, name));
    }
    let to = resolved.pop().unwrap_or_default();
    let from = resolved.pop().unwrap_or_default();
    Ok((from, to))
}

/// Returns whether an existing target has to be replaced.
async fn check_target(sftp: &SftpSession, from: &str, to: &str, overwrite: bool) -> Result<bool> {
    if from == to {
        anyhow::bail!("원본과 대상이 같습니다: {from}");
    }
    let source = sftp
        .symlink_metadata(from)
        .await
        .with_context(|| format!("원본을 확인할 수 없습니다: {from}"))?;
    if source.is_dir() && tree::is_same_or_descendant(to, from) {
        anyhow::bail!("폴더를 자기 자신이나 그 하위 폴더로 복사하거나 옮길 수 없습니다: {from}");
    }
    if !tree::remote_exists(sftp, to).await? {
        return Ok(false);
    }
    if !overwrite {
        anyhow::bail!("같은 이름이 이미 있습니다: {to}");
    }
    let target = sftp
        .symlink_metadata(to)
        .await
        .with_context(|| format!("대상을 확인할 수 없습니다: {to}"))?;
    if !tree::overwrite_allowed(source.is_dir(), target.file_type()) {
        anyhow::bail!("폴더는 덮어쓸 수 없습니다: {to}");
    }
    Ok(true)
}

async fn copy_remote(
    sftp: &SftpSession,
    from: &str,
    to: &str,
    overwrite: bool,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let (from, to) = resolve(sftp, from, to).await?;
    check_target(sftp, &from, &to, overwrite).await?;
    let plan = tree::scan_remote(sftp, &from, RemoteScan::Copy, cancel).await?;
    tree::run(Side::Remote(sftp, from), Side::Remote(sftp, to), plan, overwrite, cancel, on_event).await
}

/// Progress over one transfer, which may span many files.
pub(crate) struct Meter {
    done: u64,
    total: u64,
    last_report: Instant,
}

impl Meter {
    /// Takes a file that will not be transferred out of the total.
    /// Progress counted in items instead of bytes.
    pub(crate) fn add(&mut self, count: u64, on_event: &Channel<TransferEvent>) {
        self.done += count;
        if self.last_report.elapsed() >= PROGRESS_INTERVAL {
            self.report(on_event);
        }
    }

    pub(crate) fn forget(&mut self, bytes: u64, on_event: &Channel<TransferEvent>) {
        self.total = self.total.saturating_sub(bytes);
        if self.last_report.elapsed() >= PROGRESS_INTERVAL {
            self.report(on_event);
        }
    }

    pub(crate) fn new(total: u64) -> Self {
        Self { done: 0, total, last_report: Instant::now() }
    }

    pub(crate) fn report(&mut self, on_event: &Channel<TransferEvent>) {
        let _ = on_event.send(TransferEvent::Progress { done: self.done, total: self.total.max(self.done) });
        self.last_report = Instant::now();
    }
}

/// A single-file transfer with its own `Started` and final progress events.
async fn copy_file<R, W>(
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
    let mut meter = Meter::new(total);
    let outcome = copy_stream(source, target, &mut meter, cancel, on_event).await?;
    if matches!(outcome, Outcome::Completed) {
        meter.report(on_event);
    }
    Ok(outcome)
}

pub(crate) async fn copy_stream<R, W>(
    source: &mut R,
    target: &mut W,
    meter: &mut Meter,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; CHUNK_BYTES];
    loop {
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let read = tokio::select! {
            _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
            result = source.read(&mut buffer) => result.context("읽는 중 오류가 발생했습니다")?,
        };
        if read == 0 {
            return Ok(Outcome::Completed);
        }
        target
            .write_all(&buffer[..read])
            .await
            .context("쓰는 중 오류가 발생했습니다")?;
        meter.done += read as u64;
        if meter.last_report.elapsed() >= PROGRESS_INTERVAL {
            meter.report(on_event);
        }
    }
}
