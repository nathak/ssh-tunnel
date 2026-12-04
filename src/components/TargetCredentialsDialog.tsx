import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import type { ProjectConfig } from "../App";
import type { TargetSsh } from "../api";

interface Props {
  project: ProjectConfig;
  tunnelId: string;
  onCancel: () => void;
  /** 저장 결과와, 저장하지 않기로 한 비밀 값(있으면)을 돌려준다. */
  onDone: (project: ProjectConfig, secret?: string) => void;
}

/** 포트포워딩 대상 서버에 접속할 사용자·인증 정보를 입력받는다. 처음에는 Bastion 값으로 채운다. */
export function TargetCredentialsDialog({ project, tunnelId, onCancel, onDone }: Props) {
  const tunnel = project.tunnels.find((item) => item.id === tunnelId);
  const stored = (tunnel as (typeof tunnel & { ssh?: TargetSsh | null }) | undefined)?.ssh ?? null;
  const base = stored ?? project.bastion;
  const [username, setUsername] = useState(base.username);
  const [authType, setAuthType] = useState<"password" | "pem">(base.authType);
  const [pemPath, setPemPath] = useState(base.pemPath);
  const [secret, setSecret] = useState("");
  const [save, setSave] = useState(stored?.hasSecret ?? true);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  if (!tunnel) return null;

  const choosePem = async () => {
    const selected = await open({ multiple: false, directory: false });
    if (typeof selected === "string") setPemPath(selected);
  };

  const submit = async () => {
    setBusy(true);
    setError("");
    try {
      const saved = await invoke<ProjectConfig>("save_tunnel_ssh", {
        projectId: project.id,
        tunnelId,
        username,
        authType,
        pemPath: authType === "pem" ? pemPath : "",
        secret: secret || null,
        saveSecret: save,
      });
      onDone(saved, save ? undefined : secret || undefined);
    } catch (reason) {
      setError(typeof reason === "string" ? reason : String(reason));
      setBusy(false);
    }
  };

  return (
    <div className="modal-backdrop" role="presentation" onMouseDown={onCancel}>
      <section className="name-dialog cred-dialog" role="dialog" aria-modal="true" aria-labelledby="cred-title" onMouseDown={(event) => event.stopPropagation()}>
        <h3 id="cred-title">{tunnel.name} 접속 정보</h3>
        <p className="cred-hint">{tunnel.remoteHost}:{tunnel.remotePort} 서버에 Bastion을 거쳐 접속합니다. 처음에는 Bastion 값으로 채워져 있습니다.</p>
        <label className="field"><span>사용자 ID</span><input value={username} autoFocus onChange={(e) => setUsername(e.target.value)} /></label>
        <label className="field"><span>인증 방식</span>
          <select value={authType} onChange={(e) => setAuthType(e.target.value as "password" | "pem")}>
            <option value="pem">PEM 키</option><option value="password">ID / Password</option>
          </select>
        </label>
        {authType === "pem" && <label className="field"><span>PEM 키 파일</span><div className="input-action"><input value={pemPath} onChange={(e) => setPemPath(e.target.value)} /><button onClick={choosePem}>찾기</button></div></label>}
        <label className="field"><span>{authType === "password" ? "비밀번호" : "키 암호 (선택)"}</span>
          <input type="password" value={secret} placeholder={stored?.hasSecret ? "저장됨 · 변경할 때만 입력" : ""} onChange={(e) => setSecret(e.target.value)} />
        </label>
        <label className="check-line"><input type="checkbox" checked={save} onChange={(e) => setSave(e.target.checked)} /><span><strong>이 터널에 저장</strong><small>끄면 이번 탭에서만 쓰고 저장하지 않습니다</small></span></label>
        {error && <div className="cred-error">{error}</div>}
        <div className="hostkey-actions">
          <button className="primary" disabled={busy || !username.trim() || (authType === "pem" && !pemPath.trim())} onClick={submit}>접속</button>
          <button className="secondary" onClick={onCancel}>취소</button>
        </div>
      </section>
    </div>
  );
}
