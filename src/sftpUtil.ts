import type { RemoteEntry, SessionTarget } from "./api";

export type SortKey = "name" | "size" | "modified";
export interface SortState {
  key: SortKey;
  desc: boolean;
}
export interface ViewPrefs {
  sort: SortState;
  showHidden: boolean;
}

const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

/** 화면에 보일 항목. 폴더를 먼저 두고 그 안에서 고른 열로 정렬한다. */
export function viewEntries(entries: RemoteEntry[], { sort, showHidden }: ViewPrefs, filter: string) {
  const needle = filter.trim().toLowerCase();
  const compare = (a: RemoteEntry, b: RemoteEntry) => {
    const byName = collator.compare(a.name, b.name);
    const value = sort.key === "size" ? a.size - b.size || byName : sort.key === "modified" ? (a.modified ?? 0) - (b.modified ?? 0) || byName : byName;
    return sort.desc ? -value : value;
  };
  return entries
    .filter((entry) => (showHidden || !entry.name.startsWith(".")) && (!needle || entry.name.toLowerCase().includes(needle)))
    .sort((a, b) => Number(b.kind === "dir") - Number(a.kind === "dir") || compare(a, b));
}

export function modeString(mode: number) {
  return [..."rwxrwxrwx"].map((letter, index) => (mode & (0o400 >> index) ? letter : "-")).join("");
}

export const parseOctal = (value: string) => (/^[0-7]{3,4}$/.test(value) ? parseInt(value, 8) : null);

/** localStorage는 꺼져 있거나 내용이 깨졌을 수 있다. 그럴 때는 기본값을 쓴다. */
function load(key: string): unknown {
  try {
    return JSON.parse(localStorage.getItem(key) ?? "null");
  } catch {
    return null;
  }
}

function store(key: string, value: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // 저장하지 못해도 이번 화면에서는 그대로 동작한다.
  }
}

const VIEW_KEY = "sftp:view";

export function loadViewPrefs(): ViewPrefs {
  const saved = load(VIEW_KEY) as Partial<ViewPrefs> | null;
  const key = saved?.sort?.key;
  return {
    sort: { key: key === "size" || key === "modified" ? key : "name", desc: saved?.sort?.desc === true },
    showHidden: saved?.showHidden !== false,
  };
}

export const saveViewPrefs = (prefs: ViewPrefs) => store(VIEW_KEY, prefs);

// 같은 프로젝트라도 Bastion과 터널 대상은 서로 다른 서버다.
export const bookmarkKey = (projectId: string, target: SessionTarget) =>
  `sftp:bookmarks:${projectId}:${target.type === "tunnel" ? target.tunnelId : "bastion"}`;

export function loadBookmarks(key: string) {
  const saved = load(key);
  return Array.isArray(saved) ? saved.filter((item): item is string => typeof item === "string") : [];
}

export const saveBookmarks = (key: string, paths: string[]) => store(key, paths.slice(0, 50));
