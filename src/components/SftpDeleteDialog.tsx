import { formatBytes } from "../api";
import type { DeleteSummary, RemoteEntry } from "../api";

const NAMES_SHOWN = 5;

interface Props {
  targets: RemoteEntry[];
  /** 서버를 다 세기 전에는 null이며, 그동안은 삭제할 수 없다. */
  summary: DeleteSummary | null;
  error: string;
  onConfirm: () => void;
  onCancel: () => void;
}

export function SftpDeleteDialog({ targets, summary, error, onConfirm, onCancel }: Props) {
  const counts = summary && [
    summary.files && `파일 ${summary.files}개(${formatBytes(summary.bytes)})`,
    summary.dirs && `폴더 ${summary.dirs}개`,
    summary.links && `링크 ${summary.links}개`,
    summary.others && `특수 파일 ${summary.others}개`,
  ].filter(Boolean).join(", ");
  return (
    <div className="modal-backdrop" role="presentation" onMouseDown={onCancel}>
      <section
        className="name-dialog"
        role="alertdialog"
        aria-modal="true"
        onMouseDown={(event) => event.stopPropagation()}
        onKeyDown={(event) => { if (event.key === "Escape") onCancel(); }}
      >
        <h3 className="conflict-title">{targets.length === 1 ? `'${targets[0].name}'` : `${targets.length}개 항목`}을(를) 삭제할까요?</h3>
        {targets.length > 1 && (
          <p className="conflict-text">{targets.slice(0, NAMES_SHOWN).map((entry) => entry.name).join(", ")}{targets.length > NAMES_SHOWN && " 외"}</p>
        )}
        <p className="conflict-text">{error || (counts ? `삭제 대상: ${counts}. 되돌릴 수 없습니다.` : "삭제 대상을 세는 중...")}</p>
        {!!summary?.links && <p className="conflict-text">링크는 링크만 지우며, 가리키는 대상은 지우지 않습니다.</p>}
        <div className="hostkey-actions">
          <button className="danger" onClick={onConfirm} disabled={!summary}>삭제</button>
          <button className="secondary" autoFocus onClick={onCancel}>취소</button>
        </div>
      </section>
    </div>
  );
}
