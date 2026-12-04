import { useEffect, useRef } from "react";
import type { SessionTarget, TabKind } from "../api";

export interface PickerTunnel { id: string; name: string; address: string }

interface Props {
  tunnels: PickerTunnel[];
  position: { top: number; left: number };
  bastionLabel: string;
  onPick: (kind: TabKind, target: SessionTarget) => void;
  onGoTunnels: () => void;
  onClose: () => void;
}

/** "＋" 버튼이 여는 메뉴. 접속 종류(터미널/SFTP)와 대상을 골라 새 탭을 만든다. */
export function TargetPicker({ tunnels, position, bastionLabel, onPick, onGoTunnels, onClose }: Props) {
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const onMouseDown = (event: MouseEvent) => {
      if (ref.current && !ref.current.contains(event.target as Node)) onClose();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    document.addEventListener("mousedown", onMouseDown);
    document.addEventListener("keydown", onKeyDown);
    // 메뉴가 열리면 xterm이 키 입력을 가로채지 않도록 포커스를 메뉴로 옮긴다.
    ref.current?.querySelector<HTMLButtonElement>("button")?.focus();
    return () => {
      document.removeEventListener("mousedown", onMouseDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [onClose]);

  const bastion: SessionTarget = { type: "bastion" };
  return (
    <div className="target-picker" ref={ref} role="menu" style={{ top: position.top, left: position.left }}>
      <div className="picker-section">터미널 열기</div>
      <button role="menuitem" onClick={() => onPick("ssh", bastion)}>
        <span className="picker-icon">&gt;_</span>
        <span><strong>Bastion</strong><small>{bastionLabel}</small></span>
      </button>
      {tunnels.map((tunnel) => (
        <button key={tunnel.id} role="menuitem" onClick={() => onPick("ssh", { type: "tunnel", tunnelId: tunnel.id })}>
          <span className="picker-icon">&gt;_</span>
          <span><strong>{tunnel.name}</strong><small>{tunnel.address}</small></span>
        </button>
      ))}
      <div className="picker-section">파일(SFTP) 열기</div>
      <button role="menuitem" onClick={() => onPick("sftp", bastion)}>
        <span className="picker-icon">📁</span>
        <span><strong>Bastion</strong><small>{bastionLabel}</small></span>
      </button>
      {tunnels.map((tunnel) => (
        <button key={tunnel.id} role="menuitem" onClick={() => onPick("sftp", { type: "tunnel", tunnelId: tunnel.id })}>
          <span className="picker-icon">📁</span>
          <span><strong>{tunnel.name}</strong><small>{tunnel.address}</small></span>
        </button>
      ))}
      {tunnels.length === 0 && (
        <button className="picker-hint" role="menuitem" onClick={onGoTunnels}>
          포트포워딩 대상을 저장하면 여기서 바로 접속할 수 있습니다
        </button>
      )}
    </div>
  );
}
