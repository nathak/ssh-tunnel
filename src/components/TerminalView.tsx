import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { resetHostKey, toConnectError, trustHostKey } from "../api";
import type { ConnectError, TerminalEvent } from "../api";
import { HostKeyPrompt } from "./HostKeyPrompt";

function decodeBase64(value: string) {
  const binary = atob(value);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

interface PaneProps {
  projectId: string;
  host: string;
  /** 보이는 동안에만 크기를 맞추고 포커스를 준다. 숨겨도 세션은 유지된다. */
  visible: boolean;
}

function TerminalPane({ projectId, host, visible }: PaneProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const termRef = useRef<Terminal | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<"connecting" | "open" | "closed">("connecting");
  const [error, setError] = useState<ConnectError | null>(null);

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;
    // StrictMode는 개발 모드에서 마운트를 두 번 하므로, 정리 함수가 세션을 닫고
    // 늦게 도착한 open 응답도 `cancelled`로 걸러서 세션이 중복으로 남지 않게 한다.
    let cancelled = false;
    let sessionId: string | null = null;
    setState("connecting");
    setError(null);

    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      scrollback: 5000,
      fontFamily: 'ui-monospace, "Cascadia Mono", Menlo, Consolas, monospace',
      theme: { background: "#08101d", foreground: "#edf3fc" },
      // 원격이 보내는 OSC 8 링크는 기본 처리기(confirm + window.open) 대신 http(s)만 시스템 브라우저로 연다.
      linkHandler: {
        activate: (_event, uri) => {
          if (/^https?:\/\//i.test(uri)) openUrl(uri).catch(() => undefined);
        },
      },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(container);
    termRef.current = term;
    fitRef.current = fit;
    const refit = () => {
      if (container.offsetWidth > 0 && container.offsetHeight > 0) fit.fit();
    };
    refit();

    const pendingInput: string[] = [];
    const write = (data: string) => {
      if (sessionId) invoke("terminal_write", { sessionId, data }).catch(() => undefined);
      else pendingInput.push(data);
    };
    const dataSub = term.onData(write);
    const resizeSub = term.onResize(({ cols, rows }) => {
      if (sessionId) invoke("terminal_resize", { sessionId, cols, rows }).catch(() => undefined);
    });

    const channel = new Channel<TerminalEvent>();
    channel.onmessage = (event) => {
      if (cancelled) return;
      if (event.kind === "data") term.write(decodeBase64(event.data));
      else if (event.kind === "exit") term.write(`\r\n[프로세스 종료: 코드 ${event.code}]`);
      else {
        term.write(`\r\n[세션 종료: ${event.reason}]\r\n`);
        setState("closed");
      }
    };

    invoke<string>("terminal_open", { projectId, cols: term.cols, rows: term.rows, onEvent: channel })
      .then((id) => {
        if (cancelled) {
          invoke("terminal_close", { sessionId: id }).catch(() => undefined);
          return;
        }
        sessionId = id;
        setState("open");
        // 연결하는 동안 바뀐 크기는 sessionId가 없어서 버려졌으므로 지금 한 번 맞춘다.
        invoke("terminal_resize", { sessionId: id, cols: term.cols, rows: term.rows }).catch(() => undefined);
        pendingInput.splice(0).forEach(write);
        term.focus();
      })
      .catch((reason) => {
        if (cancelled) return;
        setError(toConnectError(reason));
        setState("closed");
      });

    let timer: number | undefined;
    const observer = new ResizeObserver(() => {
      window.clearTimeout(timer);
      timer = window.setTimeout(refit, 100);
    });
    observer.observe(container);

    return () => {
      cancelled = true;
      window.clearTimeout(timer);
      observer.disconnect();
      dataSub.dispose();
      resizeSub.dispose();
      if (sessionId) invoke("terminal_close", { sessionId }).catch(() => undefined);
      term.dispose();
      termRef.current = null;
      fitRef.current = null;
    };
  }, [projectId, attempt]);

  useEffect(() => {
    if (!visible) return;
    // 숨겨진 동안 크기가 0이었을 수 있으므로 다시 보일 때 맞춘다.
    const frame = requestAnimationFrame(() => {
      const container = containerRef.current;
      if (container && container.offsetWidth > 0) fitRef.current?.fit();
      termRef.current?.focus();
    });
    return () => cancelAnimationFrame(frame);
  }, [visible]);

  const reconnect = () => setAttempt((value) => value + 1);

  return (
    <div className="terminal-pane">
      <div className="terminal-surface" ref={containerRef} />
      {state === "connecting" && <div className="terminal-overlay">연결 중...</div>}
      {error && (error.kind === "other" ? (
        <div className="terminal-overlay">
          <p>{error.message}</p>
          <button className="primary" onClick={reconnect}>다시 연결</button>
        </div>
      ) : (
        <div className="terminal-overlay">
          <HostKeyPrompt
            error={error}
            host={host}
            onTrust={(fingerprint) => trustHostKey(projectId, fingerprint).then(reconnect).catch((reason) => setError(toConnectError(reason)))}
            onReset={() => resetHostKey(projectId).then(reconnect).catch((reason) => setError(toConnectError(reason)))}
            onCancel={() => setError(null)}
          />
        </div>
      ))}
      {state === "closed" && !error && (
        <div className="terminal-reconnect"><button className="secondary small" onClick={reconnect}>다시 연결</button></div>
      )}
    </div>
  );
}

interface ViewProps {
  projectId: string;
  host: string;
  visible: boolean;
}

export function TerminalView({ projectId, host, visible }: ViewProps) {
  const [tabs, setTabs] = useState<number[]>([1]);
  const [active, setActive] = useState(1);
  const counter = useRef(1);

  const addTab = () => {
    counter.current += 1;
    const id = counter.current;
    setTabs((current) => [...current, id]);
    setActive(id);
  };

  const closeTab = (id: number) => {
    const next = tabs.filter((tab) => tab !== id);
    setTabs(next);
    if (active === id && next.length) setActive(next[next.length - 1]);
  };

  return (
    <div className={`terminal-view ${visible ? "" : "hidden"}`}>
      <div className="terminal-tabs">
        {tabs.map((id, index) => (
          <span key={id} className={`terminal-tab ${active === id ? "active" : ""}`}>
            <button onClick={() => setActive(id)}>터미널 {index + 1}</button>
            <button className="tab-close" onClick={() => closeTab(id)} title="터미널 닫기">×</button>
          </span>
        ))}
        <button className="terminal-add" onClick={addTab} title="새 터미널">＋</button>
      </div>
      <div className="terminal-panes">
        {tabs.map((id) => (
          <div key={id} className={`terminal-slot ${active === id ? "" : "hidden"}`}>
            <TerminalPane projectId={projectId} host={host} visible={visible && active === id} />
          </div>
        ))}
        {!tabs.length && <div className="terminal-empty"><button className="primary" onClick={addTab}>새 터미널 열기</button></div>}
      </div>
    </div>
  );
}
