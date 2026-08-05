import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./App.css";

function App() {
  const [message, setMessage] = useState("Rust 연결 확인 전");
  const [isChecking, setIsChecking] = useState(false);

  async function checkConnection() {
    setIsChecking(true);

    try {
      setMessage(await invoke<string>("greet", { name: "SSH Tunnel" }));
    } catch (error) {
      setMessage(`연결 확인 실패: ${String(error)}`);
    } finally {
      setIsChecking(false);
    }
  }

  return (
    <main className="app-shell">
      <section className="card" aria-labelledby="app-title">
        <span className="eyebrow">TAURI DESKTOP APP</span>
        <h1 id="app-title">SSH Tunnel</h1>
        <p className="description">
          React, TypeScript, Vite와 Rust로 구성된 데스크톱 앱 기본 환경입니다.
        </p>

        <div className="status" role="status" aria-live="polite">
          <span className="status-dot" aria-hidden="true" />
          <span>{message}</span>
        </div>

        <button type="button" onClick={checkConnection} disabled={isChecking}>
          {isChecking ? "확인 중..." : "Rust 백엔드 연결 확인"}
        </button>
      </section>
    </main>
  );
}

export default App;
