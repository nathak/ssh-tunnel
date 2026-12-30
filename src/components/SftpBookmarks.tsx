import { useState } from "react";
import { loadBookmarks, saveBookmarks } from "../sftpUtil";

interface Props {
  storageKey: string;
  cwd: string;
  disabled: boolean;
  onGo: (path: string) => void;
}

export function SftpBookmarks({ storageKey, cwd, disabled, onGo }: Props) {
  const [paths, setPaths] = useState(() => loadBookmarks(storageKey));
  const marked = paths.includes(cwd);
  const toggle = () => {
    // 다른 탭에서 바꿨을 수 있으니 저장된 목록을 다시 읽어 고친다.
    const current = loadBookmarks(storageKey);
    const next = marked ? current.filter((path) => path !== cwd) : [cwd, ...current.filter((path) => path !== cwd)];
    saveBookmarks(storageKey, next);
    setPaths(next);
  };
  return (
    <>
      <button className="secondary small" onClick={toggle} disabled={disabled || !cwd} title={marked ? "즐겨찾기에서 빼기" : "이 폴더를 즐겨찾기에 추가"}>
        {marked ? "★" : "☆"}
      </button>
      <select
        className="sftp-bookmarks"
        value=""
        disabled={disabled || !paths.length}
        onFocus={() => setPaths(loadBookmarks(storageKey))}
        onChange={(event) => onGo(event.target.value)}
        aria-label="즐겨찾기"
      >
        <option value="" disabled>즐겨찾기</option>
        {paths.map((path) => <option key={path} value={path}>{path}</option>)}
      </select>
    </>
  );
}
