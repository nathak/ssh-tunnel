import { useEffect, useRef, useState } from "react";
import { formatBytes, nodeState, probeTunnels, STATE_LABEL, tunnelStats } from "../api";
import type { TunnelStatsSnapshot } from "../api";
import { PortTopology } from "./PortTopology";

const POLL_MS = 2000;
const HISTORY = 60;
const WIDTH = 160;
const HEIGHT = 36;

interface Sample {
  up: number;
  down: number;
}

interface History {
  runStartedAt: number;
  lastUp: number;
  lastDown: number;
  lastAt: number;
  samples: Sample[];
}

interface Props {
  projectId: string;
  /** 터널 구역이 보일 때만 조회한다. 숨겨진 탭에서는 멈춘다. */
  visible: boolean;
  running: boolean;
  /** 구조도의 Bastion 노드에 보여 줄 `사용자@호스트:포트`. */
  bastionLabel: string;
}

function sparkPoints(values: number[], max: number) {
  if (!values.length) return "";
  const step = WIDTH / (HISTORY - 1);
  const offset = (HISTORY - values.length) * step;
  return values
    .map((value, index) => `${(offset + index * step).toFixed(1)},${(HEIGHT - 2 - (value / max) * (HEIGHT - 4)).toFixed(1)}`)
    .join(" ");
}

/** 리슨 중인 로컬 포트마다 상태, 연결 수, 전송 속도 그래프를 보여 준다. */
export function PortActivity({ projectId, visible, running, bastionLabel }: Props) {
  const [view, setView] = useState<"map" | "cards">("map");
  const [probing, setProbing] = useState(false);
  const [probeError, setProbeError] = useState("");
  const [snapshots, setSnapshots] = useState<TunnelStatsSnapshot[]>([]);
  const [, setTick] = useState(0);
  const histories = useRef(new Map<string, History>());

  useEffect(() => {
    if (!visible) return;
    // 숨겨져 있던 동안의 평균이 첫 속도로 찍히지 않도록 기준점을 버린다.
    histories.current.clear();
    let cancelled = false;
    let timer: number | undefined;

    const record = (items: TunnelStatsSnapshot[]) => {
      const known = histories.current;
      for (const item of items) {
        const entry = known.get(item.tunnelId);
        // 재시작하면 카운터가 0부터 다시 시작하므로 이전 그래프를 버린다.
        if (!entry || entry.runStartedAt !== item.runStartedAt || item.bytesUp < entry.lastUp || item.bytesDown < entry.lastDown) {
          known.set(item.tunnelId, { runStartedAt: item.runStartedAt, lastUp: item.bytesUp, lastDown: item.bytesDown, lastAt: item.sampledAt, samples: [] });
          continue;
        }
        const seconds = Math.max((item.sampledAt - entry.lastAt) / 1000, 0.001);
        entry.samples.push({ up: (item.bytesUp - entry.lastUp) / seconds, down: (item.bytesDown - entry.lastDown) / seconds });
        if (entry.samples.length > HISTORY) entry.samples.shift();
        entry.lastUp = item.bytesUp;
        entry.lastDown = item.bytesDown;
        entry.lastAt = item.sampledAt;
      }
    };

    // setInterval 대신 응답을 받은 뒤 다음 조회를 예약해서, 느린 호출이 겹쳐 쌓이지 않게 한다.
    const poll = async () => {
      try {
        const items = await tunnelStats(projectId);
        if (cancelled) return;
        record(items);
        setSnapshots(items);
        setTick((value) => value + 1);
      } catch {
        if (cancelled) return;
      }
      if (!cancelled && running && document.visibilityState === "visible") timer = window.setTimeout(poll, POLL_MS);
    };
    void poll();

    const onVisibility = () => {
      if (document.visibilityState !== "visible") {
        window.clearTimeout(timer);
      } else if (running) {
        window.clearTimeout(timer);
        void poll();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [projectId, visible, running]);

  if (!snapshots.length) {
    return <div className="empty-table">{running ? "포트 현황을 불러오는 중..." : "연결하면 리슨 중인 포트 현황이 표시됩니다."}</div>;
  }

  const probe = async () => {
    setProbing(true);
    setProbeError("");
    try {
      const fresh = await probeTunnels(projectId);
      // 속도 샘플 간격이 깨지지 않도록 기록은 건드리지 않고 표시만 새로 고친다.
      setSnapshots(fresh);
    } catch (error) {
      setProbeError(typeof error === "string" ? error : String(error));
    } finally {
      setProbing(false);
    }
  };

  const latest = (item: TunnelStatsSnapshot) => {
    const samples = histories.current.get(item.tunnelId)?.samples ?? [];
    const last = samples[samples.length - 1];
    return { item, up: last?.up ?? 0, down: last?.down ?? 0 };
  };

  return (
    <>
      <div className="view-switch" role="tablist" aria-label="보기 방식">
        <button role="tab" aria-selected={view === "map"} className={view === "map" ? "active" : ""} onClick={() => setView("map")}>구조도</button>
        <button role="tab" aria-selected={view === "cards"} className={view === "cards" ? "active" : ""} onClick={() => setView("cards")}>카드</button>
      </div>
      <div className="probe-row">
        <button
          className="secondary small"
          onClick={() => void probe()}
          disabled={!running || probing}
          title="대상 서버마다 짧은 연결을 한 번 시도해 실제로 닿는지 확인합니다. 일부 서버(MySQL 등)는 이를 비정상 접속으로 셀 수 있으니 자주 누르지 마세요."
        >
          {probing ? "확인 중..." : "대상 연결 확인"}
        </button>
        {probeError && <span className="probe-error">{probeError}</span>}
      </div>
      {view === "map" ? (
        <PortTopology rows={snapshots.map(latest)} bastionLabel={bastionLabel} />
      ) : (
    <div className="port-cards">
      {snapshots.map((item) => {
        const samples = histories.current.get(item.tunnelId)?.samples ?? [];
        const ups = samples.map((sample) => sample.up);
        const downs = samples.map((sample) => sample.down);
        const max = Math.max(1, ...ups, ...downs);
        const up = ups[ups.length - 1] ?? 0;
        const down = downs[downs.length - 1] ?? 0;
        const state = nodeState(item);
        return (
          <article key={item.tunnelId} className={`port-card ${state}`}>
            <header>
              <span className={`port-dot ${state}`} />
              <strong title={item.name}>{item.name || item.local}</strong>
              <small title={item.lastError ?? ""}>{STATE_LABEL[state]}</small>
            </header>
            <p className="port-route">{item.local} → Bastion → {item.remote}</p>
            <svg viewBox={`0 0 ${WIDTH} ${HEIGHT}`} className="port-spark" role="img" aria-label={`${item.name} 전송 속도 그래프`}>
              <line x1="0" y1={HEIGHT - 1} x2={WIDTH} y2={HEIGHT - 1} className="spark-base" />
              <polyline points={sparkPoints(downs, max)} className="spark-down" fill="none" />
              <polyline points={sparkPoints(ups, max)} className="spark-up" fill="none" />
            </svg>
            <dl className="port-stats">
              <div><dt>접속 중</dt><dd>{item.active}</dd></div>
              <div><dt>누적 연결</dt><dd>{item.total}</dd></div>
              <div><dt>↑ 업로드</dt><dd>{formatBytes(up)}/s</dd></div>
              <div><dt>↓ 다운로드</dt><dd>{formatBytes(down)}/s</dd></div>
              <div><dt>총 ↑</dt><dd>{formatBytes(item.bytesUp)}</dd></div>
              <div><dt>총 ↓</dt><dd>{formatBytes(item.bytesDown)}</dd></div>
            </dl>
          </article>
        );
      })}
    </div>
      )}
    </>
  );
}
