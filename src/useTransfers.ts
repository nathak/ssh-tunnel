import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { TransferEvent } from "./api";

export interface TransferSpec {
  direction: "upload" | "download" | "copy" | "delete" | "chmod";
  name: string;
  command: string;
  args: Record<string, unknown>;
  /** 결과가 바뀌는 원격 폴더. 끝났을 때 보고 있으면 새로 고친다. */
  targetDir?: string;
}

export interface TransferItem {
  key: string;
  spec: TransferSpec;
  state: "queued" | "running" | "completed" | "failed" | "cancelled";
  done: number;
  total: number;
  /** 일부러 뺐거나 처리하지 못한 항목. 앞의 몇 개만 들고 있는다. */
  skipped: string[];
  skippedCount: number;
  message?: string;
  transferId?: string;
}

const MAX_PARALLEL = 3;
const SKIPPED_SHOWN = 20;

/** 삭제와 권한 변경은 확인한 직후 바로 실행하고, 다시 시도하지 않는다. */
export const isFileTransfer = (spec: TransferSpec) => spec.direction !== "delete" && spec.direction !== "chmod";

const fresh = { done: 0, total: 0, skipped: [] as string[], skippedCount: 0, message: undefined, transferId: undefined };
const errorText = (error: unknown) => (typeof error === "string" ? error : String(error));

export function useTransfers(sessionId: string | null, onFinished: (spec: TransferSpec, session: string, completed: boolean) => void) {
  const [items, setItems] = useState<TransferItem[]>([]);
  const started = useRef(new Set<string>());
  // transferId를 받기 전에 취소한 항목.
  const cancelled = useRef(new Set<string>());
  const finishedRef = useRef(onFinished);
  finishedRef.current = onFinished;

  const update = (key: string, patch: (item: TransferItem) => Partial<TransferItem>) =>
    setItems((current) => current.map((item) => (item.key === key ? { ...item, ...patch(item) } : item)));

  const stop = (transferId: string) => invoke("sftp_cancel", { transferId }).catch(() => undefined);

  const run = ({ key, spec }: TransferItem, session: string) => {
    const finish = (state: TransferItem["state"], message?: string) => {
      update(key, () => ({ state, message }));
      cancelled.current.delete(key);
      finishedRef.current(spec, session, state === "completed");
    };
    const channel = new Channel<TransferEvent>();
    channel.onmessage = (event) => {
      if (event.kind === "started") update(key, () => ({ total: event.total }));
      else if (event.kind === "progress") update(key, () => ({ done: event.done, total: event.total }));
      else if (event.kind === "skipped") {
        update(key, (item) => ({
          skippedCount: item.skippedCount + event.count,
          skipped: item.skipped.length < SKIPPED_SHOWN ? [...item.skipped, `${event.path} — ${event.reason}`] : item.skipped,
        }));
      } else if (event.kind === "failed") finish("failed", event.message);
      else finish(event.kind);
    };
    invoke<string>(spec.command, { ...spec.args, sessionId: session, onEvent: channel })
      .then((transferId) => {
        update(key, () => ({ transferId }));
        if (cancelled.current.delete(key)) stop(transferId);
      })
      .catch((error) => finish("failed", errorText(error)));
  };

  // 오래 기다린 것부터(목록의 아래쪽) 동시에 MAX_PARALLEL개까지 시작한다.
  useEffect(() => {
    if (!sessionId) return;
    let free = MAX_PARALLEL - items.filter((item) => item.state === "running" && isFileTransfer(item.spec)).length;
    for (const item of [...items].reverse()) {
      if (item.state !== "queued" || started.current.has(item.key)) continue;
      if (isFileTransfer(item.spec) && free-- <= 0) continue;
      started.current.add(item.key);
      update(item.key, () => ({ state: "running" }));
      run(item, sessionId);
    }
  }, [items, sessionId]);

  const enqueue = (spec: TransferSpec) =>
    setItems((current) => [{ key: crypto.randomUUID(), spec, state: "queued", ...fresh }, ...current]);

  const cancel = (item: TransferItem) => {
    if (item.state === "queued") update(item.key, () => ({ state: "cancelled" }));
    else if (item.transferId) stop(item.transferId);
    else cancelled.current.add(item.key);
  };

  // 다시 시도는 새 항목으로 만든다. 늦게 도착한 이전 시도의 이벤트가 섞이지 않는다.
  const retry = (item: TransferItem) => {
    setItems((current) => current.filter((other) => other.key !== item.key));
    enqueue(item.spec);
  };

  const clearDone = () => setItems((current) => current.filter((item) => item.state === "running" || item.state === "queued"));

  const busy = items.some((item) => item.state === "running" || item.state === "queued");

  return { items, busy, enqueue, cancel, retry, clearDone };
}
