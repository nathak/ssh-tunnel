//! Recursive copy of a file tree between the local disk and an SFTP server.
//!
//! Used for folder upload, folder download and remote copy. The source is scanned completely
//! before anything is written, the copy is built under a hidden temporary name next to the
//! destination, and only then renamed into place. Existing destinations are never overwritten.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use russh_sftp::{
    client::{error::Error as SftpError, SftpSession},
    protocol::{FileAttributes, FileType, OpenFlags, StatusCode},
};
use tauri::ipc::Channel;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::sftp::{copy_stream, local_part_path, remote_sibling, Meter, Outcome, TransferEvent};

/// Bounds against a hostile or broken server that returns directories forever.
const MAX_ENTRIES: usize = 200_000;
const MAX_DEPTH: usize = 64;
/// Skipped items reported one by one; the rest is only counted.
const MAX_SKIP_REPORTS: usize = 20;
/// Cleanup on a dead connection must not keep a transfer "running" for hours.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MODE_WARNING: &str = "권한을 원본과 같게 맞추지 못했습니다";

/// Creates a new local file, readable by the owner only when `restrict` is set.
pub(crate) async fn create_local(path: &Path, restrict: bool) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if restrict {
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = restrict;
    options.open(path).await
}

pub(crate) async fn create_remote(
    sftp: &SftpSession,
    path: &str,
    restrict: bool,
) -> Result<russh_sftp::client::fs::File, SftpError> {
    let flags = OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE;
    let attrs = FileAttributes { permissions: restrict.then_some(0o600), ..FileAttributes::empty() };
    sftp.open_with_flags_and_attributes(path, flags, attrs).await
}

/// Windows has no POSIX modes, so there is nothing to fail there.
pub(crate) async fn set_local_mode(path: &Path, mode: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await.is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        true
    }
}

pub(crate) async fn set_remote_mode(sftp: &SftpSession, path: &str, mode: u32) -> bool {
    let attrs = FileAttributes { permissions: Some(mode), ..FileAttributes::empty() };
    sftp.set_metadata(path, attrs).await.is_ok()
}

pub(crate) fn warn(on_event: &Channel<TransferEvent>, path: String, reason: &str) {
    let _ = on_event.send(TransferEvent::Skipped { path, reason: reason.into(), count: 1 });
}

pub fn valid_remote_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// Whether a name (possibly supplied by the server) is safe to create on the local disk.
pub fn local_name_ok(name: &str, windows: bool) -> bool {
    if !valid_remote_name(name) || name.contains(['\\', ':']) || name.chars().any(|c| (c as u32) < 0x20) {
        return false;
    }
    if !windows {
        return true;
    }
    if name.contains(['<', '>', '"', '|', '?', '*']) || name.ends_with(['.', ' ']) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.ends_with(|c: char| c.is_ascii_digit());
    !numbered && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
}

fn local_target_name(name: &str) -> bool {
    local_name_ok(name, cfg!(windows))
}

pub fn is_same_or_descendant(dir: &str, source: &str) -> bool {
    let source = source.trim_end_matches('/');
    dir.trim_end_matches('/') == source || dir.starts_with(&format!("{source}/"))
}

pub fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn split_remote(path: &str) -> (&str, &str) {
    let trimmed = if path.len() > 1 { path.trim_end_matches('/') } else { path };
    match trimmed.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((dir, name)) => (dir, name),
        None => (".", trimmed),
    }
}

/// Only a file or link may replace a file or link: replacing a folder would need a recursive
/// delete, which is deliberately not supported.
pub fn overwrite_allowed(source_is_dir: bool, target: FileType) -> bool {
    !source_is_dir && matches!(target, FileType::File | FileType::Symlink)
}

/// Puts `ready` in place of the existing `target`. On failure the old target stays.
pub async fn replace(sftp: &SftpSession, ready: &str, target: &str) -> Result<()> {
    // posix-rename replaces atomically; the fallback is only for servers without it.
    if sftp.posix_rename(ready, target).await? {
        return Ok(());
    }
    let backup = remote_sibling(target, "bak");
    sftp.rename(target, backup.as_str())
        .await
        .context("기존 원격 파일을 옮기지 못했습니다")?;
    match sftp.rename(ready, target).await {
        Ok(()) => {
            let _ = sftp.remove_file(backup.as_str()).await;
            Ok(())
        }
        Err(error) => {
            let message = if sftp.rename(backup.as_str(), target).await.is_ok() {
                "교체하지 못해 원본을 복구했습니다".to_string()
            } else {
                format!("교체하지 못했습니다. 기존 파일이 {backup}에 남아 있습니다")
            };
            Err(error).context(message)
        }
    }
}

/// Like `lstat`-based existence: a dangling symlink still counts as existing.
pub async fn remote_exists(sftp: &SftpSession, path: &str) -> Result<bool> {
    match sftp.symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(false),
        Err(error) => Err(error).with_context(|| format!("원격 경로를 확인하지 못했습니다: {path}")),
    }
}

enum Kind {
    Dir,
    File,
    Link(String),
}

struct Node {
    /// Path below the root, one validated name per element. Empty for the root itself.
    rel: Vec<String>,
    kind: Kind,
    perm: Option<u32>,
}

#[derive(Default)]
pub struct Plan {
    nodes: Vec<Node>,
    skipped: Vec<(String, String)>,
    total: u64,
}

impl Plan {
    fn push(&mut self, rel: Vec<String>, kind: Kind, size: u64, perm: Option<u32>) -> Result<()> {
        if self.nodes.len() + self.skipped.len() >= MAX_ENTRIES || rel.len() > MAX_DEPTH {
            bail!("항목이 너무 많거나 폴더가 너무 깊어 처리할 수 없습니다");
        }
        if matches!(kind, Kind::File) {
            self.total += size;
        }
        self.nodes.push(Node { rel, kind, perm });
        Ok(())
    }

    fn skip(&mut self, path: impl Into<String>, reason: &str) {
        self.skipped.push((path.into(), reason.to_string()));
    }
}

/// How to treat what is found while scanning a remote tree.
pub enum RemoteScan {
    /// Remote copy: links are recreated as links and special files abort the copy.
    Copy,
    /// Download: the chosen root may be a link, anything else unusual is skipped.
    Download,
}

pub async fn scan_remote(sftp: &SftpSession, root: &str, mode: RemoteScan, cancel: &CancellationToken) -> Result<Plan> {
    let copy = matches!(mode, RemoteScan::Copy);
    let name_ok: fn(&str) -> bool = if copy { valid_remote_name } else { local_target_name };
    let attrs = if copy { sftp.symlink_metadata(root).await } else { sftp.metadata(root).await }
        .with_context(|| format!("원격 항목을 확인할 수 없습니다: {root}"))?;

    let mut plan = Plan::default();
    let mut queue = VecDeque::new();
    match attrs.file_type() {
        FileType::Dir => {
            plan.push(Vec::new(), Kind::Dir, 0, attrs.permissions)?;
            queue.push_back((root.to_string(), Vec::new()));
        }
        FileType::File => plan.push(Vec::new(), Kind::File, attrs.len(), attrs.permissions)?,
        FileType::Symlink => {
            let target = sftp.read_link(root).await.with_context(|| format!("링크를 읽지 못했습니다: {root}"))?;
            plan.push(Vec::new(), Kind::Link(target), 0, None)?;
        }
        FileType::Other => bail!("특수 파일은 옮길 수 없습니다: {root}"),
    }

    while let Some((dir, rel)) = queue.pop_front() {
        if cancel.is_cancelled() {
            break;
        }
        let entries = sftp.read_dir(dir.as_str()).await.with_context(|| format!("디렉터리를 읽지 못했습니다: {dir}"))?;
        for item in entries {
            let name = item.file_name();
            if name == "." || name == ".." {
                continue;
            }
            if plan.nodes.len() + plan.skipped.len() >= MAX_ENTRIES {
                bail!("항목이 너무 많아 처리할 수 없습니다");
            }
            let path = join_remote(&dir, &name);
            if !name_ok(&name) {
                plan.skip(path, "이 컴퓨터에서 만들 수 없는 이름이라 건너뜁니다");
                continue;
            }
            let mut child = rel.clone();
            child.push(name);
            let mut attrs = item.metadata();
            if attrs.permissions.is_none() {
                // Without a mode the type is unknown, so ask for this entry alone.
                attrs = sftp
                    .symlink_metadata(path.as_str())
                    .await
                    .with_context(|| format!("원격 항목을 확인할 수 없습니다: {path}"))?;
            }
            match attrs.file_type() {
                FileType::Dir => {
                    plan.push(child.clone(), Kind::Dir, 0, attrs.permissions)?;
                    queue.push_back((path, child));
                }
                FileType::File => plan.push(child, Kind::File, attrs.len(), attrs.permissions)?,
                FileType::Symlink if copy => {
                    let target = sftp.read_link(path.as_str()).await.with_context(|| format!("링크를 읽지 못했습니다: {path}"))?;
                    plan.push(child, Kind::Link(target), 0, None)?;
                }
                FileType::Symlink => plan.skip(path, "심볼릭 링크는 건너뜁니다"),
                FileType::Other if copy => bail!("특수 파일은 복사할 수 없습니다: {path}"),
                FileType::Other => plan.skip(path, "특수 파일은 건너뜁니다"),
            }
        }
    }
    Ok(plan)
}

#[cfg(unix)]
pub(crate) fn local_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode())
}

#[cfg(not(unix))]
pub(crate) fn local_mode(_: &std::fs::Metadata) -> Option<u32> {
    None
}

/// Scans a local folder for upload. Links inside the tree are never followed.
pub async fn scan_local(root: &Path, cancel: &CancellationToken) -> Result<Plan> {
    let metadata = tokio::fs::metadata(root)
        .await
        .with_context(|| format!("로컬 폴더를 열 수 없습니다: {}", root.display()))?;
    let mut plan = Plan::default();
    plan.push(Vec::new(), Kind::Dir, 0, local_mode(&metadata))?;
    let mut queue = VecDeque::from([(root.to_path_buf(), Vec::<String>::new())]);

    while let Some((dir, rel)) = queue.pop_front() {
        if cancel.is_cancelled() {
            break;
        }
        let context = || format!("로컬 폴더를 읽지 못했습니다: {}", dir.display());
        let mut entries = tokio::fs::read_dir(&dir).await.with_context(context)?;
        while let Some(item) = entries.next_entry().await.with_context(context)? {
            let path = item.path();
            let shown = path.display().to_string();
            let Ok(name) = item.file_name().into_string() else {
                plan.skip(shown, "이름의 문자 인코딩을 읽을 수 없어 건너뜁니다");
                continue;
            };
            if !valid_remote_name(&name) {
                plan.skip(shown, "원격에 만들 수 없는 이름이라 건너뜁니다");
                continue;
            }
            let mut child = rel.clone();
            child.push(name);
            let metadata = tokio::fs::symlink_metadata(&path)
                .await
                .with_context(|| format!("로컬 항목을 확인할 수 없습니다: {shown}"))?;
            if metadata.is_symlink() {
                plan.skip(shown, "심볼릭 링크는 건너뜁니다");
            } else if metadata.is_dir() {
                plan.push(child.clone(), Kind::Dir, 0, local_mode(&metadata))?;
                queue.push_back((path, child));
            } else if metadata.is_file() {
                plan.push(child, Kind::File, metadata.len(), local_mode(&metadata))?;
            } else {
                plan.skip(shown, "특수 파일은 건너뜁니다");
            }
        }
    }
    Ok(plan)
}

/// One end of a copy. All path building happens here.
pub enum Side<'a> {
    Local(PathBuf),
    Remote(&'a SftpSession, String),
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

impl Side<'_> {
    fn local(root: &Path, rel: &[String]) -> PathBuf {
        let mut path = root.to_path_buf();
        path.extend(rel);
        path
    }

    fn remote(root: &str, rel: &[String]) -> String {
        rel.iter().fold(root.to_string(), |path, name| join_remote(&path, name))
    }

    fn show(&self, rel: &[String]) -> String {
        match self {
            Side::Local(root) => Self::local(root, rel).display().to_string(),
            Side::Remote(_, root) => Self::remote(root, rel),
        }
    }

    fn staging(&self) -> Self {
        match self {
            Side::Local(root) => Side::Local(local_part_path(root)),
            Side::Remote(sftp, root) => Side::Remote(sftp, remote_sibling(root, "part")),
        }
    }

    async fn exists(&self) -> Result<bool> {
        match self {
            Side::Local(root) => match tokio::fs::symlink_metadata(root).await {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error).with_context(|| format!("로컬 경로를 확인하지 못했습니다: {}", root.display())),
            },
            Side::Remote(sftp, root) => remote_exists(sftp, root).await,
        }
    }

    async fn open(&self, rel: &[String]) -> Result<Reader> {
        let context = || format!("파일을 열 수 없습니다: {}", self.show(rel));
        Ok(match self {
            Side::Local(root) => Box::new(tokio::fs::File::open(Self::local(root, rel)).await.with_context(context)?),
            Side::Remote(sftp, root) => Box::new(sftp.open(Self::remote(root, rel)).await.with_context(context)?),
        })
    }

    /// Creates a new file. `None` means a local name that differs only in case is already there.
    async fn create(&self, rel: &[String], restrict: bool) -> Result<Option<Writer>> {
        let context = || format!("파일을 만들 수 없습니다: {}", self.show(rel));
        Ok(match self {
            Side::Local(root) => match create_local(&Self::local(root, rel), restrict).await {
                Ok(file) => Some(Box::new(file)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && !rel.is_empty() => None,
                Err(error) => return Err(error).with_context(context),
            },
            Side::Remote(sftp, root) => {
                Some(Box::new(create_remote(sftp, &Self::remote(root, rel), restrict).await.with_context(context)?))
            }
        })
    }

    /// `false` means a local name that differs only in case is already there.
    async fn mkdir(&self, rel: &[String]) -> Result<bool> {
        let context = || format!("폴더를 만들지 못했습니다: {}", self.show(rel));
        match self {
            Side::Local(root) => match tokio::fs::create_dir(Self::local(root, rel)).await {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && !rel.is_empty() => Ok(false),
                Err(error) => Err(error).with_context(context),
            },
            Side::Remote(sftp, root) => {
                sftp.create_dir(Self::remote(root, rel)).await.with_context(context)?;
                Ok(true)
            }
        }
    }

    async fn symlink(&self, rel: &[String], target: &str) -> Result<()> {
        match self {
            Side::Local(_) => bail!("심볼릭 링크는 내려받지 않습니다"),
            // OpenSSH reads SSH_FXP_SYMLINK arguments in the reverse of the draft order,
            // so the target goes first.
            Side::Remote(sftp, root) => {
                let path = Self::remote(root, rel);
                let context = || format!("링크를 만들지 못했습니다: {path}");
                sftp.symlink(target, path.as_str()).await.with_context(context)?;
                if sftp.read_link(path.as_str()).await.is_ok_and(|made| made == target) {
                    return Ok(());
                }
                // A server using the draft order made the link at `target` instead: take it back.
                if sftp.read_link(target).await.is_ok_and(|made| made == path) {
                    let _ = sftp.remove_file(target).await;
                }
                bail!("이 서버에서는 심볼릭 링크를 그대로 복사할 수 없습니다: {path}")
            }
        }
    }

    /// Current mode as the server or disk created it.
    async fn mode(&self, rel: &[String]) -> Option<u32> {
        match self {
            Side::Local(root) => {
                let metadata = tokio::fs::symlink_metadata(Self::local(root, rel)).await.ok()?;
                local_mode(&metadata)
            }
            Side::Remote(sftp, root) => sftp.symlink_metadata(Self::remote(root, rel)).await.ok()?.permissions,
        }
    }

    /// `false` when the server or disk refused; callers warn instead of failing the transfer.
    #[must_use]
    async fn chmod(&self, rel: &[String], mode: u32) -> bool {
        match self {
            Side::Local(root) => set_local_mode(&Self::local(root, rel), mode).await,
            Side::Remote(sftp, root) => set_remote_mode(sftp, &Self::remote(root, rel), mode).await,
        }
    }

    async fn remove(&self, rel: &[String], is_dir: bool) -> bool {
        match self {
            Side::Local(root) => {
                let path = Self::local(root, rel);
                if is_dir {
                    tokio::fs::remove_dir(path).await.is_ok()
                } else {
                    tokio::fs::remove_file(path).await.is_ok()
                }
            }
            Side::Remote(sftp, root) => {
                let path = Self::remote(root, rel);
                if is_dir {
                    sftp.remove_dir(path).await.is_ok()
                } else {
                    sftp.remove_file(path).await.is_ok()
                }
            }
        }
    }

    /// Fails unless the destination is free, or `overwrite` may replace it.
    /// Returns whether something has to be replaced.
    async fn check_free(&self, source_is_dir: bool, overwrite: bool) -> Result<bool> {
        if !self.exists().await? {
            return Ok(false);
        }
        if !overwrite {
            bail!("같은 이름이 이미 있습니다: {}", self.show(&[]));
        }
        let kind = match self {
            Side::Local(root) => {
                let metadata = tokio::fs::symlink_metadata(root).await?;
                if metadata.is_dir() { FileType::Dir } else { FileType::File }
            }
            Side::Remote(sftp, root) => sftp.symlink_metadata(root.as_str()).await?.file_type(),
        };
        if !overwrite_allowed(source_is_dir, kind) {
            bail!("폴더는 덮어쓸 수 없습니다: {}", self.show(&[]));
        }
        Ok(true)
    }

    /// Renames the finished staging tree to its final name.
    async fn commit(&self, destination: &Side<'_>, source_is_dir: bool, overwrite: bool) -> Result<()> {
        let replacing = destination.check_free(source_is_dir, overwrite).await?;
        let context = || format!("최종 이름으로 바꾸지 못했습니다: {}", destination.show(&[]));
        match (self, destination) {
            (Side::Local(from), Side::Local(to)) => tokio::fs::rename(from, to).await.with_context(context),
            // Plain SFTPv3 rename: unlike posix-rename, OpenSSH refuses to overwrite.
            (Side::Remote(sftp, from), Side::Remote(_, to)) if replacing => replace(sftp, from, to).await,
            (Side::Remote(sftp, from), Side::Remote(_, to)) => {
                sftp.rename(from.as_str(), to.as_str()).await.with_context(context)
            }
            _ => bail!("임시 경로와 대상 경로의 종류가 다릅니다"),
        }
    }
}

/// Copies the planned tree to `destination`. Either the whole tree appears or nothing does.
pub async fn run(
    source: Side<'_>,
    destination: Side<'_>,
    plan: Plan,
    overwrite: bool,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    // A cancelled scan leaves a partial plan, which must never be committed.
    if cancel.is_cancelled() {
        return Ok(Outcome::Cancelled);
    }
    let source_is_dir = matches!(plan.nodes.first().map(|node| &node.kind), Some(Kind::Dir));
    destination.check_free(source_is_dir, overwrite).await?;
    let mut meter = Meter::new(plan.total);
    let _ = on_event.send(TransferEvent::Started { total: plan.total });
    for (path, reason) in plan.skipped.iter().take(MAX_SKIP_REPORTS) {
        warn(on_event, path.clone(), reason);
    }
    if let Some(rest) = plan.skipped.len().checked_sub(MAX_SKIP_REPORTS).filter(|rest| *rest > 0) {
        let _ = on_event.send(TransferEvent::Skipped {
            path: format!("그 밖의 {rest}개"),
            reason: "같은 이유들로 건너뜁니다".into(),
            count: rest as u64,
        });
    }

    let staging = destination.staging();
    let mut created: Vec<(&[String], bool)> = Vec::new();
    let mut result = write_tree(&source, &staging, &plan, &mut created, &mut meter, cancel, on_event).await;
    if matches!(result, Ok(Outcome::Completed)) {
        if let Err(error) = staging.commit(&destination, source_is_dir, overwrite).await {
            result = Err(error);
        }
    }
    if matches!(result, Ok(Outcome::Completed)) {
        meter.report(on_event);
        return result;
    }

    // Remove only what this transfer created, children first.
    let cleanup = async {
        let mut leftover = false;
        for (rel, is_dir) in created.into_iter().rev() {
            leftover |= !staging.remove(rel, is_dir).await;
        }
        leftover
    };
    let leftover = tokio::time::timeout(CLEANUP_TIMEOUT, cleanup).await.unwrap_or(true);
    match result {
        Err(error) if leftover => Err(error.context(format!("임시 사본을 지우지 못했습니다: {}", staging.show(&[])))),
        other => other,
    }
}

async fn write_tree<'p>(
    source: &Side<'_>,
    staging: &Side<'_>,
    plan: &'p Plan,
    created: &mut Vec<(&'p [String], bool)>,
    meter: &mut Meter,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    // Folders skipped because of a case clash, so their contents are skipped too.
    let mut clashed: Vec<&[String]> = Vec::new();
    // What the root had before it was locked down, to restore when the source has no mode.
    let mut root_default = None;
    for node in &plan.nodes {
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let rel = node.rel.as_slice();
        if clashed.iter().any(|prefix| rel.starts_with(prefix)) {
            continue;
        }
        let made = match &node.kind {
            Kind::Dir => {
                let made = staging.mkdir(rel).await?;
                if made {
                    created.push((rel, true));
                    // Locking the root alone keeps everything below it private until commit.
                    if rel.is_empty() {
                        root_default = staging.mode(rel).await;
                        if !staging.chmod(rel, 0o700).await {
                            warn(on_event, staging.show(rel), "전송 중 다른 사용자의 접근을 막지 못했습니다");
                        }
                    }
                } else {
                    clashed.push(rel);
                }
                made
            }
            Kind::File => {
                let mut reader = source.open(rel).await?;
                // A file that is itself the root has no locked folder around it.
                match staging.create(rel, rel.is_empty() && node.perm.is_some()).await? {
                    Some(mut writer) => {
                        created.push((rel, false));
                        match copy_stream(&mut reader, &mut writer, meter, cancel, on_event).await {
                            Ok(Outcome::Completed) => {}
                            other => {
                                let _ = writer.shutdown().await;
                                return other.with_context(|| format!("전송하지 못했습니다: {}", source.show(rel)));
                            }
                        }
                        let saved = || format!("저장하지 못했습니다: {}", staging.show(rel));
                        writer.flush().await.with_context(saved)?;
                        writer.shutdown().await.with_context(saved)?;
                        if let Some(mode) = node.perm {
                            if !staging.chmod(rel, mode & 0o777).await {
                                warn(on_event, source.show(rel), MODE_WARNING);
                            }
                        }
                        true
                    }
                    None => false,
                }
            }
            Kind::Link(target) => {
                staging.symlink(rel, target).await?;
                created.push((rel, false));
                true
            }
        };
        if !made {
            warn(on_event, source.show(rel), "대소문자만 다른 이름과 겹쳐 건너뜁니다");
        }
    }
    // Folder modes go last and deepest first; the owner keeps access so cleanup and rename work.
    for node in plan.nodes.iter().rev() {
        if !matches!(node.kind, Kind::Dir) {
            continue;
        }
        let wanted = match node.perm {
            Some(mode) => Some((mode & 0o777) | 0o700),
            None if node.rel.is_empty() => root_default.map(|mode| mode & 0o7777),
            None => None,
        };
        if let Some(mode) = wanted {
            if !staging.chmod(&node.rel, mode).await {
                warn(on_event, source.show(&node.rel), MODE_WARNING);
            }
        }
    }
    Ok(Outcome::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_names_reject_traversal() {
        for name in ["a.txt", ".bashrc", "한글 폴더", "a:b"] {
            assert!(valid_remote_name(name), "{name}");
        }
        for name in ["", ".", "..", "a/b", "a\0"] {
            assert!(!valid_remote_name(name), "{name:?}");
        }
    }

    #[test]
    fn local_names_follow_the_platform() {
        for name in ["CON", "con.txt", "com1", "a:b", "a?", "x.", "x ", "a\\b", "a\nb"] {
            assert!(!local_name_ok(name, true), "{name:?}");
        }
        assert!(local_name_ok("x.", false));
        assert!(local_name_ok("CONSOLE.log", true));
        assert!(!local_name_ok("a\\b", false));
    }

    #[test]
    fn only_files_and_links_can_be_overwritten() {
        assert!(overwrite_allowed(false, FileType::File));
        assert!(overwrite_allowed(false, FileType::Symlink));
        assert!(!overwrite_allowed(false, FileType::Dir));
        assert!(!overwrite_allowed(false, FileType::Other));
        assert!(!overwrite_allowed(true, FileType::File));
        assert!(!overwrite_allowed(true, FileType::Dir));
    }

    #[test]
    fn descendant_check_respects_path_boundaries() {
        assert!(is_same_or_descendant("/a", "/a"));
        assert!(is_same_or_descendant("/a/b", "/a"));
        assert!(!is_same_or_descendant("/ab", "/a"));
        assert_eq!(split_remote("/a"), ("/", "a"));
        assert_eq!(split_remote("/a/b/"), ("/a", "b"));
    }
}
