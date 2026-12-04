import { useCallback, useRef, useState } from "react";
import type { ProjectConfig } from "../App";
import type { SessionTarget, TabKind, WorkTab } from "../api";
import { TargetPicker } from "./TargetPicker";

interface Props {
  project: ProjectConfig;
  tabs: WorkTab[];
  /** "tunnel"이면 고정 터널 탭이 활성이다. */
  activeId: string;
  onSelect: (id: string) => void;
  onClose: (id: string) => void;
  onOpen: (kind: TabKind, target: SessionTarget) => void;
}

export function tabTitle(tab: WorkTab, project: ProjectConfig) {
  const name = tab.target.type === "bastion"
    ? "Bastion"
    : (() => {
        const target = tab.target;
        const tunnel = project.tunnels.find((item) => item.id === target.tunnelId);
        return tunnel ? tunnel.name : "(삭제됨)";
      })();
  return tab.seq > 1 ? `${name} (${tab.seq})` : name;
}

/** 터널 탭(고정) + 사용자가 연 터미널/SFTP 탭 + 새 탭을 여는 "＋". */
export function WorkTabs({ project, tabs, activeId, onSelect, onClose, onOpen }: Props) {
  // 탭 줄은 가로 스크롤(overflow)이라 안쪽의 absolute 메뉴가 잘린다. 버튼 위치를 재서 fixed로 띄운다.
  const [pickerPos, setPickerPos] = useState<{ top: number; left: number } | null>(null);
  const addRef = useRef<HTMLButtonElement>(null);
  const closePicker = useCallback(() => setPickerPos(null), []);
  const togglePicker = () => {
    if (pickerPos) return setPickerPos(null);
    const rect = addRef.current?.getBoundingClientRect();
    if (rect) setPickerPos({ top: rect.bottom + 6, left: Math.min(rect.left, window.innerWidth - 320) });
  };
  const pickerTunnels = project.tunnels.map((tunnel) => ({ id: tunnel.id, name: tunnel.name, address: `${tunnel.remoteHost}:${tunnel.remotePort}` }));
  const bastionLabel = `${project.bastion.username || "user"}@${project.bastion.host || "bastion"}`;

  return (
    <div className="work-tabs">
      <button className={`work-tab ${activeId === "tunnel" ? "active" : ""}`} onClick={() => onSelect("tunnel")}>⇄ 터널</button>
      {tabs.map((tab) => (
        <span key={tab.id} className={`work-tab closable ${activeId === tab.id ? "active" : ""}`}>
          <button onClick={() => onSelect(tab.id)} title={tabTitle(tab, project)}>
            <span className="tab-icon">{tab.kind === "ssh" ? ">_" : "📁"}</span>{tabTitle(tab, project)}
          </button>
          <button className="tab-close" onClick={() => onClose(tab.id)} title="탭 닫기" aria-label="탭 닫기">×</button>
        </span>
      ))}
      <div className="picker-anchor">
        <button ref={addRef} className="work-add" onClick={togglePicker} title="새 터미널 또는 SFTP 열기" aria-haspopup="menu" aria-expanded={pickerPos !== null}>＋</button>
        {pickerPos && (
          <TargetPicker
            position={pickerPos}
            tunnels={pickerTunnels}
            bastionLabel={bastionLabel}
            onPick={(kind, target) => { setPickerPos(null); onOpen(kind, target); }}
            onGoTunnels={() => { setPickerPos(null); onSelect("tunnel"); }}
            onClose={closePicker}
          />
        )}
      </div>
    </div>
  );
}
