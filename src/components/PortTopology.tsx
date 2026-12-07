import { formatBytes } from "../api";
import type { TunnelStatsSnapshot } from "../api";

export interface PortRate {
  item: TunnelStatsSnapshot;
  up: number;
  down: number;
}

interface Props {
  rows: PortRate[];
  bastionLabel: string;
  /** 프로젝트가 연결 중이면 true. Bastion 노드의 색을 정한다. */
  running: boolean;
}

const WIDTH = 940;
const ROW = 84;
const NODE_W = 230;
const NODE_H = 58;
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

interface TargetNode {
  remote: string;
  up: number;
  down: number;
  active: number;
  listening: boolean;
  names: string[];
}

/** 로컬 포트 → Bastion → 대상 서버 구조도. 노드와 연결선마다 현재 전송 속도를 표시한다. */
export function PortTopology({ rows, bastionLabel, running }: Props) {
  // 같은 대상(host:port)으로 가는 터널은 한 노드로 모은다.
  const targets: TargetNode[] = [];
  for (const { item, up, down } of rows) {
    let node = targets.find((target) => target.remote === item.remote);
    if (!node) {
      node = { remote: item.remote, up: 0, down: 0, active: 0, listening: false, names: [] };
      targets.push(node);
    }
    node.up += up;
    node.down += down;
    node.active += item.active;
    node.listening ||= item.listening;
    node.names.push(item.name || item.local);
  }

  const lines = Math.max(rows.length, targets.length, 1);
  const height = lines * ROW + TOP + 8;
  const slot = (index: number, count: number) => TOP + ((height - TOP) / count) * (index + 0.5);
  const midY = TOP + (height - TOP) / 2;
  const totalUp = rows.reduce((sum, row) => sum + row.up, 0);
  const totalDown = rows.reduce((sum, row) => sum + row.down, 0);
  const totalActive = rows.reduce((sum, row) => sum + row.item.active, 0);

  return (
    <div className="topology-wrap">
      <svg viewBox={`0 0 ${WIDTH} ${height}`} className="topology" role="img" aria-label={`터널 연결 구조도: 로컬 포트 ${rows.length}개, 대상 서버 ${targets.length}개, 활성 연결 ${totalActive}개, 업로드 ${rate(totalUp)}, 다운로드 ${rate(totalDown)}`}>
        <text x={LEFT_X} y={12} className="topo-col">내 PC · 로컬 포트</text>
        <text x={WIDTH / 2} y={12} className="topo-col" textAnchor="middle">Bastion</text>
        <text x={WIDTH - 12} y={12} className="topo-col" textAnchor="end">대상 서버</text>

        {rows.map(({ item, up, down }, index) => {
          const y = slot(index, rows.length);
          const flowing = up + down > 0;
          return (
            <g key={`in-${item.tunnelId}`}>
              <path d={curve(LEFT_X + NODE_W, y, MID_X, midY)} className={`topo-edge ${flowing ? "flow" : ""} ${item.listening ? "" : "off"}`} style={{ strokeWidth: widthFor(up + down) }} />
            </g>
          );
        })}
        {targets.map((target, index) => {
          const y = slot(index, targets.length);
          const flowing = target.up + target.down > 0;
          return (
            <g key={`out-${target.remote}`}>
              <path d={curve(MID_X + NODE_W, midY, RIGHT_X, y)} className={`topo-edge ${flowing ? "flow" : ""} ${target.listening ? "" : "off"}`} style={{ strokeWidth: widthFor(target.up + target.down) }} />
            </g>
          );
        })}

        {rows.map(({ item, up, down }, index) => {
          const y = slot(index, rows.length) - NODE_H / 2;
          const state = item.listening ? (item.active > 0 ? "busy" : "listening") : "closed";
          return (
            <g key={`l-${item.tunnelId}`} className={`topo-node ${state}`}>
              <title>{`${item.name} ${item.local} → ${item.remote}`}</title>
              <rect x={LEFT_X} y={y} width={NODE_W} height={NODE_H} rx="10" />
              <circle cx={LEFT_X + 16} cy={y + 18} r="4.5" className="topo-dot" />
              <text x={LEFT_X + 28} y={y + 22} className="topo-title">{clip(item.name || item.local, 22)}</text>
              <text x={LEFT_X + 14} y={y + 38} className="topo-sub">{item.local} · 연결 {item.active}</text>
              <text x={LEFT_X + 14} y={y + 51} className="topo-traffic">↑ {rate(up)} ↓ {rate(down)}</text>
            </g>
          );
        })}

        <g className={`topo-node bastion ${running ? "busy" : "closed"}`}>
          <rect x={MID_X} y={midY - NODE_H / 2 - 6} width={NODE_W} height={NODE_H + 12} rx="12" />
          <circle cx={MID_X + 16} cy={midY - 20} r="4.5" className="topo-dot" />
          <text x={MID_X + 28} y={midY - 16} className="topo-title">Bastion</text>
          <text x={MID_X + 14} y={midY} className="topo-sub">{clip(bastionLabel || "-", 32)}</text>
          <text x={MID_X + 14} y={midY + 16} className="topo-sub">활성 연결 {totalActive}</text>
          <text x={MID_X + 14} y={midY + 30} className="topo-traffic">↑ {rate(totalUp)} ↓ {rate(totalDown)}</text>
        </g>

        {targets.map((target, index) => {
          const y = slot(index, targets.length) - NODE_H / 2;
          const state = target.listening ? (target.active > 0 ? "busy" : "listening") : "closed";
          return (
            <g key={`r-${target.remote}`} className={`topo-node ${state}`}>
              <title>{`${target.remote}: ${target.names.join(", ")}`}</title>
              <rect x={RIGHT_X} y={y} width={NODE_W} height={NODE_H} rx="10" />
              <circle cx={RIGHT_X + 16} cy={y + 18} r="4.5" className="topo-dot" />
              <text x={RIGHT_X + 28} y={y + 22} className="topo-title">{clip(target.remote, 22)}</text>
              <text x={RIGHT_X + 14} y={y + 38} className="topo-sub">{clip(target.names.join(", "), 20)} · 연결 {target.active}</text>
              <text x={RIGHT_X + 14} y={y + 51} className="topo-traffic">↑ {rate(target.up)} ↓ {rate(target.down)}</text>
            </g>
          );
        })}
      </svg>
      <p className="topo-legend">↑ 업로드(내 PC → 서버) · ↓ 다운로드(서버 → 내 PC). 선이 굵을수록 처리량이 크고, 점선이 흐르면 전송 중입니다. 속도는 각 노드 안에 표시됩니다.</p>
    </div>
  );
}
