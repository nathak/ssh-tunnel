import { formatBytes } from "../api";
import { isFileTransfer } from "../useTransfers";
import type { TransferItem, TransferSpec } from "../useTransfers";

const ICONS: Record<TransferSpec["direction"], string> = { upload: "↑", download: "↓", copy: "⧉", delete: "✕", chmod: "⚙" };

interface Props {
  items: TransferItem[];
  onCancel: (item: TransferItem) => void;
  onRetry: (item: TransferItem) => void;
  onClear: () => void;
}

export function TransferList({ items, onCancel, onRetry, onClear }: Props) {
  if (!items.length) return null;
  return (
    <div className="transfer-list">
      <div className="transfer-title">
        전송
        <button onClick={onClear}>완료 항목 지우기</button>
      </div>
      {items.map((item) => {
        const files = isFileTransfer(item.spec);
        const amount = files ? `${formatBytes(item.done)} / ${formatBytes(item.total)}` : `${item.done} / ${item.total}개`;
        const stopped = item.state === "failed" || item.state === "cancelled";
        return (
          <div key={item.key} className={`transfer-item ${item.state}`}>
            <span className="transfer-name" title={item.spec.name}>{ICONS[item.spec.direction]} {item.spec.name}</span>
            <progress value={item.state === "completed" ? 1 : item.done} max={item.state === "completed" ? 1 : item.total || 1} />
            <span className="transfer-state" title={[item.message, ...item.skipped].filter(Boolean).join("\n")}>
              {item.state === "queued" && "대기 중"}
              {item.state === "running" && amount}
              {item.state === "completed" && (item.skippedCount ? `완료 · 확인할 항목 ${item.skippedCount}개` : "완료")}
              {item.state === "cancelled" && "취소됨"}
              {item.state === "failed" && `실패: ${item.message ?? ""}`}
            </span>
            {(item.state === "running" || item.state === "queued") && <button className="secondary small" onClick={() => onCancel(item)}>취소</button>}
            {stopped && files && <button className="secondary small" onClick={() => onRetry(item)}>다시 시도</button>}
          </div>
        );
      })}
    </div>
  );
}
