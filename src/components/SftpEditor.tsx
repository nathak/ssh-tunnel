import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { SaveResult, TextFile } from "../api";

interface Props {
  /** 연결이 끊긴 동안은 null이며 저장할 수 없다. */
  sessionId: string | null;
  file: TextFile;
  onDirty: (dirty: boolean) => void;
  onSaved: () => void;
  onClose: () => void;
}

export function SftpEditor({ sessionId, file, onDirty, onSaved, onClose }: Props) {
  const [text, setText] = useState(file.text);
  const [saved, setSaved] = useState(file.text);
  const [stamp, setStamp] = useState(file.stamp);
  const [saving, setSaving] = useState(false);
  const [status, setStatus] = useState("");
  const savingRef = useRef(false);
  const dirty = text !== saved;

  useEffect(() => {
    onDirty(dirty);
  }, [dirty, onDirty]);
  useEffect(() => () => onDirty(false), [onDirty]);

  const save = async () => {
    if (savingRef.current || !sessionId || !file.editable || !dirty) return;
    savingRef.current = true;
    setSaving(true);
    setStatus("저장하는 중...");
    const content = text;
    const write = (force: boolean) =>
      invoke<SaveResult>("sftp_write_text", { sessionId, path: file.path, text: content, eol: file.eol, expected: stamp, force });
    try {
      let result = await write(false);
      if (result.kind === "changed") {
        if (!window.confirm("다른 곳에서 파일이 바뀌었습니다. 지금 내용으로 덮어쓸까요?")) {
          setStatus("저장하지 않았습니다.");
          return;
        }
        result = await write(true);
      }
      setStamp(result.stamp);
      setSaved(content);
      setStatus("저장했습니다.");
      onSaved();
    } catch (error) {
      setStatus(String(error));
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  const close = () => {
    if (savingRef.current) return;
    if (!dirty || window.confirm("저장하지 않은 내용이 있습니다. 버리고 닫을까요?")) onClose();
  };

  return (
    <div
      className="sftp-editor"
      role="dialog"
      aria-label="텍스트 편집기"
      onKeyDown={(event) => {
        if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s") {
          event.preventDefault();
          void save();
        } else if (event.key === "Escape") close();
      }}
    >
      <div className="sftp-editor-bar">
        <span title={file.path}>{file.path}{dirty && " *"}</span>
        <span className="sftp-editor-status">{!sessionId ? "서버에 다시 연결해야 저장할 수 있습니다." : file.editable ? status : "줄바꿈이 섞여 있어 읽기 전용입니다."}</span>
        <button className="primary small" onClick={() => void save()} disabled={saving || !dirty || !file.editable || !sessionId}>저장</button>
        <button className="secondary small" onClick={close} disabled={saving}>닫기</button>
      </div>
      <textarea autoFocus wrap="off" spellCheck={false} readOnly={!file.editable || saving} value={text} onChange={(event) => setText(event.target.value)} />
    </div>
  );
}
