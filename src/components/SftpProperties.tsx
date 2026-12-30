import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { formatBytes } from "../api";
import type { EntryKind, RemoteEntry, RemoteStat } from "../api";
import { modeString, parseOctal } from "../sftpUtil";

const KINDS: Record<EntryKind, string> = { file: "파일", dir: "폴더", symlink: "심볼릭 링크", other: "특수 파일" };
const WHO = ["소유자", "그룹", "기타"];
const octal = (mode: number) => mode.toString(8).padStart(3, "0");

interface Props {
  sessionId: string;
  entry: RemoteEntry;
  onClose: () => void;
  onChmod: (mode: number, recursive: boolean) => void;
}

export function SftpProperties({ sessionId, entry, onClose, onChmod }: Props) {
  const [stat, setStat] = useState<RemoteStat | null>(null);
  const [error, setError] = useState("");
  const [input, setInput] = useState("");
  const [recursive, setRecursive] = useState(false);

  useEffect(() => {
    let cancelled = false;
    invoke<RemoteStat>("sftp_stat", { sessionId, path: entry.path })
      .then((result) => {
        if (cancelled) return;
        setStat(result);
        if (result.mode !== null) setInput(octal(result.mode));
      })
      .catch((reason) => !cancelled && setError(String(reason)));
    return () => { cancelled = true; };
  }, [sessionId, entry.path]);

  const mode = parseOctal(input);
  const changeable = stat?.kind === "file" || stat?.kind === "dir";
  const toggle = (bit: number) => setInput(octal((mode ?? 0) ^ bit));
  const owner = (name: string | null, id: number | null) => (name ? `${name} (${id ?? "?"})` : id ?? "알 수 없음");

  return (
    <div className="modal-backdrop" role="presentation" onMouseDown={onClose}>
      <section
        className="name-dialog"
        role="dialog"
        aria-modal="true"
        onMouseDown={(event) => event.stopPropagation()}
        onKeyDown={(event) => { if (event.key === "Escape") onClose(); }}
      >
        <h3 className="conflict-title">{entry.name} 속성</h3>
        {error && <p className="conflict-text">{error}</p>}
        {!stat && !error && <p className="conflict-text">불러오는 중...</p>}
        {stat && (
          <>
            <dl className="sftp-props">
              <dt>종류</dt><dd>{KINDS[stat.kind]}</dd>
              <dt>경로</dt><dd>{stat.path}</dd>
              {stat.linkTarget !== null && <><dt>가리키는 곳</dt><dd>{stat.linkTarget}</dd></>}
              <dt>크기</dt><dd>{formatBytes(stat.size)} ({stat.size.toLocaleString()}바이트)</dd>
              <dt>수정 시각</dt><dd>{stat.modified ? new Date(stat.modified * 1000).toLocaleString() : "알 수 없음"}</dd>
              <dt>소유자</dt><dd>{owner(stat.user, stat.uid)}</dd>
              <dt>그룹</dt><dd>{owner(stat.group, stat.gid)}</dd>
              <dt>권한</dt><dd>{stat.mode === null ? "알 수 없음" : `${modeString(stat.mode)} (${octal(stat.mode)})`}</dd>
            </dl>
            {changeable && (
              <>
                <div className="sftp-perms">
                  <span /><span>읽기</span><span>쓰기</span><span>실행</span>
                  {WHO.map((who, row) => (
                    <div key={who} className="sftp-perms-row">
                      <span>{who}</span>
                      {[0, 1, 2].map((column) => {
                        const bit = 0o400 >> (row * 3 + column);
                        return <input key={column} type="checkbox" aria-label={`${who} ${["읽기", "쓰기", "실행"][column]}`} checked={!!((mode ?? 0) & bit)} onChange={() => toggle(bit)} />;
                      })}
                    </div>
                  ))}
                </div>
                <input value={input} onChange={(event) => setInput(event.target.value)} aria-label="8진수 권한" maxLength={4} />
                {stat.kind === "dir" && (
                  <label className="conflict-all">
                    <input type="checkbox" checked={recursive} onChange={(event) => setRecursive(event.target.checked)} />
                    하위 항목에도 적용 (링크 제외, 파일의 실행 권한은 원래 있던 파일만)
                  </label>
                )}
              </>
            )}
          </>
        )}
        <div className="hostkey-actions">
          {changeable && <button className="primary" disabled={mode === null} onClick={() => mode !== null && onChmod(mode, recursive)}>권한 적용</button>}
          <button className="secondary" autoFocus onClick={onClose}>닫기</button>
        </div>
      </section>
    </div>
  );
}
