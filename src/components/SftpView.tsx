import { useCallback, useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  formatBytes,
  joinRemote,
  localBaseName,
  parentRemote,
  resetHostKey,
  toConnectError,
  trustHostKey,
} from "../api";
import type { ConnectError, RemoteEntry, SessionTarget, SftpOpened, TransferEvent } from "../api";
import { HostKeyPrompt } from "./HostKeyPrompt";

interface TransferItem {
  key: string;
  name: string;
  direction: "upload" | "download";
  done: number;
  total: number;
  state: "running" | "completed" | "failed" | "cancelled";
  message?: string;
  transferId?: string;
}

type NameDialog = { mode: "mkdir" | "rename"; value: string; target?: RemoteEntry };

const errorText = (error: unknown) => (typeof error === "string" ? error : String(error));

interface Props {
  projectId: string;
  target: SessionTarget;
  secret?: string;
  host: string;
  visible: boolean;
  /** 진행 중인 전송이 있는지 바뀔 때마다 알린다. 탭을 닫기 전에 확인하는 데 쓴다. */
  onBusyChange?: (busy: boolean) => void;
}

export function SftpView({ projectId, target, secret, host, visible, onBusyChange }: Props) {
  const [attempt, setAttempt] = useState(0);
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [cwd, setCwd] = useState("");
  const [pathInput, setPathInput] = useState("");
  const [home, setHome] = useState("/");
  const [entries, setEntries] = useState<RemoteEntry[]>([]);
  const [selected, setSelected] = useState<RemoteEntry | null>(null);
  // 체크박스로 고른 파일 경로. 한 번에 여러 개를 받을 때 쓴다.
  // 파일을 끌어 오는 중인지, 어느 폴더 행 위에 있는지(없으면 현재 폴더).
  const [dragging, setDragging] = useState(false);
  const [dropDir, setDropDir] = useState<string | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [loading, setLoading] = useState(true);
  const [message, setMessage] = useState("");
  const [connectError, setConnectError] = useState<ConnectError | null>(null);
  const [transfers, setTransfers] = useState<TransferItem[]>([]);
  const [nameDialog, setNameDialog] = useState<NameDialog | null>(null);
  // 전송 완료 콜백이 최신 위치와 세션을 보도록 ref로도 들고 있는다.
  const busyRef = useRef(onBusyChange);
  busyRef.current = onBusyChange;
  const busy = transfers.some((item) => item.state === "running");
  useEffect(() => {
    busyRef.current?.(busy);
  }, [busy]);
  // 언마운트되면 더는 전송 중이 아니다.
  useEffect(() => () => busyRef.current?.(false), []);
  const cwdRef = useRef("");
  const sessionRef = useRef<string | null>(null);

  // 빠르게 이동하거나 재연결할 때 늦게 도착한 이전 응답이 현재 위치를 덮어쓰지 않도록 요청 번호로 거른다.
  const requestRef = useRef(0);

  const list = useCallback(async (session: string, path: string) => {
    const request = ++requestRef.current;
    setLoading(true);
    setMessage("");
    try {
      const result = await invoke<RemoteEntry[]>("sftp_list", { sessionId: session, path });
      if (request !== requestRef.current) return;
      setEntries(result);
      setChecked(new Set());
      setSelected(null);
      setCwd(path);
      cwdRef.current = path;
      setPathInput(path);
    } catch (error) {
      if (request !== requestRef.current) return;
      setMessage(errorText(error));
      setPathInput(cwdRef.current);
    } finally {
      if (request === requestRef.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    // StrictMode의 이중 마운트에서도 세션이 남지 않도록 터미널과 같은 패턴을 쓴다.
    let cancelled = false;
    let opened: string | null = null;
    setLoading(true);
    setConnectError(null);
    setSessionId(null);
    sessionRef.current = null;

    invoke<SftpOpened>("sftp_open", { projectId, target, secret })
      .then((result) => {
        if (cancelled) {
          invoke("sftp_close", { sessionId: result.sessionId }).catch(() => undefined);
          return;
        }
        opened = result.sessionId;
        sessionRef.current = result.sessionId;
        setSessionId(result.sessionId);
        setHome(result.home);
        return list(result.sessionId, result.home);
      })
      .catch((error) => {
        if (cancelled) return;
        setConnectError(toConnectError(error));
        setLoading(false);
      });

    return () => {
      cancelled = true;
      requestRef.current += 1;
      sessionRef.current = null;
      if (opened) invoke("sftp_close", { sessionId: opened }).catch(() => undefined);
    };
  }, [projectId, target, secret, attempt, list]);

  const reconnect = () => setAttempt((value) => value + 1);
  const refresh = () => sessionId && list(sessionId, cwd);

  const openEntry = (entry: RemoteEntry) => {
    if (sessionId && (entry.kind === "dir" || entry.kind === "symlink")) void list(sessionId, entry.path);
  };

  const runAction = async (action: () => Promise<unknown>) => {
    try {
      await action();
      await refresh();
    } catch (error) {
      setMessage(errorText(error));
    }
  };

  const submitName = async () => {
    if (!nameDialog || !sessionId) return;
    const name = nameDialog.value.trim();
    // 이름에 `/`가 들어가면 다른 디렉터리를 가리키게 되므로 막는다.
    if (!name || name.includes("/") || name === "." || name === "..") {
      setMessage("올바른 이름을 입력하세요. `/`는 사용할 수 없습니다.");
      return;
    }
    const dialog = nameDialog;
    setNameDialog(null);
    if (dialog.mode === "mkdir") {
      await runAction(() => invoke("sftp_mkdir", { sessionId, path: joinRemote(cwd, name) }));
    } else if (dialog.target) {
      await runAction(() =>
        invoke("sftp_rename", { sessionId, from: dialog.target!.path, to: joinRemote(parentRemote(dialog.target!.path), name) }),
      );
    }
  };

  const removeSelected = async () => {
    if (!selected || !sessionId) return;
    const what = selected.kind === "dir" ? "폴더(비어 있어야 합니다)" : "파일";
    if (!window.confirm(`${what} '${selected.name}'을(를) 삭제할까요?`)) return;
    await runAction(() => invoke("sftp_remove", { sessionId, path: selected.path, isDir: selected.kind === "dir" }));
  };

  const updateTransfer = (key: string, patch: Partial<TransferItem>) =>
    setTransfers((current) => current.map((item) => (item.key === key ? { ...item, ...patch } : item)));

  const startTransfer = (
    direction: "upload" | "download",
    name: string,
    command: string,
    args: Record<string, unknown>,
  ) => {
    const key = crypto.randomUUID();
    const session = sessionRef.current;
    setTransfers((current) => [{ key, name, direction, done: 0, total: 0, state: "running" }, ...current]);
    const channel = new Channel<TransferEvent>();
    channel.onmessage = (event) => {
      if (event.kind === "started") updateTransfer(key, { total: event.total });
      else if (event.kind === "progress") updateTransfer(key, { done: event.done, total: event.total });
      else if (event.kind === "completed") {
        updateTransfer(key, { state: "completed" });
        // 업로드가 끝났을 때 같은 위치를 보고 있으면 목록을 새로 고친다.
        if (direction === "upload" && session && sessionRef.current === session) void list(session, cwdRef.current);
      } else if (event.kind === "failed") updateTransfer(key, { state: "failed", message: event.message });
      else updateTransfer(key, { state: "cancelled" });
    };
    invoke<string>(command, { ...args, sessionId: session, onEvent: channel })
      .then((transferId) => updateTransfer(key, { transferId }))
      .catch((error) => updateTransfer(key, { state: "failed", message: errorText(error) }));
  };

  const download = async () => {
    if (!selected || selected.kind !== "file") return;
    // 저장 대화상자가 덮어쓰기를 이미 확인해 주므로 overwrite를 켠다.
    const localPath = await save({ defaultPath: selected.name });
    if (!localPath) return;
    startTransfer("download", selected.name, "sftp_download", { remotePath: selected.path, localPath, overwrite: true });
  };

  const downloadFile = async (entry: RemoteEntry) => {
    if (entry.kind !== "file") return;
    const localPath = await save({ defaultPath: entry.name });
    if (!localPath) return;
    startTransfer("download", entry.name, "sftp_download", { remotePath: entry.path, localPath, overwrite: true });
  };

  const toggleChecked = (path: string) =>
    setChecked((current) => {
      const next = new Set(current);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });

  // 체크한 파일을 고른 폴더에 한꺼번에 받는다. 이미 있는 파일은 덮어쓰지 않고 실패로 표시한다.
  const downloadChecked = async () => {
    const files = entries.filter((entry) => entry.kind === "file" && checked.has(entry.path));
    if (!files.length) return;
    const folder = await open({ directory: true, multiple: false });
    if (typeof folder !== "string") return;
    const sep = folder.includes("\\") ? "\\" : "/";
    for (const file of files) {
      // A remote name is untrusted: reject anything that could leave the chosen folder.
      if (!file.name || file.name === "." || file.name === ".." || /[\\/:\0]/.test(file.name)) {
        setMessage(`안전하지 않은 파일 이름이라 건너뜁니다: ${file.name}`);
        continue;
      }
      const localPath = folder.endsWith(sep) ? `${folder}${file.name}` : `${folder}${sep}${file.name}`;
      startTransfer("download", file.name, "sftp_download", { remotePath: file.path, localPath, overwrite: false });
    }
    setChecked(new Set());
  };

  // 같은 이름이 이미 있는지는 지금 보고 있는 폴더에서만 알 수 있다. 다른 폴더로 올릴 때는
  // 백엔드가 덮어쓰지 않고 실패로 돌려주므로 조용히 덮어쓰는 일은 없다.
  const uploadPaths = (paths: string[], dir: string) => {
    for (const localPath of paths) {
      const name = localBaseName(localPath);
      const exists = dir === cwdRef.current && entries.some((entry) => entry.name === name);
      if (exists && !window.confirm(`'${name}'이(가) 이미 있습니다. 덮어쓸까요?`)) continue;
      startTransfer("upload", name, "sftp_upload", { localPath, remotePath: joinRemote(dir, name), overwrite: exists });
    }
  };
  const uploadRef = useRef(uploadPaths);
  uploadRef.current = uploadPaths;

  const upload = async () => {
    const picked = await open({ multiple: true });
    const paths = Array.isArray(picked) ? picked : typeof picked === "string" ? [picked] : [];
    uploadPaths(paths, cwd);
  };

  // OS에서 끌어 온 파일을 놓으면 업로드한다. 폴더 행 위에 놓으면 그 폴더로 올린다.
  // 창 전체에 하나뿐인 이벤트라서 보이는 SFTP 화면만 받는다.
  useEffect(() => {
    if (!visible || !sessionId) return;
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    const dirAt = (x: number, y: number) => {
      const ratio = window.devicePixelRatio || 1;
      const element = document.elementFromPoint(x / ratio, y / ratio);
      return element?.closest<HTMLElement>("[data-drop-dir]")?.dataset.dropDir ?? null;
    };
    getCurrentWebview()
      .onDragDropEvent((event) => {
        const payload = event.payload;
        if (payload.type === "leave") {
          setDragging(false);
          setDropDir(null);
        } else if (payload.type === "drop") {
          const dir = dirAt(payload.position.x, payload.position.y) ?? cwdRef.current;
          setDragging(false);
          setDropDir(null);
          if (payload.paths.length) uploadRef.current(payload.paths, dir);
        } else {
          setDragging(true);
          setDropDir(dirAt(payload.position.x, payload.position.y));
        }
      })
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
      unlisten?.();
      setDragging(false);
      setDropDir(null);
    };
  }, [visible, sessionId]);

  const cancelTransfer = (item: TransferItem) => {
    if (item.transferId) invoke("sftp_cancel", { transferId: item.transferId }).catch(() => undefined);
  };

  if (connectError) {
    return (
      <div className={`sftp-view ${visible ? "" : "hidden"}`}>
        <div className="sftp-center">
          {connectError.kind === "other" ? (
            <>
              <p>{connectError.message}</p>
              <button className="primary" onClick={reconnect}>다시 연결</button>
            </>
          ) : (
            <HostKeyPrompt
              error={connectError}
              host={host}
              onTrust={(fingerprint) => trustHostKey(projectId, fingerprint, connectError.target ?? target).then(reconnect).catch((error) => setConnectError(toConnectError(error)))}
              onReset={() => resetHostKey(projectId, connectError.target ?? target).then(reconnect).catch((error) => setConnectError(toConnectError(error)))}
              onCancel={() => setConnectError({ kind: "other", message: "연결하지 않았습니다." })}
            />
          )}
        </div>
      </div>
    );
  }

  return (
    <div className={`sftp-view ${visible ? "" : "hidden"}`}>
      <div className="sftp-toolbar">
        <button className="secondary small" onClick={() => sessionId && list(sessionId, parentRemote(cwd))} disabled={!sessionId || cwd === "/"}>↑ 위로</button>
        <button className="secondary small" onClick={() => sessionId && list(sessionId, home)} disabled={!sessionId}>홈</button>
        <button className="secondary small" onClick={refresh} disabled={!sessionId}>새로고침</button>
        <input
          className="sftp-path"
          value={pathInput}
          onChange={(event) => setPathInput(event.target.value)}
          onKeyDown={(event) => { if (event.key === "Enter" && sessionId) void list(sessionId, pathInput.trim() || "/"); }}
          spellCheck={false}
        />
        <button className="secondary small" onClick={() => setNameDialog({ mode: "mkdir", value: "" })} disabled={!sessionId}>새 폴더</button>
        <button className="secondary small" onClick={upload} disabled={!sessionId}>업로드</button>
        <button className="secondary small" onClick={download} disabled={!selected || selected.kind !== "file"}>다운로드</button>
        <button className="secondary small" onClick={downloadChecked} disabled={!checked.size}>선택 {checked.size}개 받기</button>
        <button className="secondary small" onClick={() => selected && setNameDialog({ mode: "rename", value: selected.name, target: selected })} disabled={!selected}>이름 변경</button>
        <button className="danger small" onClick={removeSelected} disabled={!selected}>삭제</button>
      </div>
      {message && <div className="sftp-message">{message}<button onClick={() => setMessage("")}>×</button></div>}

      {dragging && (
        <div className="sftp-drop-hint">
          <strong>여기에 놓으면 업로드합니다</strong>
          <span>{dropDir ?? cwd}</span>
        </div>
      )}
      <div className={`sftp-table ${dragging ? "dragging" : ""}`}>

        <div className="sftp-row sftp-head"><span /><span /><span>이름</span><span>크기</span><span>수정 시각</span><span /></div>
        {loading && <div className="sftp-empty">불러오는 중...</div>}
        {!loading && !entries.length && <div className="sftp-empty">비어 있습니다.</div>}
        {!loading && entries.map((entry) => (
          <div
            key={entry.path}
            className={`sftp-row ${selected?.path === entry.path ? "selected" : ""} ${dropDir === entry.path ? "drop-target" : ""}`}
            data-drop-dir={entry.kind === "dir" ? entry.path : undefined}
            onClick={() => setSelected(entry)}
            onDoubleClick={() => openEntry(entry)}
          >
            <span onClick={(event) => event.stopPropagation()}>
              {entry.kind === "file" && (
                <input type="checkbox" checked={checked.has(entry.path)} onChange={() => toggleChecked(entry.path)} aria-label={`${entry.name} 선택`} />
              )}
            </span>
            <span>{entry.kind === "dir" ? "📁" : entry.kind === "symlink" ? "🔗" : "📄"}</span>
            <span className="sftp-name" title={entry.name}>{entry.name}</span>
            <span>{entry.kind === "dir" ? "" : formatBytes(entry.size)}</span>
            <span>{entry.modified ? new Date(entry.modified * 1000).toLocaleString() : ""}</span>
            <span onClick={(event) => event.stopPropagation()}>
              {entry.kind === "file" && (
                <button className="row-download" title="이 파일만 받기" onClick={() => void downloadFile(entry)}>↓</button>
              )}
            </span>
          </div>
        ))}
      </div>

      {transfers.length > 0 && (
        <div className="transfer-list">
          <div className="transfer-title">
            전송
            <button onClick={() => setTransfers((current) => current.filter((item) => item.state === "running"))}>완료 항목 지우기</button>
          </div>
          {transfers.map((item) => (
            <div key={item.key} className={`transfer-item ${item.state}`}>
              <span className="transfer-name" title={item.name}>{item.direction === "upload" ? "↑" : "↓"} {item.name}</span>
              <progress value={item.state === "completed" ? 1 : item.done} max={item.state === "completed" ? 1 : item.total || 1} />
              <span className="transfer-state">
                {item.state === "running" && `${formatBytes(item.done)} / ${formatBytes(item.total)}`}
                {item.state === "completed" && "완료"}
                {item.state === "cancelled" && "취소됨"}
                {item.state === "failed" && `실패: ${item.message ?? ""}`}
              </span>
              {item.state === "running" && <button className="secondary small" onClick={() => cancelTransfer(item)}>취소</button>}
            </div>
          ))}
        </div>
      )}

      {nameDialog && (
        <div className="modal-backdrop" role="presentation" onMouseDown={() => setNameDialog(null)}>
          <section className="name-dialog" role="dialog" aria-modal="true" onMouseDown={(event) => event.stopPropagation()}>
            <h3>{nameDialog.mode === "mkdir" ? "새 폴더" : "이름 변경"}</h3>
            <input
              autoFocus
              value={nameDialog.value}
              onChange={(event) => setNameDialog({ ...nameDialog, value: event.target.value })}
              onKeyDown={(event) => {
                if (event.key === "Enter") void submitName();
                if (event.key === "Escape") setNameDialog(null);
              }}
            />
            <div className="hostkey-actions">
              <button className="primary" onClick={() => void submitName()}>확인</button>
              <button className="secondary" onClick={() => setNameDialog(null)}>취소</button>
            </div>
          </section>
        </div>
      )}
    </div>
  );
}
