import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import { open, save } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { SftpView } from "./components/SftpView";
import { TerminalTab } from "./components/TerminalView";
import { TargetCredentialsDialog } from "./components/TargetCredentialsDialog";
import { WorkTabs } from "./components/WorkTabs";
import { PortActivity } from "./components/PortActivity";
import { sameTarget } from "./api";
import type { SessionTarget, TabKind, TargetSsh, WorkTab } from "./api";
import type { Section } from "./components/WorkTabs";
import "./App.css";
import "./session.css";

type AuthType = "password" | "pem";
type ConnectionState = "stopped" | "connecting" | "connected" | "retrying" | "error";

interface BastionConfig {
  host: string;
  port: number;
  username: string;
  authType: AuthType;
  pemPath: string;
  hasSecret: boolean;
  hostKeyFingerprint?: string | null;
}

interface TunnelConfig {
  id: string;
  name: string;
  localHost: string;
  localPort: number;
  remoteHost: string;
  remotePort: number;
  enabled: boolean;
  /** 서버가 관리한다. 저장 시 입력값은 무시되고 save_tunnel_ssh로만 바뀐다. */
  ssh?: TargetSsh | null;
}

export interface ProjectConfig {
  id: string;
  name: string;
  bastion: BastionConfig;
  tunnels: TunnelConfig[];
  autoReconnect: boolean;
  retryIntervalSecs: number;
  healthCheckIntervalSecs: number;
}

interface ProjectDraft extends ProjectConfig {
  password: string;
  pemPassphrase: string;
}

interface AppConfig { version: number; projects: ProjectConfig[] }
interface ConfigEnvelope { config: AppConfig; dataDir: string }
interface ProjectStatus {
  projectId: string;
  state: ConnectionState;
  message: string;
  retryCount: number;
  connectedSince?: number | null;
}

const newTunnel = (): TunnelConfig => ({
  id: crypto.randomUUID(),
  name: "새 터널",
  localHost: "127.0.0.1",
  localPort: 2222,
  remoteHost: "",
  remotePort: 22,
  enabled: true,
});

const newProject = (): ProjectDraft => ({
  id: "",
  name: "새 프로젝트",
  bastion: {
    host: "",
    port: 22,
    username: "ec2-user",
    authType: "pem",
    pemPath: "",
    hasSecret: false,
    hostKeyFingerprint: null,
  },
  tunnels: [newTunnel()],
  autoReconnect: true,
  retryIntervalSecs: 5,
  healthCheckIntervalSecs: 15,
  password: "",
  pemPassphrase: "",
});

const toDraft = (project: ProjectConfig): ProjectDraft => ({
  ...structuredClone(project),
  password: "",
  pemPassphrase: "",
});

const errorText = (error: unknown) => typeof error === "string" ? error : String(error);

function App() {
  const [projects, setProjects] = useState<ProjectConfig[]>([]);
  const [selectedId, setSelectedId] = useState("");
  const [draft, setDraft] = useState<ProjectDraft>(newProject());
  const [statuses, setStatuses] = useState<Record<string, ProjectStatus>>({});
  const [dataDir, setDataDir] = useState("");
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [infoOpen, setInfoOpen] = useState(false);
  const [appVersion, setAppVersion] = useState("0.1.0");
  // 프로젝트별로 사용자가 연 터미널/SFTP 탭. 모든 탭을 마운트해 두므로 탭을 바꿔도 세션이 유지된다.
  const [tabs, setTabs] = useState<Record<string, WorkTab[]>>({});
  // 종류별(`프로젝트:종류`)로 선택된 탭, 그리고 프로젝트별로 열려 있는 큰 분류(터널/터미널/SFTP).
  const [activeTab, setActiveTab] = useState<Record<string, string>>({});
  const [sections, setSections] = useState<Record<string, Section>>({});
  // 진행 중인 SFTP 전송이 있는 탭. 렌더링과 무관해서 ref로 둔다.
  const busyTabs = useRef(new Map<string, string>());
  // 대상 서버 접속 정보를 물어보는 중인 터널.
  const [credDialog, setCredDialog] = useState<{ kind: TabKind; tunnelId: string } | null>(null);

  const status = selectedId ? statuses[selectedId] : undefined;
  const running = status && ["connecting", "connected", "retrying"].includes(status.state);

  const load = async () => {
    const envelope = await invoke<ConfigEnvelope>("load_config");
    setProjects(envelope.config.projects);
    setDataDir(envelope.dataDir);
    if (envelope.config.projects.length > 0) {
      const first = envelope.config.projects[0];
      setSelectedId(first.id);
      setDraft(toDraft(first));
    }
  };

  const refreshStatuses = async () => {
    const values = await invoke<ProjectStatus[]>("get_statuses");
    setStatuses(Object.fromEntries(values.map((item) => [item.projectId, item])));
  };

  useEffect(() => {
    getVersion().then(setAppVersion).catch(() => undefined);
    load().catch((error) => setNotice(errorText(error)));
    refreshStatuses().catch(() => undefined);
    const timer = window.setInterval(() => refreshStatuses().catch(() => undefined), 2500);
    const unlisten = listen<ProjectStatus>("tunnel-status", ({ payload }) => {
      setStatuses((current) => ({ ...current, [payload.projectId]: payload }));
    });
    return () => {
      window.clearInterval(timer);
      unlisten.then((dispose) => dispose());
    };
  }, []);

  const selectedTabs = selectedId ? tabs[selectedId] ?? [] : [];
  const current: Section = (selectedId && sections[selectedId]) || "tunnel";
  // 선택된 탭이 없거나 닫혔다면 그 종류의 마지막 탭을 보여 준다.
  const activeIdFor = (projectId: string, kind: TabKind) => {
    const ofKind = (tabs[projectId] ?? []).filter((tab) => tab.kind === kind);
    return ofKind.find((tab) => tab.id === activeTab[`${projectId}:${kind}`])?.id ?? ofKind[ofKind.length - 1]?.id ?? "";
  };

  // 클릭 핸들러에서만 부른다. 상태 업데이터 안에서 다른 상태를 바꾸지 않는다(StrictMode는 업데이터를 두 번 실행한다).
  const openTab = (kind: TabKind, target: SessionTarget, secret?: string, skipCredentials = false) => {
    if (!selectedId) return;
    if (target.type === "tunnel" && !skipCredentials) {
      const saved = projects.find((project) => project.id === selectedId)?.tunnels.find((tunnel) => tunnel.id === target.tunnelId);
      const ssh = saved?.ssh;
      // 접속 정보가 없거나, 비밀번호 방식인데 저장된 비밀번호가 없으면 먼저 물어본다.
      if (!ssh || (ssh.authType === "password" && !ssh.hasSecret)) {
        setCredDialog({ kind, tunnelId: target.tunnelId });
        return;
      }
    }
    const list = tabs[selectedId] ?? [];
    const existing = list.find((tab) => tab.kind === kind && sameTarget(tab.target, target));
    // SFTP는 같은 대상의 탭이 있으면 새로 만들지 않고 그 탭으로 이동한다.
    if (kind === "sftp" && existing) {
      setActiveTab((state) => ({ ...state, [`${selectedId}:${kind}`]: existing.id }));
      setSections((state) => ({ ...state, [selectedId]: kind }));
      return;
    }
    const seq = list.filter((tab) => tab.kind === kind && sameTarget(tab.target, target)).reduce((max, tab) => Math.max(max, tab.seq), 0) + 1;
    const tab: WorkTab = { id: crypto.randomUUID(), kind, target, seq, secret };
    setTabs((state) => ({ ...state, [selectedId]: [...(state[selectedId] ?? []), tab] }));
    setActiveTab((state) => ({ ...state, [`${selectedId}:${kind}`]: tab.id }));
    setSections((state) => ({ ...state, [selectedId]: kind }));
  };

  // 탭을 배열에서 빼면 언마운트 정리 코드가 서버 쪽 세션도 닫는다.
  const closeTab = (id: string) => {
    if (!selectedId) return;
    const closing = (tabs[selectedId] ?? []).find((tab) => tab.id === id);
    if (!closing) return;
    const siblings = (tabs[selectedId] ?? []).filter((tab) => tab.kind === closing.kind);
    const index = siblings.findIndex((tab) => tab.id === id);
    const busyWarning = busyTabs.current.get(id);
    if (busyWarning && !window.confirm(`${busyWarning} 닫을까요?`)) return;
    setTabs((state) => ({ ...state, [selectedId]: (state[selectedId] ?? []).filter((tab) => tab.id !== id) }));
    // 닫은 탭이 선택돼 있었다면 왼쪽(없으면 오른쪽) 이웃을 선택한다.
    if (activeIdFor(selectedId, closing.kind) === id) {
      const next = siblings[index - 1] ?? siblings[index + 1];
      setActiveTab((state) => ({ ...state, [`${selectedId}:${closing.kind}`]: next?.id ?? "" }));
    }
  };

  const forgetProject = (projectId: string) => {
    setTabs((state) => Object.fromEntries(Object.entries(state).filter(([key]) => key !== projectId)));
    setActiveTab((state) => Object.fromEntries(Object.entries(state).filter(([key]) => !key.startsWith(`${projectId}:`))));
    setSections((state) => Object.fromEntries(Object.entries(state).filter(([key]) => key !== projectId)));
  };

  const selectProject = (project: ProjectConfig) => {
    setSelectedId(project.id);
    setDraft(toDraft(project));
    setNotice("");
  };

  const addProject = () => {
    setSelectedId("");
    setDraft(newProject());
    setNotice("새 프로젝트 정보를 입력한 뒤 저장하세요.");
  };

  const updateBastion = <K extends keyof BastionConfig>(key: K, value: BastionConfig[K]) => {
    setDraft((current) => ({ ...current, bastion: { ...current.bastion, [key]: value } }));
  };

  const updateTunnel = <K extends keyof TunnelConfig>(index: number, key: K, value: TunnelConfig[K]) => {
    setDraft((current) => ({
      ...current,
      tunnels: current.tunnels.map((tunnel, i) => i === index ? { ...tunnel, [key]: value } : tunnel),
    }));
  };

  const validate = () => {
    if (!draft.name.trim()) return "프로젝트 이름을 입력하세요.";
    if (!draft.bastion.host.trim() || !draft.bastion.username.trim()) return "Bastion 주소와 사용자 ID를 입력하세요.";
    if (draft.bastion.authType === "pem" && !draft.bastion.pemPath.trim()) return "PEM 키 파일을 선택하세요.";
    if (!draft.tunnels.length) return "터널을 하나 이상 추가하세요.";
    if (draft.tunnels.some((t) => !t.name.trim() || !t.remoteHost.trim())) return "모든 터널의 이름과 대상 호스트를 입력하세요.";
    const ports = draft.tunnels.filter((t) => t.enabled).map((t) => `${t.localHost}:${t.localPort}`);
    if (new Set(ports).size !== ports.length) return "활성 터널의 로컬 포트가 중복되었습니다.";
    return "";
  };

  const saveProject = async () => {
    const invalid = validate();
    if (invalid) return setNotice(invalid);
    setBusy(true);
    try {
      const saved = await invoke<ProjectConfig>("save_project", { project: draft });
      setProjects((current) => current.some((p) => p.id === saved.id)
        ? current.map((p) => p.id === saved.id ? saved : p)
        : [...current, saved]);
      setSelectedId(saved.id);
      setDraft(toDraft(saved));
      setNotice("프로젝트 설정을 저장했습니다.");
    } catch (error) {
      setNotice(errorText(error));
    } finally {
      setBusy(false);
    }
  };

  const toggleConnection = async () => {
    if (!selectedId) return setNotice("프로젝트를 먼저 저장하세요.");
    setBusy(true);
    try {
      if (running) await invoke("stop_project", { projectId: selectedId });
      else await invoke("start_project", { projectId: selectedId });
      await refreshStatuses();
    } catch (error) {
      setNotice(errorText(error));
    } finally {
      setBusy(false);
    }
  };

  const removeProject = async () => {
    const pending = (tabs[selectedId] ?? []).map((tab) => busyTabs.current.get(tab.id)).find(Boolean);
    const warning = pending ? `\n\n${pending}` : "";
    if (!selectedId || !window.confirm(`'${draft.name}' 프로젝트를 삭제할까요?${warning}`)) return;
    setBusy(true);
    try {
      await invoke("delete_project", { projectId: selectedId });
      const remaining = projects.filter((project) => project.id !== selectedId);
      setProjects(remaining);
      forgetProject(selectedId);
      if (remaining[0]) selectProject(remaining[0]);
      else addProject();
      setNotice("프로젝트를 삭제했습니다.");
    } catch (error) {
      setNotice(errorText(error));
    } finally {
      setBusy(false);
    }
  };

  const choosePem = async () => {
    const path = await open({ multiple: false, filters: [{ name: "SSH private key", extensions: ["pem", "key", "ppk"] }] });
    if (typeof path === "string") updateBastion("pemPath", path);
  };

  const exportSettings = async () => {
    const path = await save({ defaultPath: "ssh-tunnel-projects.json", filters: [{ name: "JSON", extensions: ["json"] }] });
    if (!path) return;
    try {
      await invoke("export_config", { path });
      setNotice("설정을 내보냈습니다. 보안을 위해 비밀번호와 PEM 암호는 포함하지 않았습니다.");
    } catch (error) { setNotice(errorText(error)); }
  };

  const importSettings = async () => {
    const path = await open({ multiple: false, filters: [{ name: "JSON", extensions: ["json"] }] });
    if (typeof path !== "string" || !window.confirm("현재 프로젝트 설정을 가져온 파일로 교체할까요?")) return;
    try {
      const config = await invoke<AppConfig>("import_config", { path });
      setProjects(config.projects);
      setTabs({});
      setActiveTab({});
      if (config.projects[0]) selectProject(config.projects[0]); else addProject();
      setNotice("설정을 가져왔습니다. 각 프로젝트의 인증 정보를 다시 입력해 저장하세요.");
    } catch (error) { setNotice(errorText(error)); }
  };

  const commandPreview = useMemo(() => {
    const forwards = draft.tunnels.filter((t) => t.enabled).map((t) => `-L ${t.localPort}:${t.remoteHost || "대상"}:${t.remotePort}`).join(" ");
    const auth = draft.bastion.authType === "pem" && draft.bastion.pemPath ? `-i "${draft.bastion.pemPath}"` : "";
    return `ssh -4 ${forwards} ${auth} ${draft.bastion.username || "user"}@${draft.bastion.host || "bastion"} -N`.replace(/\s+/g, " ");
  }, [draft]);

  return (
    <div className="app-shell">
      <aside className="sidebar">
        <div className="brand"><span className="brand-mark">⇄</span><div><strong>Tunnel Desk</strong><small>SSH 포트 포워딩</small></div></div>
        <div className="side-heading"><span>프로젝트</span><button className="icon-button" onClick={addProject} title="프로젝트 추가">＋</button></div>
        <nav className="project-list">
          {projects.map((project) => {
            const itemStatus = statuses[project.id]?.state ?? "stopped";
            return <button key={project.id} className={`project-item ${selectedId === project.id ? "active" : ""}`} onClick={() => selectProject(project)}>
              <span className={`status-dot ${itemStatus}`} /><span><strong>{project.name}</strong><small>{project.bastion.host || "Bastion 미설정"}</small></span><em>{project.tunnels.filter((t) => t.enabled).length}</em>
            </button>;
          })}
          {!projects.length && <div className="empty-side">프로젝트가 없습니다.<br />＋ 버튼으로 시작하세요.</div>}
        </nav>
        <div className="side-actions"><button onClick={importSettings}>설정 가져오기</button><button onClick={exportSettings}>설정 내보내기</button></div>
        <div className="storage-path" title={dataDir}>저장 위치<br /><span>{dataDir || "확인 중..."}</span></div>
      </aside>

      <main className="workspace">
        {projects.length > 0 && <div className="tabs">{projects.map((project) => <button key={project.id} className={selectedId === project.id ? "active" : ""} onClick={() => selectProject(project)}>{project.name}<span className={`status-dot ${statuses[project.id]?.state ?? "stopped"}`} /></button>)}</div>}
        <header className="topbar">
          <div><label className="eyebrow">PROJECT</label><input className="project-title" value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} /></div>
          <div className="header-actions">
            <button className="about-button" onClick={() => setInfoOpen(true)} title="프로그램 정보"><span>ⓘ</span> 프로그램 정보</button>
            {selectedId && <div className={`connection-pill ${status?.state ?? "stopped"}`}><span className={`status-dot ${status?.state ?? "stopped"}`} />{statusLabel(status?.state)}{status?.retryCount ? ` · 재시도 ${status.retryCount}` : ""}</div>}
            {selectedId && <button className="danger ghost" onClick={removeProject} disabled={busy}>삭제</button>}
            <button className="secondary" onClick={saveProject} disabled={busy}>설정 저장</button>
            <button className={running ? "danger" : "primary"} onClick={toggleConnection} disabled={busy || !selectedId}>{running ? "연결 해제" : "터널 연결"}</button>
          </div>
        </header>

        {selectedId && projects.find((project) => project.id === selectedId) && (
          <WorkTabs
            project={projects.find((project) => project.id === selectedId)!}
            tabs={selectedTabs}
            section={current}
            activeIds={{ ssh: activeIdFor(selectedId, "ssh"), sftp: activeIdFor(selectedId, "sftp") }}
            onSection={(section) => setSections((state) => ({ ...state, [selectedId]: section }))}
            onSelect={(kind, id) => setActiveTab((state) => ({ ...state, [`${selectedId}:${kind}`]: id }))}
            onClose={closeTab}
            onOpen={openTab}
          />
        )}

        {Object.entries(tabs).flatMap(([projectId, list]) => list.map((tab) => {
          const project = projects.find((item) => item.id === projectId);
          const target = tab.target;
          const tunnel = target.type === "tunnel" ? project?.tunnels.find((item) => item.id === target.tunnelId) : undefined;
          const host = tunnel ? `${tunnel.remoteHost}:${tunnel.remotePort}` : project?.bastion.host ?? "";
          const visible = selectedId === projectId && sections[projectId] === tab.kind && activeIdFor(projectId, tab.kind) === tab.id;
          return tab.kind === "ssh"
            ? <TerminalTab key={tab.id} projectId={projectId} target={target} secret={tab.secret} host={host} visible={visible} />
            : <SftpView key={tab.id} projectId={projectId} target={target} secret={tab.secret} host={host} visible={visible} onBusyChange={(warning) => { if (warning) busyTabs.current.set(tab.id, warning); else busyTabs.current.delete(tab.id); }} />;
        }))}

        <div className={`content ${current === "tunnel" || !selectedId ? "" : "hidden"}`}>
          {notice && <div className="notice"><span>i</span>{notice}<button onClick={() => setNotice("")}>×</button></div>}
          {status?.message && status.state !== "stopped" && <div className={`runtime-message ${status.state}`}>{status.message}</div>}

          <section className="panel">
            <div className="panel-title"><div><span className="section-icon">⌁</span><div><h2>Bastion 연결</h2><p>모든 터널이 공유하는 SSH 게이트웨이입니다.</p></div></div><div className="panel-actions">{selectedId && <><button className="quick-button" onClick={() => openTab("ssh", { type: "bastion" })} title="Bastion SSH 터미널 열기"><span>&gt;_</span> SSH</button><button className="quick-button" onClick={() => openTab("sftp", { type: "bastion" })} title="Bastion 파일(SFTP) 열기"><span>📁</span> SFTP</button></>}{draft.bastion.hostKeyFingerprint && <span className="verified" title={draft.bastion.hostKeyFingerprint}>호스트 키 확인됨</span>}</div></div>
            <div className="form-grid bastion-grid">
              <Field label="Bastion 호스트"><input value={draft.bastion.host} placeholder="13.125.187.123" onChange={(e) => updateBastion("host", e.target.value)} /></Field>
              <Field label="SSH 포트"><NumberInput value={draft.bastion.port} onChange={(value) => updateBastion("port", value)} /></Field>
              <Field label="사용자 ID"><input value={draft.bastion.username} placeholder="ec2-user" onChange={(e) => updateBastion("username", e.target.value)} /></Field>
              <Field label="인증 방식"><select value={draft.bastion.authType} onChange={(e) => updateBastion("authType", e.target.value as AuthType)}><option value="pem">PEM 키</option><option value="password">ID / Password</option></select></Field>
              {draft.bastion.authType === "password" ? <Field label="비밀번호" wide><input type="password" value={draft.password} placeholder={draft.bastion.hasSecret ? "저장됨 · 변경할 때만 입력" : "SSH 비밀번호"} onChange={(e) => setDraft({ ...draft, password: e.target.value })} /></Field> : <>
                <Field label="PEM 키 파일" wide><div className="input-action"><input value={draft.bastion.pemPath} placeholder="C:\Users\me\.ssh\key.pem" onChange={(e) => updateBastion("pemPath", e.target.value)} /><button onClick={choosePem}>찾기</button></div></Field>
                <Field label="키 암호 (선택)" wide><input type="password" value={draft.pemPassphrase} placeholder={draft.bastion.hasSecret ? "저장됨 · 변경할 때만 입력" : "암호화된 키인 경우 입력"} onChange={(e) => setDraft({ ...draft, pemPassphrase: e.target.value })} /></Field>
              </>}
            </div>
          </section>

          <section className="panel">
            <div className="panel-title"><div><span className="section-icon">⇢</span><div><h2>로컬 포트 포워딩</h2><p>이 프로젝트에서 함께 연결할 대상들을 설정합니다.</p></div></div><button className="secondary small" onClick={() => setDraft({ ...draft, tunnels: [...draft.tunnels, newTunnel()] })}>＋ 터널 추가</button></div>
            <div className="tunnel-table">
              <div className="tunnel-head"><span>사용</span><span>터널 이름</span><span>로컬 바인딩</span><span>대상 호스트</span><span>대상 포트</span><span>접속</span><span /></div>
              {draft.tunnels.map((tunnel, index) => <div className="tunnel-row" key={tunnel.id}>
                <label className="switch"><input type="checkbox" checked={tunnel.enabled} onChange={(e) => updateTunnel(index, "enabled", e.target.checked)} /><span /></label>
                <input value={tunnel.name} onChange={(e) => updateTunnel(index, "name", e.target.value)} />
                <div className="binding"><input value={tunnel.localHost} onChange={(e) => updateTunnel(index, "localHost", e.target.value)} /><span>:</span><NumberInput value={tunnel.localPort} onChange={(value) => updateTunnel(index, "localPort", value)} /></div>
                <input value={tunnel.remoteHost} placeholder="10.0.12.70 또는 RDS 엔드포인트" onChange={(e) => updateTunnel(index, "remoteHost", e.target.value)} />
                <NumberInput value={tunnel.remotePort} onChange={(value) => updateTunnel(index, "remotePort", value)} />
                <TunnelOpenButtons
                  saved={projects.find((project) => project.id === selectedId)?.tunnels.find((item) => item.id === tunnel.id)}
                  draftTunnel={tunnel}
                  onOpen={(kind) => openTab(kind, { type: "tunnel", tunnelId: tunnel.id })}
                  onEdit={() => setCredDialog({ kind: "ssh", tunnelId: tunnel.id })}
                />
                <button className="remove-button" title="터널 삭제" onClick={() => setDraft({ ...draft, tunnels: draft.tunnels.filter((_, i) => i !== index) })}>×</button>
              </div>)}
              {!draft.tunnels.length && <div className="empty-table">등록된 터널이 없습니다.</div>}
            </div>
          </section>

          {selectedId && (
            <section className="panel">
              <div className="panel-title"><div><span className="section-icon">◔</span><div><h2>리슨 포트 현황</h2><p>열려 있는 로컬 포트의 연결 수와 전송 속도를 2초마다 갱신합니다.</p></div></div></div>
              <PortActivity key={selectedId} projectId={selectedId} visible={current === "tunnel"} running={!!running} bastionLabel={(() => { const saved = projects.find((project) => project.id === selectedId)?.bastion; return saved ? `${saved.username}@${saved.host}:${saved.port}` : ""; })()} />
            </section>
          )}

          <section className="panel compact-panel">
            <div className="panel-title"><div><span className="section-icon">↻</span><div><h2>연결 복구</h2><p>상태를 주기적으로 확인하고 끊어진 연결을 복구합니다.</p></div></div></div>
            <div className="recovery-grid"><label className="check-line"><input type="checkbox" checked={draft.autoReconnect} onChange={(e) => setDraft({ ...draft, autoReconnect: e.target.checked })} /><span><strong>자동 재연결</strong><small>연결 종료 시 지정한 간격으로 다시 시도</small></span></label><Field label="재시도 간격 (초)"><NumberInput value={draft.retryIntervalSecs} onChange={(value) => setDraft({ ...draft, retryIntervalSecs: value })} /></Field><Field label="상태 확인 주기 (초)"><NumberInput value={draft.healthCheckIntervalSecs} onChange={(value) => setDraft({ ...draft, healthCheckIntervalSecs: value })} /></Field></div>
          </section>

          <details className="command-preview"><summary>생성되는 SSH 명령 형태 보기</summary><code>{commandPreview}</code></details>
        </div>
      </main>

      {credDialog && selectedId && (() => {
        const project = projects.find((item) => item.id === selectedId);
        return project ? (
          <TargetCredentialsDialog
            project={project}
            tunnelId={credDialog.tunnelId}
            onCancel={() => setCredDialog(null)}
            onDone={(saved, secret) => {
              setProjects((list) => list.map((item) => item.id === saved.id ? saved : item));
              const request = credDialog;
              setCredDialog(null);
              openTab(request.kind, { type: "tunnel", tunnelId: request.tunnelId }, secret, true);
            }}
          />
        ) : null;
      })()}

      {infoOpen && <div className="modal-backdrop" role="presentation" onMouseDown={() => setInfoOpen(false)}>
        <section className="about-modal" role="dialog" aria-modal="true" aria-labelledby="about-title" onMouseDown={(event) => event.stopPropagation()}>
          <button className="modal-close" onClick={() => setInfoOpen(false)} aria-label="닫기">×</button>
          <div className="about-logo">⇄</div>
          <div className="about-heading"><span>SSH TUNNEL MANAGER</span><h2 id="about-title">Tunnel Desk</h2><p>Bastion을 통한 안전한 로컬 포트 포워딩 관리 도구</p></div>
          <dl className="about-details">
            <div><dt>현재 버전</dt><dd>v{appVersion}</dd></div>
            <div><dt>제작자</dt><dd>Hotkkangs</dd></div>
            <div><dt>홈페이지</dt><dd><button onClick={() => openUrl("https://www.j2w2.org")}>www.j2w2.org ↗</button></dd></div>
            <div><dt>이메일</dt><dd><button onClick={() => openUrl("mailto:nathak@jw2.org")}>nathak@jw2.org ↗</button></dd></div>
          </dl>
          <div className="about-footer">© {new Date().getFullYear()} Hotkkangs. All rights reserved.</div>
        </section>
      </div>}
    </div>
  );
}

/** 터널 행의 SSH/SFTP 버튼. 저장된 터널에서만, 대상 주소를 고치는 중이 아닐 때만 쓸 수 있다. */
function TunnelOpenButtons({ saved, draftTunnel, onOpen, onEdit }: {
  saved?: TunnelConfig;
  draftTunnel: TunnelConfig;
  onOpen: (kind: TabKind) => void;
  onEdit: () => void;
}) {
  const unsaved = !saved || saved.remoteHost !== draftTunnel.remoteHost || saved.remotePort !== draftTunnel.remotePort;
  const reason = unsaved ? "설정을 저장한 뒤 사용할 수 있습니다" : undefined;
  return (
    <div className="row-actions">
      <button className="quick-button" disabled={unsaved} title={reason ?? "대상 서버 SSH 터미널 열기"} onClick={() => onOpen("ssh")}><span>&gt;_</span></button>
      <button className="quick-button" disabled={unsaved} title={reason ?? "대상 서버 파일(SFTP) 열기"} onClick={() => onOpen("sftp")}><span>📁</span></button>
      <button className="quick-button" disabled={unsaved} title={reason ?? "접속 정보 변경"} onClick={onEdit}><span>⚙</span></button>
    </div>
  );
}

function Field({ label, wide, children }: { label: string; wide?: boolean; children: React.ReactNode }) {
  return <label className={`field ${wide ? "wide" : ""}`}><span>{label}</span>{children}</label>;
}

function NumberInput({ value, onChange }: { value: number; onChange: (value: number) => void }) {
  return <input type="number" min={1} max={65535} value={value} onChange={(event) => onChange(Math.min(65535, Math.max(1, Number(event.target.value) || 1)))} />;
}

function statusLabel(state: ConnectionState | undefined) {
  return ({ stopped: "연결 안 됨", connecting: "연결 중", connected: "연결됨", retrying: "재연결 중", error: "오류" } as const)[state ?? "stopped"];
}

export default App;
