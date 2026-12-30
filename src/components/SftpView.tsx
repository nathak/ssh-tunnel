import { useCallback, useEffect, useRef, useState } from "react";
import type { KeyboardEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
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
import type { ConnectError, DeleteSummary, RemoteEntry, SessionTarget, SftpOpened, TextFile, UploadCheck } from "../api";
import { bookmarkKey, loadViewPrefs, saveViewPrefs, viewEntries } from "../sftpUtil";
import type { SortKey, ViewPrefs } from "../sftpUtil";
import { useTransfers } from "../useTransfers";
import { HostKeyPrompt } from "./HostKeyPrompt";
import { SftpBookmarks } from "./SftpBookmarks";
import { SftpDeleteDialog } from "./SftpDeleteDialog";
import { SftpEditor } from "./SftpEditor";
import { SftpProperties } from "./SftpProperties";
import { TransferList } from "./TransferList";

type NameDialog = { mode: "mkdir" | "rename" | "paste"; value: string; target?: RemoteEntry };
/** 복사·잘라내기한 항목. 다른 폴더로 이동한 뒤 붙여 넣는다. */
type Clip = { mode: "copy" | "move"; items: RemoteEntry[] };

interface Answer {
  action: "overwrite" | "skip" | "cancel";
  /** 남은 충돌에도 같은 답을 쓴다. */
  all: boolean;
}

interface Conflict {
  name: string;
  canOverwrite: boolean;
  /** 덮어쓸 수 없는 이유. */
  note?: string;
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
  /** 탭을 닫으면 잃는 것이 있으면 경고 문구를, 없으면 null을 알린다. */
  onBusyChange?: (warning: string | null) => void;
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
  const [prefs, setPrefs] = useState<ViewPrefs>(loadViewPrefs);
  const [filter, setFilter] = useState("");
  const [deleting, setDeleting] = useState<{ targets: RemoteEntry[]; summary: DeleteSummary | null; error: string } | null>(null);
  const [properties, setProperties] = useState<RemoteEntry | null>(null);
  const [editing, setEditing] = useState<TextFile | null>(null);
  const [dirty, setDirty] = useState(false);
  // 늦게 도착한 삭제 확인·파일 열기 응답을 거른다.
  const deleteRef = useRef(0);
  const openingRef = useRef(false);
  const [nameDialog, setNameDialog] = useState<NameDialog | null>(null);
  const [clip, setClip] = useState<Clip | null>(null);
  const [conflict, setConflict] = useState<Conflict | null>(null);
  // 오류와 달리 목록을 새로 읽어도 지우지 않는 안내. ×로만 닫는다.
  const [notice, setNotice] = useState("");
  // 겹치는 항목을 확인하는 동안 다른 확인이 끼어들지 못하게 한다.
  const flowRef = useRef(false);
  const [applyAll, setApplyAll] = useState(false);
  // 열려 있는 충돌 안내창의 답을 받을 곳. 한 번에 하나만 묻는다.
  const answerRef = useRef<((answer: Answer) => void) | null>(null);
  // 전송 완료 콜백이 최신 위치와 세션을 보도록 ref로도 들고 있는다.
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
      if (path !== cwdRef.current) setFilter("");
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
    setDeleting(null);
    setProperties(null);
    deleteRef.current += 1;
    sessionRef.current = null;
    setNotice("");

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
        setNotice("다른 확인 창이 열려 있어 취소했습니다");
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
        const reply: Answer = await askConflict({ name: joinRemote(dir, item.name), canOverwrite, remaining });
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

  const transfers = useTransfers(sessionId, (spec, session, completed) => {
    if (sessionRef.current !== session) return;
    if (spec.direction === "delete") setClip(null);
    // 삭제·권한 변경은 실패해도 일부가 바뀌었을 수 있다.
    const changed = completed || spec.direction === "delete" || spec.direction === "chmod";
    if (changed && spec.targetDir === cwdRef.current) void list(session, cwdRef.current);
  });
  const warning = dirty ? "저장하지 않은 편집 내용이 있습니다." : transfers.busy ? "파일 전송이 진행 중이며 중단됩니다." : null;
  const busyRef = useRef(onBusyChange);
  busyRef.current = onBusyChange;
  useEffect(() => {
    busyRef.current?.(warning);
  }, [warning]);
  // 언마운트되면 더는 잃을 것이 없다.
  useEffect(() => () => busyRef.current?.(null), []);

  const startTransfer = (
    direction: "upload" | "download" | "copy",
    name: string,
    command: string,
    args: Record<string, unknown>,
    targetDir?: string,
  ) => transfers.enqueue({ direction, name, command, args, targetDir });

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

  // 필터나 숨김 때문에 안 보이는 항목은 어떤 작업에도 넣지 않는다.
  const shown = viewEntries(entries, prefs, filter);
  const checkedShown = shown.filter((entry) => checked.has(entry.path));
  const current = shown.find((entry) => entry.path === selected?.path) ?? null;

  // 체크한 항목을 고른 폴더에 한꺼번에 받는다. 이미 있는 것은 덮어쓰지 않고 실패로 표시한다.
  const downloadChecked = async () => {
    const picked = checkedShown.filter((entry) => entry.kind !== "other");
    if (!picked.length) return;
    const folder = await open({ directory: true, multiple: false });
    if (typeof folder !== "string") return;
    for (const entry of picked) downloadInto(folder, entry);
    setChecked(new Set());
  };

  // 복사·잘라내기 대상: 체크한 항목이 있으면 그것들, 없으면 선택한 행.
  const actionTargets = () => (checkedShown.length ? checkedShown : current ? [current] : []);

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
      if (notes.length) setNotice(notes.join(" / "));
      return;
    }
    if (!plan.length) {
      setNotice(notes.join(" / "));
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
    if (flowRef.current) {
      setNotice("진행 중인 확인이 끝난 뒤 다시 시도하세요");
      return;
    }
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
    flowRef.current = true;
    try {
      const decided = await collectDecisions(session, dir, items);
      if (decided) await transferClip(decided.plan, [...notes, ...decided.notes], dir);
    } catch (error) {
      setMessage(errorText(error));
    } finally {
      flowRef.current = false;
    }
  };

  // 올리기 전에 겹치는 항목을 모두 물어본다. 같은 이름의 폴더에는 합치고, 그 안의 새 파일은
  // 묻지 않는다. 확인 뒤에 생긴 파일은 백엔드가 덮어쓰지 않고 건너뛴다.
  const uploadPaths = async (paths: string[], dir: string) => {
    const session = sessionRef.current;
    if (!session || !paths.length) return;
    if (answerRef.current || flowRef.current) {
      setNotice("진행 중인 확인이 끝난 뒤 다시 시도하세요");
      return;
    }
    const notes: string[] = [];
    const seen = new Set<string>();
    const unique = paths.filter((path) => {
      const name = localBaseName(path);
      if (!isValidName(name)) notes.push(`올릴 수 없는 이름입니다: ${path}`);
      else if (seen.has(name)) notes.push(`같은 이름이 여러 개라 첫 항목만 올립니다: ${name}`);
      else {
        seen.add(name);
        return true;
      }
      return false;
    });
    flowRef.current = true;
    try {
      const checks: { localPath: string; name: string; check: UploadCheck }[] = [];
      for (const localPath of unique) {
        const name = localBaseName(localPath);
        const check = await invoke<UploadCheck>("sftp_upload_check", { sessionId: session, localPath, remotePath: joinRemote(dir, name) });
        if (sessionRef.current !== session) return;
        checks.push({ localPath, name, check });
      }
      let remaining = checks.reduce((sum, item) => sum + item.check.conflicts.length, 0);
      let remembered: Answer["action"] | null = null;
      const planned: { localPath: string; name: string; overwrite: boolean; merge: string[] | null }[] = [];
      for (const { localPath, name, check } of checks) {
        const replace: string[] = [];
        let overwrite = false;
        let dropped = false;
        let kept = 0;
        for (const found of check.conflicts) {
          remaining -= 1;
          let action: Answer["action"] | null = remembered === "overwrite" && !found.canOverwrite ? "skip" : remembered;
          if (!action) {
            const reply: Answer = await askConflict({
              name: joinRemote(dir, found.path ? `${name}/${found.path}` : name),
              canOverwrite: found.canOverwrite,
              note: found.note || undefined,
              remaining,
            });
            action = reply.action;
            if (reply.all) remembered = reply.action;
          }
          if (action === "cancel" || sessionRef.current !== session) return;
          if (!found.path) {
            if (action === "overwrite") overwrite = true;
            else dropped = true;
          } else if (action === "overwrite") replace.push(found.path);
          else kept += 1;
        }
        if (dropped) notes.push(`건너뛰었습니다: ${name}`);
        else planned.push({ localPath, name, overwrite, merge: check.merge ? replace : null });
        if (kept) notes.push(`건너뛰었습니다: ${name} 안의 ${kept}개`);
      }
      for (const { localPath, name, overwrite, merge } of planned) {
        startTransfer("upload", name, "sftp_upload", { localPath, remotePath: joinRemote(dir, name), overwrite, merge }, dir);
      }
      if (notes.length) setNotice(notes.join(" / "));
    } catch (error) {
      setMessage(errorText(error));
    } finally {
      flowRef.current = false;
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

  const askDelete = async () => {
    const targets = actionTargets();
    if (!targets.length || !sessionId) return;
    const request = ++deleteRef.current;
    setDeleting({ targets, summary: null, error: "" });
    try {
      const summary = await invoke<DeleteSummary>("sftp_delete_scan", { sessionId, paths: targets.map((entry) => entry.path) });
      if (request === deleteRef.current) setDeleting({ targets, summary, error: "" });
    } catch (error) {
      if (request === deleteRef.current) setDeleting({ targets, summary: null, error: errorText(error) });
    }
  };

  const closeDelete = () => {
    deleteRef.current += 1;
    setDeleting(null);
  };

  const confirmDelete = () => {
    if (!deleting?.summary) return;
    const { targets, summary } = deleting;
    transfers.enqueue({
      direction: "delete",
      name: targets.length === 1 ? targets[0].name : `${targets.length}개 항목`,
      command: "sftp_delete",
      args: { paths: targets.map((entry) => entry.path), expected: summary.total },
      targetDir: cwd,
    });
    closeDelete();
  };

  const openEditor = async (entry: RemoteEntry) => {
    const session = sessionRef.current;
    if (editing || !session || openingRef.current || (entry.kind !== "file" && entry.kind !== "symlink")) return;
    openingRef.current = true;
    try {
      const file = await invoke<TextFile>("sftp_read_text", { sessionId: session, path: entry.path });
      if (sessionRef.current === session) setEditing(file);
    } catch (error) {
      setMessage(errorText(error));
    } finally {
      openingRef.current = false;
    }
  };

  const changePrefs = (next: ViewPrefs) => {
    setPrefs(next);
    saveViewPrefs(next);
  };
  const sortBy = (key: SortKey) => changePrefs({ ...prefs, sort: { key, desc: prefs.sort.key === key && !prefs.sort.desc } });
  const sortMark = (key: SortKey) => (prefs.sort.key === key ? (prefs.sort.desc ? " ▼" : " ▲") : "");
  const rename = () => current && setNameDialog({ mode: "rename", value: current.name, target: current });

  // 파일 목록에 포커스가 있을 때만 받는다. 입력칸·대화상자·다른 탭에서는 동작하지 않는다.
  const onTableKey = (event: KeyboardEvent<HTMLDivElement>) => {
    const element = event.target as HTMLElement;
    if (element.matches('input:not([type="checkbox"]), button, select, textarea')) return;
    // 체크박스의 Enter는 선택 행과 상관이 없다.
    if (event.key === "Enter" && element.matches("input")) return;
    // 불러오는 동안에는 화면에 없는 이전 폴더의 항목을 건드리지 않는다.
    if (loading) {
      if (event.key === "F5") event.preventDefault();
      return;
    }
    const command = event.ctrlKey || event.metaKey;
    const move = (step: number) => {
      const index = shown.findIndex((entry) => entry.path === current?.path);
      const next = shown[index < 0 ? 0 : Math.min(Math.max(index + step, 0), shown.length - 1)];
      if (next) setSelected(next);
    };
    if (command && event.key.toLowerCase() === "a") setChecked(new Set(shown.map((entry) => entry.path)));
    else if (event.key === "Delete" || (event.metaKey && event.key === "Backspace")) void askDelete();
    else if (command || event.altKey) return;
    else if (event.key === "F2") rename();
    else if (event.key === "F4") current && void openEditor(current);
    else if (event.key === "F5") refresh();
    else if (event.key === "Backspace") sessionId && cwd !== "/" && void list(sessionId, parentRemote(cwd));
    else if (event.key === "Enter") current && (current.kind === "file" ? void openEditor(current) : openEntry(current));
    else if (event.key === "ArrowDown") move(1);
    else if (event.key === "ArrowUp") move(-1);
    else return;
    event.preventDefault();
  };

  // 두 화면에서 같은 key로 그려, 연결이 끊겨도 편집하던 내용이 남게 한다.
  const editor = editing && (
    <SftpEditor
      key={`editor:${editing.path}`}
      sessionId={sessionId}
      file={editing}
      onDirty={setDirty}
      onSaved={() => refresh()}
      onClose={() => setEditing(null)}
    />
  );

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
        {editor}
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
        {sessionId && <SftpBookmarks storageKey={bookmarkKey(projectId, target)} cwd={cwd} disabled={loading} onGo={(path) => void list(sessionId, path)} />}
        <input
          className="sftp-filter"
          value={filter}
          onChange={(event) => setFilter(event.target.value)}
          onKeyDown={(event) => { if (event.key === "Escape") setFilter(""); }}
          placeholder="이름 필터"
          spellCheck={false}
        />
        <label className="sftp-hidden-toggle">
          <input type="checkbox" checked={prefs.showHidden} onChange={(event) => changePrefs({ ...prefs, showHidden: event.target.checked })} />
          숨김 파일
        </label>
        <button className="secondary small" onClick={() => setNameDialog({ mode: "mkdir", value: "" })} disabled={!sessionId}>새 폴더</button>
        <button className="secondary small" onClick={upload} disabled={!sessionId}>업로드</button>
        <button className="secondary small" onClick={uploadFolders} disabled={!sessionId}>폴더 업로드</button>
        <button className="secondary small" onClick={() => current && void downloadEntry(current)} disabled={loading || (!current || current.kind === "other")}>다운로드</button>
        <button className="secondary small" onClick={downloadChecked} disabled={loading || (!checkedShown.length)}>선택 {checkedShown.length}개 받기</button>
        <button className="secondary small" onClick={() => takeClip("copy")} disabled={loading || (!current && !checkedShown.length)}>복사</button>
        <button className="secondary small" onClick={() => takeClip("move")} disabled={loading || (!current && !checkedShown.length)}>잘라내기</button>
        <button className="secondary small" onClick={rename} disabled={loading || (!current)} title="F2">이름 변경</button>
        <button className="secondary small" onClick={() => current && void openEditor(current)} disabled={loading || (!current || (current.kind !== "file" && current.kind !== "symlink"))} title="F4">편집</button>
        <button className="secondary small" onClick={() => current && setProperties(current)} disabled={loading || (!current)}>속성</button>
        <button className="danger small" onClick={() => void askDelete()} disabled={loading || (!current && !checkedShown.length)} title="Delete">삭제</button>
      </div>
      {message && <div className="sftp-message">{message}<button onClick={() => setMessage("")}>×</button></div>}
      {notice && <div className="sftp-message">{notice}<button onClick={() => setNotice("")}>×</button></div>}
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
      <div className={`sftp-table ${dragging ? "dragging" : ""}`} tabIndex={0} onKeyDown={onTableKey}>
        <div className="sftp-row sftp-head">
          <span /><span />
          <button onClick={() => sortBy("name")}>이름{sortMark("name")}</button>
          <button onClick={() => sortBy("size")}>크기{sortMark("size")}</button>
          <button onClick={() => sortBy("modified")}>수정 시각{sortMark("modified")}</button>
          <span />
        </div>
        {loading && <div className="sftp-empty">불러오는 중...</div>}
        {!loading && !shown.length && <div className="sftp-empty">{entries.length ? "조건에 맞는 항목이 없습니다." : "비어 있습니다."}</div>}
        {!loading && shown.map((entry) => (
          <div
            key={entry.path}
            className={`sftp-row ${current?.path === entry.path ? "selected" : ""} ${dropDir === entry.path ? "drop-target" : ""}`}
            data-drop-dir={entry.kind === "dir" ? entry.path : undefined}
            onClick={() => setSelected(entry)}
            onDoubleClick={() => openEntry(entry)}
          >
            <span onClick={(event) => event.stopPropagation()}>
              <input type="checkbox" checked={checked.has(entry.path)} onChange={() => toggleChecked(entry.path)} aria-label={`${entry.name} 선택`} />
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

      <TransferList items={transfers.items} onCancel={transfers.cancel} onRetry={transfers.retry} onClear={transfers.clearDone} />

      {deleting && <SftpDeleteDialog {...deleting} onConfirm={confirmDelete} onCancel={closeDelete} />}

      {properties && sessionId && (
        <SftpProperties
          key={properties.path}
          sessionId={sessionId}
          entry={properties}
          onClose={() => setProperties(null)}
          onChmod={(mode, recursive) => {
            transfers.enqueue({ direction: "chmod", name: properties.name, command: "sftp_chmod", args: { path: properties.path, mode, recursive }, targetDir: cwd });
            setProperties(null);
          }}
        />
      )}

      {editor}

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
              {conflict.canOverwrite ? "덮어쓰면 기존 파일은 사라집니다." : conflict.note ?? "폴더는 덮어쓸 수 없습니다."}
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
