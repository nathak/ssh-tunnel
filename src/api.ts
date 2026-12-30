import { invoke } from "@tauri-apps/api/core";

/** 백엔드 `ConnectErrorPayload`. 터미널·SFTP 연결이 실패했을 때 오는 값이다. */
export type ConnectError =
  | { kind: "hostKeyUnknown"; fingerprint: string; message: string; target?: SessionTarget }
  | { kind: "hostKeyMismatch"; expected: string; got: string; message: string; target?: SessionTarget }
  | { kind: "other"; message: string };

export type TerminalEvent =
  | { kind: "data"; data: string }
  | { kind: "exit"; code: number }
  | { kind: "closed"; reason: string };

export type EntryKind = "file" | "dir" | "symlink" | "other";

export interface RemoteEntry {
  name: string;
  path: string;
  kind: EntryKind;
  size: number;
  modified?: number | null;
}

export interface SftpOpened {
  sessionId: string;
  home: string;
}

export type TransferEvent =
  | { kind: "started"; total: number }
  | { kind: "progress"; done: number; total: number }
  | { kind: "skipped"; path: string; reason: string; count: number }
  | { kind: "completed" }
  | { kind: "failed"; message: string }
  | { kind: "cancelled" };

export function toConnectError(error: unknown): ConnectError {
  if (typeof error === "object" && error !== null && "kind" in error && "message" in error) {
    return error as ConnectError;
  }
  return { kind: "other", message: typeof error === "string" ? error : String(error) };
}

export const trustHostKey = (projectId: string, fingerprint: string, target: SessionTarget) =>
  invoke<void>("trust_host_key", { projectId, fingerprint, target });

export const resetHostKey = (projectId: string, target: SessionTarget) =>
  invoke<void>("reset_host_key", { projectId, target });

/** 원격 경로는 항상 POSIX 방식(`/`)으로 이어 붙인다. */
export function joinRemote(dir: string, name: string) {
  return dir.endsWith("/") ? `${dir}${name}` : `${dir}/${name}`;
}

export function parentRemote(path: string) {
  const trimmed = path.length > 1 ? path.replace(/\/+$/, "") : path;
  const index = trimmed.lastIndexOf("/");
  return index <= 0 ? "/" : trimmed.slice(0, index);
}

// Mirrors the backend rules; the backend stays the authority.
export function isValidName(name: string) {
  return name !== "" && name !== "." && name !== ".." && !/[/\0]/.test(name);
}

export function isSameOrDescendant(dir: string, source: string) {
  return dir === source || dir.startsWith(`${source.replace(/\/+$/, "")}/`);
}

/** `이름 (2).확장자`처럼 겹치지 않는 이름을 고른다. */
export function suggestCopyName(name: string, taken: Set<string>) {
  const dot = name.lastIndexOf(".");
  const stem = dot > 0 ? name.slice(0, dot) : name;
  const extension = dot > 0 ? name.slice(dot) : "";
  let index = 2;
  while (taken.has(`${stem} (${index})${extension}`)) index += 1;
  return `${stem} (${index})${extension}`;
}

/** 로컬 경로(Windows의 `\` 포함)에서 파일 이름만 뽑는다. */
export function localBaseName(path: string) {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

export function formatBytes(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value >= 100 ? 0 : 1)} ${units[unit]}`;
}

/** 터미널/SFTP가 접속하는 대상. Bastion이거나 포트포워딩 대상(터널)이다. */
export type SessionTarget = { type: "bastion" } | { type: "tunnel"; tunnelId: string };
export type TabKind = "ssh" | "sftp";

export interface WorkTab {
  id: string;
  kind: TabKind;
  target: SessionTarget;
  /** 같은 종류·대상의 탭을 만들 때 정한 번호. 닫아도 다시 매기지 않아 제목이 바뀌지 않는다. */
  seq: number;
  /** 저장하지 않기로 한 비밀번호/키 암호. 메모리에만 두고 이 탭이 닫히면 사라진다. */
  secret?: string;
}

/** 포트포워딩 대상 서버에 접속하기 위해 저장된 정보(비밀 값은 키체인에 있다). */
export interface TargetSsh {
  username: string;
  authType: "password" | "pem";
  pemPath: string;
  hasSecret: boolean;
  hostKeyFingerprint?: string | null;
}

export const sameTarget = (a: SessionTarget, b: SessionTarget) =>
  a.type === b.type && (a.type === "bastion" || (b.type === "tunnel" && a.tunnelId === b.tunnelId));

/** 백엔드 `TunnelStatsSnapshot`. 실행 중인 프로젝트의 리슨 포트 한 개의 현황이다. */
export interface TunnelStatsSnapshot {
  tunnelId: string;
  name: string;
  local: string;
  remote: string;
  listening: boolean;
  active: number;
  total: number;
  bytesUp: number;
  bytesDown: number;
  runStartedAt: number;
  sampledAt: number;
  /** Bastion과의 SSH 세션이 지금 살아 있는지. */
  sessionUp: boolean;
  /** 대상 서버로 마지막 채널을 연 시각(0이면 아직 없음). */
  lastOkAt: number;
  lastErrorAt: number;
  lastError?: string | null;
}

export const tunnelStats = (projectId: string) =>
  invoke<TunnelStatsSnapshot[]>("tunnel_stats", { projectId });

/** 사용자가 누를 때만 대상마다 짧은 연결을 한 번 시도해 실제로 닿는지 확인한다. */
export const probeTunnels = (projectId: string) =>
  invoke<TunnelStatsSnapshot[]>("probe_tunnels", { projectId });

export type NodeState = "closed" | "reconnecting" | "error" | "busy" | "ready";

/** 리슨 포트 하나의 실제 상태. 포트가 열려 있다는 사실만으로 정상이라고 보지 않는다. */
export function nodeState(item: TunnelStatsSnapshot): NodeState {
  if (!item.listening) return "closed";
  if (!item.sessionUp) return "reconnecting";
  if (item.lastErrorAt > item.lastOkAt) return "error";
  return item.active > 0 ? "busy" : "ready";
}

const WORST: NodeState[] = ["error", "reconnecting", "busy", "ready", "closed"];

/** 여러 상태 중 가장 주의가 필요한 것을 고른다. */
export const worstState = (states: NodeState[]): NodeState =>
  WORST.find((state) => states.includes(state)) ?? "closed";

export const STATE_LABEL: Record<NodeState, string> = {
  closed: "중지됨",
  reconnecting: "재연결 중",
  error: "대상 오류",
  busy: "전송 중",
  ready: "대기",
};

/** 업로드하면 겹치는 항목. `path`는 올리는 항목 안의 상대 경로이며, 항목 자체는 빈 문자열이다. */
export interface UploadConflict {
  path: string;
  canOverwrite: boolean;
  note: string;
}

export interface UploadCheck {
  /** 같은 이름의 폴더가 있어 그 안에 합쳐야 한다. */
  merge: boolean;
  conflicts: UploadConflict[];
}

export interface RemoteStat {
  path: string;
  kind: EntryKind;
  size: number;
  modified: number | null;
  mode: number | null;
  uid: number | null;
  gid: number | null;
  user: string | null;
  group: string | null;
  linkTarget: string | null;
}

export interface DeleteSummary {
  files: number;
  dirs: number;
  links: number;
  others: number;
  bytes: number;
  total: number;
}

/** 읽은 시점의 파일 상태. 저장할 때 다른 곳에서 바뀌었는지 비교한다. */
export interface Stamp {
  size: number;
  mtime: number | null;
}

export interface TextFile {
  path: string;
  text: string;
  eol: "lf" | "crlf";
  editable: boolean;
  stamp: Stamp;
}

export type SaveResult = { kind: "saved"; stamp: Stamp } | { kind: "changed"; stamp: Stamp };
