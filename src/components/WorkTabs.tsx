import { useCallback, useRef, useState } from "react";
import type { ProjectConfig } from "../App";
import type { SessionTarget, TabKind, WorkTab } from "../api";
import { TargetPicker } from "./TargetPicker";

/** 큰 분류. 터널 설정, 터미널 세션들, SFTP 세션들. */
export type Section = "tunnel" | TabKind;

interface Props {
  project: ProjectConfig;
  tabs: WorkTab[];
  section: Section;
  /** 종류별로 선택된 탭 ID. */
  activeIds: Record<TabKind, string>;
  onSection: (section: Section) => void;
  onSelect: (kind: TabKind, id: string) => void;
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

const SECTIONS: { id: Section; label: string }[] = [
  { id: "tunnel", label: "터널" },
  { id: "ssh", label: "터미널" },
  { id: "sftp", label: "파일 (SFTP)" },
];

/** 큰 분류 탭(터널 / 터미널 / 파일) 아래에, 터미널·SFTP 분류에서는 세션 탭 줄과 "＋"를 보여 준다. */
export function WorkTabs({ project, tabs, section, activeIds, onSection, onSelect, onClose, onOpen }: Props) {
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
  const count = (kind: TabKind) => tabs.filter((tab) => tab.kind === kind).length;
  const kindTabs = section === "tunnel" ? [] : tabs.filter((tab) => tab.kind === section);

  return (
    <>
      <div className="work-tabs">
        {SECTIONS.map(({ id, label }) => (
          <button key={id} className={`work-tab ${section === id ? "active" : ""}`} onClick={() => onSection(id)}>
            {label}{id !== "tunnel" && count(id) > 0 && <span className="tab-count">{count(id)}</span>}
          </button>
        ))}
      </div>
      {section !== "tunnel" && (
        <div className="sub-tabs">
          {kindTabs.map((tab) => (
            <span key={tab.id} className={`sub-tab ${activeIds[section] === tab.id ? "active" : ""}`}>
              <button onClick={() => onSelect(section, tab.id)} title={tabTitle(tab, project)}>{tabTitle(tab, project)}</button>
              <button className="tab-close" onClick={() => onClose(tab.id)} title="탭 닫기" aria-label="탭 닫기">×</button>
            </span>
          ))}
          <div className="picker-anchor">
            <button ref={addRef} className="work-add" onClick={togglePicker} title={section === "ssh" ? "새 터미널 열기" : "새 SFTP 열기"} aria-haspopup="menu" aria-expanded={pickerPos !== null}>＋</button>
            {pickerPos && (
              <TargetPicker
                kind={section}
                position={pickerPos}
                tunnels={pickerTunnels}
                bastionLabel={bastionLabel}
                onPick={(kind, target) => { setPickerPos(null); onOpen(kind, target); }}
                onGoTunnels={() => { setPickerPos(null); onSection("tunnel"); }}
                onClose={closePicker}
              />
            )}
          </div>
          {kindTabs.length === 0 && <span className="sub-empty">＋ 를 눌러 접속할 대상을 고르세요</span>}
        </div>
      )}
    </>
  );
}
