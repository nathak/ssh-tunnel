import { formatBytes, nodeState, STATE_LABEL, worstState } from "../api";
import type { NodeState, TunnelStatsSnapshot } from "../api";

export interface PortRate {
  item: TunnelStatsSnapshot;
  up: number;
  down: number;
}

interface Props {
  rows: PortRate[];
  bastionLabel: string;
}

const WIDTH = 940;
const ROW = 98;
const NODE_W = 230;
const NODE_H = 74;
const LEFT_X = 12;
const RIGHT_X = WIDTH - NODE_W - 12;
const MID_X = (WIDTH - NODE_W) / 2;
const TOP = 24;

/** 한글 같은 전각 문자는 영문 두 글자 폭으로 세어서 노드 안에 들어가게 자른다. */
function clip(text: string, max: number) {
  let used = 0;
  let out = "";
  for (const char of text) {
    const width = char.charCodeAt(0) > 0x2e7f ? 2 : 1;
    if (used + width > max) return `${out}…`;
    used += width;
    out += char;
  }
  return out;
}

const rate = (value: number) => `${formatBytes(value)}/s`;

/** 처리량이 클수록 굵게(로그 스케일). 흐름이 없으면 가는 선이다. */
const widthFor = (value: number) => 1.5 + Math.min(5, Math.log10(1 + value));

function curve(x1: number, y1: number, x2: number, y2: number) {
  const mid = (x1 + x2) / 2;
  return `M${x1},${y1} C${mid},${y1} ${mid},${y2} ${x2},${y2}`;
}

const when = (millis: number) => new Date(millis).toLocaleTimeString();

interface TargetNode {
  remote: string;
  up: number;
  down: number;
  active: number;
  total: number;
  bytesUp: number;
  bytesDown: number;
  state: NodeState;
  names: string[];
  error?: string;
}

interface NodeProps {
  x: number;
  y: number;
  state: NodeState;
  title: string;
  tooltip: string;
  lines: string[];
}

function Node({ x, y, state, title, tooltip, lines }: NodeProps) {
  return (
    <g className={`topo-node ${state}`}>
      <title>{tooltip}</title>
      <rect x={x} y={y} width={NODE_W} height={NODE_H} rx="10" />
      <circle cx={x + 16} cy={y + 18} r="4.5" className="topo-dot" />
      <text x={x + 28} y={y + 22} className="topo-title">{clip(title, 16)}</text>
      <text x={x + NODE_W - 10} y={y + 21} className="topo-state" textAnchor="end">{STATE_LABEL[state]}</text>
      {lines.map((line, index) => (
        <text key={index} x={x + 14} y={y + 38 + index * 14} className={index === 0 ? "topo-sub" : "topo-traffic"}>{line}</text>
      ))}
    </g>
  );
}

/** 로컬 포트 → Bastion → 대상 서버 구조도. 노드 색은 실제 연결 상태, 선 굵기는 전송 속도를 뜻한다. */
export function PortTopology({ rows, bastionLabel }: Props) {
  // 같은 대상(host:port)으로 가는 터널은 한 노드로 모은다.
  const grouped = new Map<string, PortRate[]>();
  for (const row of rows) {
    const list = grouped.get(row.item.remote) ?? [];
    list.push(row);
    grouped.set(row.item.remote, list);
  }
  const targets: TargetNode[] = [...grouped.entries()].map(([remote, members]) => {
    const failing = members.find((member) => member.item.lastError && member.item.lastErrorAt > member.item.lastOkAt);
    return {
      remote,
      up: members.reduce((sum, member) => sum + member.up, 0),
      down: members.reduce((sum, member) => sum + member.down, 0),
      active: members.reduce((sum, member) => sum + member.item.active, 0),
      total: members.reduce((sum, member) => sum + member.item.total, 0),
      bytesUp: members.reduce((sum, member) => sum + member.item.bytesUp, 0),
      bytesDown: members.reduce((sum, member) => sum + member.item.bytesDown, 0),
      state: worstState(members.map((member) => nodeState(member.item))),
      names: members.map((member) => member.item.name || member.item.local),
      error: failing ? `${failing.item.lastError} (${when(failing.item.lastErrorAt)})` : undefined,
    };
  });

  const lines = Math.max(rows.length, targets.length, 1);
  const height = lines * ROW + TOP + 8;
  const slot = (index: number, count: number) => TOP + ((height - TOP) / count) * (index + 0.5);
  const midY = TOP + (height - TOP) / 2;
  const totalUp = rows.reduce((sum, row) => sum + row.up, 0);
  const totalDown = rows.reduce((sum, row) => sum + row.down, 0);
  const totalActive = rows.reduce((sum, row) => sum + row.item.active, 0);
  const totalBytesUp = rows.reduce((sum, row) => sum + row.item.bytesUp, 0);
  const totalBytesDown = rows.reduce((sum, row) => sum + row.item.bytesDown, 0);
  const sessionUp = rows.some((row) => row.item.sessionUp);
  const bastionState: NodeState = sessionUp ? (totalActive > 0 ? "busy" : "ready") : "reconnecting";

  const edgeClass = (state: NodeState, flowing: boolean) =>
    `topo-edge ${flowing ? "flow" : ""} ${state === "closed" || state === "reconnecting" ? "off" : ""} ${state === "error" ? "bad" : ""}`;

  return (
    <div className="topology-wrap">
      <svg
        viewBox={`0 0 ${WIDTH} ${height}`}
        className="topology"
        role="img"
        aria-label={`터널 연결 구조도: 로컬 포트 ${rows.length}개, 대상 서버 ${targets.length}개, 접속 중 ${totalActive}개, 업로드 ${rate(totalUp)}, 다운로드 ${rate(totalDown)}`}
      >
        <text x={LEFT_X} y={12} className="topo-col">내 PC · 로컬 포트</text>
        <text x={WIDTH / 2} y={12} className="topo-col" textAnchor="middle">Bastion</text>
        <text x={WIDTH - 12} y={12} className="topo-col" textAnchor="end">대상 서버</text>

        {rows.map(({ item, up, down }, index) => (
          <path
            key={`in-${item.tunnelId}`}
            d={curve(LEFT_X + NODE_W, slot(index, rows.length), MID_X, midY)}
            className={edgeClass(nodeState(item), up + down > 0)}
            style={{ strokeWidth: widthFor(up + down) }}
          />
        ))}
        {targets.map((target, index) => (
          <path
            key={`out-${target.remote}`}
            d={curve(MID_X + NODE_W, midY, RIGHT_X, slot(index, targets.length))}
            className={edgeClass(target.state, target.up + target.down > 0)}
            style={{ strokeWidth: widthFor(target.up + target.down) }}
          />
        ))}

        {rows.map(({ item, up, down }, index) => {
          const state = nodeState(item);
          return (
            <Node
              key={`l-${item.tunnelId}`}
              x={LEFT_X}
              y={slot(index, rows.length) - NODE_H / 2}
              state={state}
              title={item.name || item.local}
              tooltip={`${item.name} ${item.local} → ${item.remote}${item.lastError ? `\n마지막 오류: ${item.lastError}` : ""}`}
              lines={[
                `${item.local} · 접속 중 ${item.active} · 누적 ${item.total}`,
                `↑ ${rate(up)} ↓ ${rate(down)}`,
                `총 ↑ ${formatBytes(item.bytesUp)} ↓ ${formatBytes(item.bytesDown)}`,
              ]}
            />
          );
        })}

        <Node
          x={MID_X}
          y={midY - NODE_H / 2}
          state={bastionState}
          title="Bastion"
          tooltip={sessionUp ? `SSH 세션 연결됨 · ${bastionLabel}` : `SSH 세션이 끊겨 재연결 중 · ${bastionLabel}`}
          lines={[
            clip(bastionLabel || "-", 32),
            `↑ ${rate(totalUp)} ↓ ${rate(totalDown)} · 접속 중 ${totalActive}`,
            `총 ↑ ${formatBytes(totalBytesUp)} ↓ ${formatBytes(totalBytesDown)}`,
          ]}
        />

        {targets.map((target, index) => (
          <Node
            key={`r-${target.remote}`}
            x={RIGHT_X}
            y={slot(index, targets.length) - NODE_H / 2}
            state={target.state}
            title={target.remote}
            tooltip={`${target.remote}: ${target.names.join(", ")}${target.error ? `\n오류: ${target.error}` : ""}`}
            lines={[
              `${clip(target.names.join(", "), 20)} · 접속 중 ${target.active} · 누적 ${target.total}`,
              `↑ ${rate(target.up)} ↓ ${rate(target.down)}`,
              `총 ↑ ${formatBytes(target.bytesUp)} ↓ ${formatBytes(target.bytesDown)}`,
            ]}
          />
        ))}
      </svg>
      <ul className="topo-legend">
        <li><span className="dot ready" />대기: Bastion 연결됨, 문제 없음</li>
        <li><span className="dot busy" />전송 중: 접속이 있음</li>
        <li><span className="dot reconnecting" />재연결 중: Bastion 세션이 끊김</li>
        <li><span className="dot error" />대상 오류: 대상 서버에 닿지 않음</li>
        <li><span className="dot closed" />중지됨</li>
      </ul>
      <p className="topo-note">접속 중은 그 포트로 지금 들어와 있는 클라이언트 연결 수이고 접속이 없으면 0입니다. 대상 서버 상태는 실제 접속을 시도했을 때 갱신되며, 위의 "대상 연결 확인"으로 바로 확인할 수 있습니다. 선이 굵을수록 처리량이 크고 점선이 흐르면 전송 중입니다.</p>
    </div>
  );
}
