import { useCallback, useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  formatBytes,
  isSameOrDescendant,
  isValidName,
  joinRemote,
  localBaseName,
  parentRemote,
  resetHostKey,
  suggestCopyName,
  toConnectError,
  trustHostKey,
} from "../api";
import type { ConnectError, RemoteEntry, SessionTarget, SftpOpened, TransferEvent } from "../api";
import { HostKeyPrompt } from "./HostKeyPrompt";

interface TransferItem {
  key: string;
  name: string;
  direction: "upload" | "download" | "copy";
  /** 폴더 전송에서 일부러 뺀 항목. 목록은 앞의 몇 개만 들고 있는다. */
  skipped: string[];
  skippedCount: number;
  done: number;
  total: number;
  state: "running" | "completed" | "failed" | "cancelled";
  message?: string;
  transferId?: string;
}

type NameDialog = { mode: "mkdir" | "rename" | "paste"; value: string; target?: RemoteEntry };
/** 복사·잘라내기한 항목. 다른 폴더로 이동한 뒤 붙여 넣는다. */
type Clip = { mode: "copy" | "move"; items: RemoteEntry[] };

const SKIPPED_SHOWN = 20;

interface Answer {
  action: "overwrite" | "skip" | "cancel";
  /** 남은 충돌에도 같은 답을 쓴다. */
  all: boolean;
}

interface Conflict {
  name: string;
  canOverwrite: boolean;
  /** 이 뒤에 남은 충돌 수. */
  remaining: number;
}

interface Planned<T> {
  value: T;
  name: string;
  overwrite: boolean;
}

/** 폴더는 덮어쓰지 않는다. 파일이나 링크만 파일로 바꿀 수 있다. */
const replaceable = (existing: RemoteEntry, incomingDir: boolean) =>
  !incomingDir && (existing.kind === "file" || existing.kind === "symlink");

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
  // 체크박스로 고른 항목 경로. 받기·복사·잘라내기를 한 번에 할 때 쓴다.
  // 파일을 끌어 오는 중인지, 어느 폴더 행 위에 있는지(없으면 현재 폴더).
  const [dragging, setDragging] = useState(false);
  const [dropDir, setDropDir] = useState<string | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [loading, setLoading] = useState(true);
  const [message, setMessage] = useState("");
  const [connectError, setConnectError] = useState<ConnectError | null>(null);
  const [transfers, setTransfers] = useState<TransferItem[]>([]);
  const [nameDialog, setNameDialog] = useState<NameDialog | null>(null);
  const [clip, setClip] = useState<Clip | null>(null);
  const [conflict, setConflict] = useState<Conflict | null>(null);
  const [applyAll, setApplyAll] = useState(false);
  // 열려 있는 충돌 안내창의 답을 받을 곳. 한 번에 하나만 묻는다.
  const answerRef = useRef<((answer: Answer) => void) | null>(null);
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
    setClip(null);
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

  const answer = useCallback((action: Answer["action"], all = false) => {
    const done = answerRef.current;
    answerRef.current = null;
    setConflict(null);
    done?.({ action, all });
  }, []);
  // 세션이 바뀌거나 화면이 닫히면 묻던 것은 취소한다.
  useEffect(() => () => answer("cancel"), [projectId, target, secret, attempt, answer]);

  const askConflict = (next: Conflict) =>
    new Promise<Answer>((resolve) => {
      if (answerRef.current) {
        resolve({ action: "cancel", all: false });
        return;
      }
      answerRef.current = resolve;
      setApplyAll(false);
      setConflict(next);
    });

  // 실행하기 전에 겹치는 이름마다 답을 모두 받는다. 전체 취소면 null.
  const collectDecisions = async <T,>(session: string, dir: string, items: { value: T; name: string; isDir: boolean }[]) => {
    const listing = await invoke<RemoteEntry[]>("sftp_list", { sessionId: session, path: dir });
    const existing = new Map(listing.map((entry) => [entry.name, entry]));
    let remaining = items.filter((item) => existing.has(item.name)).length;
    let remembered: "overwrite" | "skip" | null = null;
    const plan: Planned<T>[] = [];
    const skipped: string[] = [];
    for (const item of items) {
      const found = existing.get(item.name);
      if (!found) {
        plan.push({ value: item.value, name: item.name, overwrite: false });
        continue;
      }
      remaining -= 1;
      const canOverwrite = replaceable(found, item.isDir);
      let action: Answer["action"] | null = remembered;
      if (!action) {
        const reply: Answer = await askConflict({ name: item.name, canOverwrite, remaining });
        action = reply.action;
        if (reply.all && reply.action !== "cancel") remembered = reply.action;
      }
      if (action === "cancel" || sessionRef.current !== session) return null;
      if (action === "overwrite" && canOverwrite) plan.push({ value: item.value, name: item.name, overwrite: true });
      else skipped.push(item.name);
    }
    return { plan, notes: skipped.length ? [`건너뛰었습니다: ${skipped.join(", ")}`] : [] };
  };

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
    if (!isValidName(name)) {
      setMessage("올바른 이름을 입력하세요. `/`는 사용할 수 없습니다.");
      return;
    }
    const dialog = nameDialog;
    if (dialog.mode === "paste" && entries.some((entry) => entry.name === name)) {
      setMessage(`이미 있는 이름입니다: ${name}`);
      return;
    }
    setNameDialog(null);
    if (dialog.mode === "rename" && dialog.target?.name === name) return;
    let overwrite = false;
    const found = dialog.mode === "rename" ? entries.find((entry) => entry.name === name) : undefined;
    if (found && dialog.target) {
      const reply = await askConflict({ name, canOverwrite: replaceable(found, dialog.target.kind === "dir"), remaining: 0 });
      if (reply.action !== "overwrite") return;
      overwrite = true;
    }
    if (dialog.mode === "mkdir") {
      await runAction(() => invoke("sftp_mkdir", { sessionId, path: joinRemote(cwd, name) }));
    } else if (dialog.mode === "paste" && dialog.target) {
      await transferClip([{ value: dialog.target, name, overwrite: false }], [], cwd);
    } else if (dialog.target) {
      await runAction(() =>
        invoke("sftp_rename", { sessionId, from: dialog.target!.path, to: joinRemote(parentRemote(dialog.target!.path), name), overwrite }),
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
    direction: TransferItem["direction"],
    name: string,
    command: string,
    args: Record<string, unknown>,
    /** 결과가 생기는 원격 폴더. 끝났을 때 보고 있으면 새로 고친다. */
    targetDir?: string,
  ) => {
    const key = crypto.randomUUID();
    const session = sessionRef.current;
    setTransfers((current) => [{ key, name, direction, done: 0, total: 0, state: "running", skipped: [], skippedCount: 0 }, ...current]);
    const channel = new Channel<TransferEvent>();
    channel.onmessage = (event) => {
      if (event.kind === "started") updateTransfer(key, { total: event.total });
      else if (event.kind === "progress") updateTransfer(key, { done: event.done, total: event.total });
      else if (event.kind === "skipped") {
        setTransfers((current) =>
          current.map((item) =>
            item.key === key
              ? {
                  ...item,
                  skippedCount: item.skippedCount + event.count,
                  skipped: item.skipped.length < SKIPPED_SHOWN ? [...item.skipped, `${event.path} — ${event.reason}`] : item.skipped,
                }
              : item,
          ),
        );
      } else if (event.kind === "completed") {
        updateTransfer(key, { state: "completed" });
        // 업로드·복사가 끝났을 때 그 폴더를 보고 있으면 목록을 새로 고친다.
        if (targetDir && targetDir === cwdRef.current && session && sessionRef.current === session) void list(session, targetDir);
      } else if (event.kind === "failed") updateTransfer(key, { state: "failed", message: event.message });
      else updateTransfer(key, { state: "cancelled" });
    };
    invoke<string>(command, { ...args, sessionId: session, onEvent: channel })
      .then((transferId) => updateTransfer(key, { transferId }))
      .catch((error) => updateTransfer(key, { state: "failed", message: errorText(error) }));
  };

  // 원격 이름은 신뢰할 수 없다. 고른 폴더 밖으로 나갈 수 있는 이름은 받지 않는다.
  const localPathIn = (folder: string, name: string) => {
    if (!isValidName(name) || /[\\:]/.test(name)) {
      setMessage(`안전하지 않은 이름이라 건너뜁니다: ${name}`);
      return null;
    }
    const sep = folder.includes("\\") ? "\\" : "/";
    return folder.endsWith(sep) ? `${folder}${name}` : `${folder}${sep}${name}`;
  };

  const downloadInto = (folder: string, entry: RemoteEntry) => {
    const localPath = localPathIn(folder, entry.name);
    if (localPath) startTransfer("download", entry.name, "sftp_download", { remotePath: entry.path, localPath, overwrite: false });
  };

  const downloadEntry = async (entry: RemoteEntry) => {
    if (entry.kind === "file") {
      // 저장 대화상자가 덮어쓰기를 이미 확인해 주므로 overwrite를 켠다.
      const localPath = await save({ defaultPath: entry.name });
      if (localPath) startTransfer("download", entry.name, "sftp_download", { remotePath: entry.path, localPath, overwrite: true });
      return;
    }
    // 폴더(또는 링크)는 받을 위치를 고른다. 같은 이름이 있으면 덮어쓰지 않고 실패한다.
    const folder = await open({ directory: true, multiple: false });
    if (typeof folder === "string") downloadInto(folder, entry);
  };

  const toggleChecked = (path: string) =>
    setChecked((current) => {
      const next = new Set(current);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });

  // 체크한 항목을 고른 폴더에 한꺼번에 받는다. 이미 있는 것은 덮어쓰지 않고 실패로 표시한다.
  const downloadChecked = async () => {
    const picked = entries.filter((entry) => entry.kind !== "other" && checked.has(entry.path));
    if (!picked.length) return;
    const folder = await open({ directory: true, multiple: false });
    if (typeof folder !== "string") return;
    for (const entry of picked) downloadInto(folder, entry);
    setChecked(new Set());
  };

  // 복사·잘라내기 대상: 체크한 항목이 있으면 그것들, 없으면 선택한 행.
  const actionTargets = () => {
    const marked = entries.filter((entry) => checked.has(entry.path));
    return marked.length ? marked : selected ? [selected] : [];
  };

  const takeClip = (mode: Clip["mode"]) => {
    const items = actionTargets().filter((entry) => entry.kind !== "other");
    if (!items.length) return;
    setClip({ mode, items });
    setChecked(new Set());
  };

  const transferClip = async (plan: Planned<RemoteEntry>[], notes: string[], dir: string) => {
    const session = sessionRef.current;
    if (!clip || !session) return;
    if (clip.mode === "copy") {
      for (const { value, name, overwrite } of plan) {
        startTransfer("copy", name, "sftp_copy", { from: value.path, to: joinRemote(dir, name), overwrite }, dir);
      }
      if (notes.length) setMessage(notes.join(" / "));
      return;
    }
    if (!plan.length) {
      setMessage(notes.join(" / "));
      return;
    }
    // 이동이 도는 동안 다시 붙여 넣지 못하게 먼저 비운다.
    setClip(null);
    const failures = [...notes];
    for (const { value, name, overwrite } of plan) {
      try {
        await invoke("sftp_rename", { sessionId: session, from: value.path, to: joinRemote(dir, name), overwrite });
      } catch (error) {
        failures.push(errorText(error));
      }
    }
    if (sessionRef.current !== session) return;
    await list(session, cwdRef.current);
    if (failures.length) setMessage(failures.join(" / "));
  };

  // 지금 보는 폴더에 붙여 넣는다. 여기의 검사는 안내용이고 최종 판단은 백엔드가 한다.
  const paste = async () => {
    const session = sessionRef.current;
    if (!clip || !session || loading || answerRef.current) return;
    const dir = cwd;
    const taken = new Set(entries.map((entry) => entry.name));
    const items: { value: RemoteEntry; name: string; isDir: boolean }[] = [];
    const inside: string[] = [];
    const here: string[] = [];
    for (const item of clip.items) {
      if (item.kind === "dir" && isSameOrDescendant(dir, item.path)) inside.push(item.name);
      else if (parentRemote(item.path) !== dir) items.push({ value: item, name: item.name, isDir: item.kind === "dir" });
      else if (clip.mode === "move") here.push(item.name);
      else if (clip.items.length === 1) {
        // 같은 폴더에 복사하면 상대가 원본 자신이라 덮어쓸 수 없다. 새 이름을 받는다.
        setNameDialog({ mode: "paste", value: suggestCopyName(item.name, taken), target: item });
        return;
      } else here.push(item.name);
    }
    const notes = [
      inside.length ? `자기 자신 안으로는 넣을 수 없습니다: ${inside.join(", ")}` : "",
      here.length ? `이미 이 폴더에 있습니다: ${here.join(", ")}` : "",
    ].filter(Boolean);
    try {
      const decided = await collectDecisions(session, dir, items);
      if (decided) await transferClip(decided.plan, [...notes, ...decided.notes], dir);
    } catch (error) {
      setMessage(errorText(error));
    }
  };

  // 올릴 폴더의 목록을 새로 읽어 겹치는 이름을 먼저 묻는다. 그 뒤에 생긴 충돌은
  // 백엔드가 덮어쓰지 않고 실패로 돌려주므로 조용히 덮어쓰는 일은 없다.
  const uploadPaths = async (paths: string[], dir: string) => {
    const session = sessionRef.current;
    if (!session || !paths.length) return;
    try {
      // 끌어 온 것이 폴더인지는 여기서 알 수 없다. 폴더라면 백엔드가 덮어쓰기를 거부한다.
      const decided = await collectDecisions(
        session,
        dir,
        paths.map((localPath) => ({ value: localPath, name: localBaseName(localPath), isDir: false })),
      );
      if (!decided) return;
      for (const { value: localPath, name, overwrite } of decided.plan) {
        startTransfer("upload", name, "sftp_upload", { localPath, remotePath: joinRemote(dir, name), overwrite }, dir);
      }
      if (decided.notes.length) setMessage(decided.notes.join(" / "));
    } catch (error) {
      setMessage(errorText(error));
    }
  };
  const uploadRef = useRef(uploadPaths);
  uploadRef.current = uploadPaths;

  const upload = async () => {
    const picked = await open({ multiple: true });
    const paths = Array.isArray(picked) ? picked : typeof picked === "string" ? [picked] : [];
    uploadPaths(paths, cwd);
  };

  const uploadFolders = async () => {
    const picked = await open({ directory: true, multiple: true });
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
        <button className="secondary small" onClick={uploadFolders} disabled={!sessionId}>폴더 업로드</button>
        <button className="secondary small" onClick={() => selected && void downloadEntry(selected)} disabled={!selected || selected.kind === "other"}>다운로드</button>
        <button className="secondary small" onClick={downloadChecked} disabled={!checked.size}>선택 {checked.size}개 받기</button>
        <button className="secondary small" onClick={() => takeClip("copy")} disabled={!selected && !checked.size}>복사</button>
        <button className="secondary small" onClick={() => takeClip("move")} disabled={!selected && !checked.size}>잘라내기</button>
        <button className="secondary small" onClick={() => selected && setNameDialog({ mode: "rename", value: selected.name, target: selected })} disabled={!selected}>이름 변경</button>
        <button className="danger small" onClick={removeSelected} disabled={!selected}>삭제</button>
      </div>
      {message && <div className="sftp-message">{message}<button onClick={() => setMessage("")}>×</button></div>}
      {clip && (
        <div className="sftp-clip">
          <span title={clip.items.map((item) => item.path).join("\n")}>
            {clip.items.length === 1 ? `'${clip.items[0].name}'` : `${clip.items.length}개 항목`} {clip.mode === "copy" ? "복사" : "이동"} 대기 중 · 붙여 넣을 폴더로 이동하세요
          </span>
          <button className="secondary small" onClick={() => void paste()} disabled={loading}>여기에 붙여넣기</button>
          <button className="secondary small" onClick={() => setClip(null)}>취소</button>
        </div>
      )}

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
              {entry.kind !== "other" && (
                <input type="checkbox" checked={checked.has(entry.path)} onChange={() => toggleChecked(entry.path)} aria-label={`${entry.name} 선택`} />
              )}
            </span>
            <span>{entry.kind === "dir" ? "📁" : entry.kind === "symlink" ? "🔗" : "📄"}</span>
            <span className="sftp-name" title={entry.name}>{entry.name}</span>
            <span>{entry.kind === "dir" ? "" : formatBytes(entry.size)}</span>
            <span>{entry.modified ? new Date(entry.modified * 1000).toLocaleString() : ""}</span>
            <span onClick={(event) => event.stopPropagation()}>
              {entry.kind !== "other" && (
                <button className="row-download" title={entry.kind === "file" ? "이 파일만 받기" : "이 폴더만 받기"} onClick={() => void downloadEntry(entry)}>↓</button>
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
              <span className="transfer-name" title={item.name}>{item.direction === "upload" ? "↑" : item.direction === "copy" ? "⧉" : "↓"} {item.name}</span>
              <progress value={item.state === "completed" ? 1 : item.done} max={item.state === "completed" ? 1 : item.total || 1} />
              <span className="transfer-state" title={item.message ?? item.skipped.join("\n")}>
                {item.state === "running" && `${formatBytes(item.done)} / ${formatBytes(item.total)}`}
                {item.state === "completed" && (item.skippedCount ? `완료 · 확인할 항목 ${item.skippedCount}개` : "완료")}
                {item.state === "cancelled" && "취소됨"}
                {item.state === "failed" && `실패: ${item.message ?? ""}`}
              </span>
              {item.state === "running" && <button className="secondary small" onClick={() => cancelTransfer(item)}>취소</button>}
            </div>
          ))}
        </div>
      )}

      {conflict && (
        <div className="modal-backdrop" role="presentation" onMouseDown={() => answer("cancel")}>
          <section
            className="name-dialog"
            role="alertdialog"
            aria-modal="true"
            onMouseDown={(event) => event.stopPropagation()}
            onKeyDown={(event) => { if (event.key === "Escape") answer("cancel"); }}
          >
            <h3 className="conflict-title">'{conflict.name}'이(가) 이미 있습니다</h3>
            <p className="conflict-text">
              {conflict.canOverwrite ? "덮어쓰면 기존 파일은 사라집니다." : "폴더는 덮어쓸 수 없습니다(병합·삭제 미지원)."}
            </p>
            {conflict.remaining > 0 && (
              <label className="conflict-all">
                <input type="checkbox" checked={applyAll} onChange={(event) => setApplyAll(event.target.checked)} />
                남은 충돌 {conflict.remaining}개에도 적용
              </label>
            )}
            <div className="hostkey-actions">
              {conflict.canOverwrite && <button className="danger" onClick={() => answer("overwrite", applyAll)}>덮어쓰기</button>}
              <button className="primary" autoFocus onClick={() => answer("skip", applyAll)}>건너뛰기</button>
              <button className="secondary" onClick={() => answer("cancel")}>모두 취소</button>
            </div>
          </section>
        </div>
      )}

      {nameDialog && (
        <div className="modal-backdrop" role="presentation" onMouseDown={() => setNameDialog(null)}>
          <section className="name-dialog" role="dialog" aria-modal="true" onMouseDown={(event) => event.stopPropagation()}>
            <h3>{nameDialog.mode === "mkdir" ? "새 폴더" : nameDialog.mode === "paste" ? "같은 이름이 있습니다. 새 이름" : "이름 변경"}</h3>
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
