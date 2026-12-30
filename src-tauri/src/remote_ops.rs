//! Server-side file operations: recursive delete, chmod, properties and text editing.
//!
//! Nothing here follows symbolic links while walking a tree. SFTP has no `openat`, so a folder
//! swapped for a link between the check and the operation cannot be ruled out; the checks only
//! narrow that window.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use russh_sftp::{
    client::SftpSession,
    protocol::{FileAttributes, FileType},
};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::{
    sftp::{remote_sibling, EntryKind, Meter, Outcome, TransferEvent},
    tree::{self, SkipReporter, MAX_DEPTH, MAX_ENTRIES},
};

/// Largest file the built-in editor opens or saves.
const MAX_EDIT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemoteStat {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub link_target: Option<String>,
}

#[derive(Serialize, Debug, Default)]
pub struct DeleteSummary {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub others: u64,
    pub bytes: u64,
    pub total: u64,
}

/// What a file looked like when it was read, to notice changes made elsewhere.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
pub struct Stamp {
    pub size: u64,
    pub mtime: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub enum Eol {
    Lf,
    Crlf,
}

#[derive(Serialize, Debug)]
pub struct TextFile {
    /// Canonical path, so saving a link writes its target.
    pub path: String,
    pub text: String,
    pub eol: Eol,
    /// False when saving would change line endings the editor cannot keep.
    pub editable: bool,
    pub stamp: Stamp,
}

#[derive(Serialize, Debug)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SaveResult {
    Saved { stamp: Stamp },
    Changed { stamp: Stamp },
}

struct WalkItem {
    path: String,
    kind: FileType,
    size: u64,
    perm: Option<u32>,
}

fn entry_kind(kind: FileType) -> EntryKind {
    match kind {
        FileType::Dir => EntryKind::Dir,
        FileType::File => EntryKind::File,
        FileType::Symlink => EntryKind::Symlink,
        FileType::Other => EntryKind::Other,
    }
}

async fn lstat(sftp: &SftpSession, path: &str) -> Result<FileAttributes> {
    sftp.symlink_metadata(path)
        .await
        .with_context(|| format!("원격 항목을 확인할 수 없습니다: {path}"))
}

/// Resolves the parents, rejects names like `..` and drops paths already covered by another.
async fn normalize_roots(sftp: &SftpSession, paths: &[String]) -> Result<Vec<String>> {
    let mut resolved = Vec::with_capacity(paths.len());
    for path in paths {
        let (parent, name) = tree::split_remote(path);
        if !tree::valid_remote_name(name) {
            bail!("올바르지 않은 대상입니다: {path}");
        }
        let parent = sftp
            .canonicalize(parent)
            .await
            .with_context(|| format!("폴더를 확인하지 못했습니다: {parent}"))?;
        resolved.push(tree::join_remote(&parent, name));
    }
    resolved.sort();
    resolved.dedup();
    let roots = resolved
        .iter()
        .filter(|path| !resolved.iter().any(|other| other != *path && tree::is_same_or_descendant(path, other)))
        .cloned()
        .collect();
    Ok(roots)
}

/// Every item under the roots, parents before children. `None` means cancelled.
async fn walk(sftp: &SftpSession, roots: &[String], cancel: &CancellationToken) -> Result<Option<Vec<WalkItem>>> {
    let mut stack = Vec::new();
    for root in roots.iter().rev() {
        stack.push((root.clone(), lstat(sftp, root).await?, 0));
    }
    let mut items = Vec::new();
    while let Some((path, attrs, depth)) = stack.pop() {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        if items.len() + stack.len() >= MAX_ENTRIES || depth > MAX_DEPTH {
            bail!("항목이 너무 많거나 폴더가 너무 깊어 처리할 수 없습니다");
        }
        let kind = attrs.file_type();
        if matches!(kind, FileType::Dir) {
            let entries = sftp
                .read_dir(path.as_str())
                .await
                .with_context(|| format!("디렉터리를 읽지 못했습니다: {path}"))?;
            for entry in entries {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                if !tree::valid_remote_name(&name) {
                    bail!("서버가 올바르지 않은 이름을 보냈습니다: {path}");
                }
                let child = tree::join_remote(&path, &name);
                let mut child_attrs = entry.metadata();
                if child_attrs.permissions.is_none() {
                    child_attrs = lstat(sftp, &child).await?;
                }
                stack.push((child, child_attrs, depth + 1));
                if items.len() + stack.len() >= MAX_ENTRIES {
                    bail!("항목이 너무 많아 처리할 수 없습니다");
                }
            }
        }
        items.push(WalkItem { path, kind, size: attrs.size.unwrap_or(0), perm: attrs.permissions });
    }
    Ok(Some(items))
}

/// Counts what a delete would remove, for the confirmation dialog.
pub async fn delete_scan(sftp: &SftpSession, paths: &[String]) -> Result<DeleteSummary> {
    let roots = normalize_roots(sftp, paths).await?;
    let items = walk(sftp, &roots, &CancellationToken::new()).await?.unwrap_or_default();
    let mut summary = DeleteSummary { total: items.len() as u64, ..Default::default() };
    for item in &items {
        match item.kind {
            FileType::Dir => summary.dirs += 1,
            FileType::File => {
                summary.files += 1;
                summary.bytes += item.size;
            }
            FileType::Symlink => summary.links += 1,
            FileType::Other => summary.others += 1,
        }
    }
    Ok(summary)
}

/// Deletes the trees, children first. Links are removed, never what they point to.
/// Refuses to start if there is more than the user confirmed (`expected`).
pub async fn delete(
    sftp: &SftpSession,
    paths: &[String],
    expected: u64,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let roots = normalize_roots(sftp, paths).await?;
    let Some(items) = walk(sftp, &roots, cancel).await? else {
        return Ok(Outcome::Cancelled);
    };
    if items.len() as u64 > expected {
        bail!("확인한 뒤 항목이 늘어 삭제하지 않았습니다. 다시 시도하세요");
    }
    let total = items.len() as u64;
    let _ = on_event.send(TransferEvent::Started { total });
    let mut meter = Meter::new(total);
    let mut failures = SkipReporter::default();
    let (mut removed, mut failed) = (0u64, 0u64);
    // Folders that still hold something, so removing them is not attempted.
    let mut kept: HashSet<String> = HashSet::new();
    let mut checked_parent = String::new();

    for (index, item) in items.iter().enumerate().rev() {
        if cancel.is_cancelled() {
            failures.finish(on_event);
            let _ = on_event.send(TransferEvent::Skipped {
                path: "취소".into(),
                reason: format!("{removed}개를 지운 뒤 취소했습니다"),
                count: index as u64 + 1,
            });
            return Ok(Outcome::Cancelled);
        }
        let parent = tree::split_remote(&item.path).0.to_string();
        if kept.contains(&item.path) {
            kept.insert(parent);
            continue;
        }
        if parent != checked_parent {
            if !lstat(sftp, &parent).await.is_ok_and(|attrs| attrs.file_type().is_dir()) {
                failures.finish(on_event);
                bail!("삭제 도중 폴더가 바뀌어 중단했습니다({removed}개 삭제됨): {parent}");
            }
            checked_parent = parent.clone();
        }
        let result = if matches!(item.kind, FileType::Dir) {
            sftp.remove_dir(item.path.as_str()).await
        } else {
            sftp.remove_file(item.path.as_str()).await
        };
        match result {
            Ok(()) => {
                removed += 1;
                meter.add(1, on_event);
            }
            Err(error) => {
                failed += 1;
                failures.add(on_event, item.path.clone(), &format!("지우지 못했습니다: {error}"));
                kept.insert(parent);
            }
        }
    }
    failures.finish_with(on_event, "지우지 못한 항목이 더 있습니다");
    if failed > 0 {
        bail!("{failed}개를 지우지 못했습니다 ({removed}개 삭제됨)");
    }
    meter.report(on_event);
    Ok(Outcome::Completed)
}

/// Files keep their execute bits only where they already had them.
fn recursive_file_mode(mode: u32, current: Option<u32>) -> u32 {
    (mode & !0o111) | (mode & current.unwrap_or(0) & 0o111)
}

pub async fn chmod(
    sftp: &SftpSession,
    path: &str,
    mode: u32,
    recursive: bool,
    cancel: &CancellationToken,
    on_event: &Channel<TransferEvent>,
) -> Result<Outcome> {
    let mode = mode & 0o7777;
    let kind = lstat(sftp, path).await?.file_type();
    // SETSTAT follows links, so a link is never changed.
    if !matches!(kind, FileType::File | FileType::Dir) {
        bail!("링크나 특수 파일의 권한은 바꿀 수 없습니다: {path}");
    }
    if !(recursive && matches!(kind, FileType::Dir)) {
        if !tree::set_remote_mode(sftp, path, mode).await {
            bail!("권한을 바꾸지 못했습니다: {path}");
        }
        return Ok(Outcome::Completed);
    }

    let roots = normalize_roots(sftp, &[path.to_string()]).await?;
    let Some(items) = walk(sftp, &roots, cancel).await? else {
        return Ok(Outcome::Cancelled);
    };
    let total = items.len() as u64;
    let _ = on_event.send(TransferEvent::Started { total });
    let mut meter = Meter::new(total);
    let mut failures = SkipReporter::default();
    let mut failed = 0u64;
    // Children first, so that removing the owner's access to a folder does not lock us out.
    for item in items.iter().rev() {
        if cancel.is_cancelled() {
            failures.finish(on_event);
            return Ok(Outcome::Cancelled);
        }
        let wanted = match item.kind {
            FileType::Dir => Some(mode),
            FileType::File => Some(recursive_file_mode(mode, item.perm)),
            _ => None,
        };
        if let Some(wanted) = wanted {
            let still = lstat(sftp, &item.path).await?.file_type();
            if still != item.kind || !tree::set_remote_mode(sftp, &item.path, wanted).await {
                failed += 1;
                failures.add(on_event, item.path.clone(), "권한을 바꾸지 못했습니다");
            }
        }
        meter.add(1, on_event);
    }
    failures.finish_with(on_event, "권한을 바꾸지 못한 항목이 더 있습니다");
    if failed > 0 {
        bail!("{failed}개의 권한을 바꾸지 못했습니다");
    }
    meter.report(on_event);
    Ok(Outcome::Completed)
}

pub async fn stat(sftp: &SftpSession, path: &str) -> Result<RemoteStat> {
    let attrs = lstat(sftp, path).await?;
    let kind = attrs.file_type();
    let link_target = match kind {
        FileType::Symlink => sftp.read_link(path).await.ok(),
        _ => None,
    };
    Ok(RemoteStat {
        path: path.to_string(),
        kind: entry_kind(kind),
        size: attrs.size.unwrap_or(0),
        modified: attrs.mtime.map(u64::from),
        mode: attrs.permissions.map(|mode| mode & 0o7777),
        uid: attrs.uid,
        gid: attrs.gid,
        user: attrs.user,
        group: attrs.group,
        link_target,
    })
}

/// Splits off CRLF so the editor works with `\n`. The flag is false for mixed line endings.
fn decode_text(bytes: Vec<u8>) -> Result<(String, Eol, bool)> {
    let text = String::from_utf8(bytes).ok().filter(|text| !text.contains('\0'));
    let Some(text) = text else {
        bail!("UTF-8 텍스트 파일만 편집할 수 있습니다");
    };
    let returns = text.matches('\r').count();
    if returns == 0 {
        return Ok((text, Eol::Lf, true));
    }
    if returns == text.matches("\r\n").count() && returns == text.matches('\n').count() {
        return Ok((text.replace("\r\n", "\n"), Eol::Crlf, true));
    }
    Ok((text, Eol::Lf, false))
}

fn encode_text(text: &str, eol: Eol) -> Vec<u8> {
    match eol {
        Eol::Lf => text.as_bytes().to_vec(),
        Eol::Crlf => text.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes(),
    }
}

fn stamp(attrs: &FileAttributes) -> Stamp {
    Stamp { size: attrs.size.unwrap_or(0), mtime: attrs.mtime }
}

pub async fn read_text(sftp: &SftpSession, path: &str) -> Result<TextFile> {
    let path = sftp
        .canonicalize(path)
        .await
        .with_context(|| format!("파일을 확인할 수 없습니다: {path}"))?;
    let too_big = "2MB를 넘는 파일은 편집할 수 없습니다. 내려받아 편집하세요";
    // Checked before opening: reading a FIFO would block forever.
    let attrs = lstat(sftp, &path).await?;
    if !matches!(attrs.file_type(), FileType::File) {
        bail!("일반 파일만 편집할 수 있습니다: {path}");
    }
    if attrs.size.unwrap_or(0) > MAX_EDIT_BYTES as u64 {
        bail!(too_big);
    }
    let file = sftp.open(path.as_str()).await.with_context(|| format!("파일을 열 수 없습니다: {path}"))?;
    let stamp = stamp(&file.metadata().await?);
    let mut bytes = Vec::new();
    file.take(MAX_EDIT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .with_context(|| format!("파일을 읽지 못했습니다: {path}"))?;
    if bytes.len() > MAX_EDIT_BYTES {
        bail!(too_big);
    }
    let (text, eol, editable) = decode_text(bytes)?;
    Ok(TextFile { path, text, eol, editable, stamp })
}

/// Saves through a temporary file so a broken connection never leaves a half-written file.
pub async fn write_text(
    sftp: &SftpSession,
    path: &str,
    text: &str,
    eol: Eol,
    expected: Stamp,
    force: bool,
) -> Result<SaveResult> {
    let bytes = encode_text(text, eol);
    if bytes.len() > MAX_EDIT_BYTES {
        bail!("2MB를 넘어 저장할 수 없습니다");
    }
    let original = lstat(sftp, path).await?;
    if !matches!(original.file_type(), FileType::File) {
        bail!("일반 파일이 아니어서 저장하지 않았습니다: {path}");
    }
    if !force && stamp(&original) != expected {
        return Ok(SaveResult::Changed { stamp: stamp(&original) });
    }
    let part = remote_sibling(path, "part");
    let mut file = tree::create_remote(sftp, &part, true)
        .await
        .with_context(|| format!("임시 파일을 만들 수 없습니다: {part}"))?;
    let replaced = async {
        file.write_all(&bytes).await?;
        file.flush().await?;
        file.shutdown().await?;
        if let Some(mode) = original.permissions {
            if !tree::set_remote_mode(sftp, &part, mode & 0o7777).await {
                bail!("권한을 유지할 수 없어 저장하지 않았습니다");
            }
        }
        // Replacing the file must not hand it to another owner or group.
        let written = lstat(sftp, &part).await?;
        if (written.uid, written.gid) != (original.uid, original.gid) {
            let owner = FileAttributes { uid: original.uid, gid: original.gid, ..FileAttributes::empty() };
            let _ = sftp.set_metadata(part.as_str(), owner).await;
            let written = lstat(sftp, &part).await?;
            if (written.uid, written.gid) != (original.uid, original.gid) {
                bail!("파일 소유자를 유지할 수 없어 저장하지 않았습니다");
            }
        }
        tree::replace(sftp, &part, path).await
    }
    .await;
    if let Err(error) = replaced {
        let _ = sftp.remove_file(part.as_str()).await;
        return Err(error).with_context(|| format!("저장하지 못했습니다: {path}"));
    }
    Ok(SaveResult::Saved { stamp: stamp(&lstat(sftp, path).await?) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_keeps_line_endings() {
        for raw in ["", "a\nb", "a\nb\n", "a\r\nb\r\n", "\u{feff}a\r\nb"] {
            let (text, eol, editable) = decode_text(raw.as_bytes().to_vec()).unwrap();
            assert!(editable, "{raw:?}");
            assert_eq!(encode_text(&text, eol), raw.as_bytes(), "{raw:?}");
        }
        for mixed in ["a\r\nb\n", "a\rb"] {
            assert!(!decode_text(mixed.as_bytes().to_vec()).unwrap().2, "{mixed:?}");
        }
        assert!(decode_text(vec![0xff, 0xfe]).is_err());
        assert!(decode_text(b"a\0b".to_vec()).is_err());
    }

    #[test]
    fn recursive_chmod_does_not_make_data_files_executable() {
        assert_eq!(recursive_file_mode(0o755, Some(0o644)), 0o644);
        assert_eq!(recursive_file_mode(0o755, Some(0o744)), 0o744);
        assert_eq!(recursive_file_mode(0o600, Some(0o755)), 0o600);
    }
}
