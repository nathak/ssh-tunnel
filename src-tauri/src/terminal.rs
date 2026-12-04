use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use russh::ChannelMsg;
use serde::Serialize;
use tauri::ipc::Channel;
use tokio::sync::{mpsc, Mutex};

use crate::ssh::pool::SshHandle;

/// 출력을 이 크기까지 모았다가 보낸다. IPC 호출 수를 줄이기 위한 값이다.
const FLUSH_BYTES: usize = 32 * 1024;
const FLUSH_INTERVAL: Duration = Duration::from_millis(10);

#[cfg_attr(test, derive(serde::Deserialize))]
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TerminalEvent {
    /// 원본 바이트의 base64. 문자열로 디코드하지 않아 UTF-8이 청크 경계에서 깨지지 않는다.
    Data { data: String },
    Exit { code: u32 },
    Closed { reason: String },
}

enum TermCmd {
    Input(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Close,
}

struct TerminalSession {
    tx: mpsc::UnboundedSender<TermCmd>,
}

#[derive(Default)]
pub struct TerminalManager {
    sessions: Mutex<HashMap<String, TerminalSession>>,
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 풀의 연결 위에 PTY 셸 채널을 열고 세션 ID를 돌려준다.
    pub async fn open(
        self: &Arc<Self>,
        handle: SshHandle,
        cols: u32,
        rows: u32,
        on_event: Channel<TerminalEvent>,
    ) -> Result<String> {
        let channel = handle
            .channel_open_session()
            .await
            .context("터미널 채널을 열지 못했습니다")?;
        channel
            .request_pty(true, "xterm-256color", cols.max(1), rows.max(1), 0, 0, &[])
            .await
            .context("PTY를 요청하지 못했습니다")?;
        channel
            .request_shell(true)
            .await
            .context("셸을 시작하지 못했습니다")?;

        let session_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), TerminalSession { tx });

        let manager = Arc::clone(self);
        let id = session_id.clone();
        tauri::async_runtime::spawn(async move {
            let reason = run_session(channel, rx, &on_event).await;
            manager.sessions.lock().await.remove(&id);
            let _ = on_event.send(TerminalEvent::Closed { reason });
            // 이 task가 `handle`을 들고 있는 동안 풀이 연결을 끊으면 채널도 함께 끝난다.
            drop(handle);
        });
        Ok(session_id)
    }

    pub async fn write(&self, session_id: &str, data: Vec<u8>) -> Result<()> {
        self.send(session_id, TermCmd::Input(data)).await
    }

    pub async fn resize(&self, session_id: &str, cols: u32, rows: u32) -> Result<()> {
        self.send(session_id, TermCmd::Resize { cols, rows }).await
    }

    pub async fn close(&self, session_id: &str) {
        let _ = self.send(session_id, TermCmd::Close).await;
    }

    async fn send(&self, session_id: &str, cmd: TermCmd) -> Result<()> {
        let sessions = self.sessions.lock().await;
        let session = sessions
            .get(session_id)
            .context("터미널 세션을 찾을 수 없습니다")?;
        session
            .tx
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("터미널 세션이 이미 종료되었습니다"))
    }
}

/// 세션 하나의 입출력 루프. 끝난 이유를 돌려준다.
async fn run_session(
    channel: russh::Channel<russh::client::Msg>,
    mut rx: mpsc::UnboundedReceiver<TermCmd>,
    on_event: &Channel<TerminalEvent>,
) -> String {
    let (mut reader, writer) = channel.split();
    let mut buffer: Vec<u8> = Vec::new();
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let reason = loop {
        tokio::select! {
            message = reader.wait() => match message {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    buffer.extend_from_slice(&data);
                    if buffer.len() >= FLUSH_BYTES {
                        flush(&mut buffer, on_event);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    flush(&mut buffer, on_event);
                    let _ = on_event.send(TerminalEvent::Exit { code: exit_status });
                }
                // ExitStatus는 Eof 뒤에 올 수 있으므로 Eof에서는 끝내지 않고 Close까지 기다린다.
                Some(ChannelMsg::Eof) => flush(&mut buffer, on_event),
                Some(ChannelMsg::Close) | None => {
                    break "셸이 종료되었습니다".to_owned();
                }
                Some(_) => {}
            },
            command = rx.recv() => match command {
                Some(TermCmd::Input(bytes)) => {
                    if let Err(error) = writer.data_bytes(bytes).await {
                        break format!("입력을 전송하지 못했습니다: {error}");
                    }
                }
                Some(TermCmd::Resize { cols, rows }) => {
                    let _ = writer.window_change(cols.max(1), rows.max(1), 0, 0).await;
                }
                Some(TermCmd::Close) | None => break "터미널을 닫았습니다".to_owned(),
            },
            _ = ticker.tick(), if !buffer.is_empty() => flush(&mut buffer, on_event),
        }
    };
    flush(&mut buffer, on_event);
    let _ = writer.close().await;
    reason
}

fn flush(buffer: &mut Vec<u8>, on_event: &Channel<TerminalEvent>) {
    if buffer.is_empty() {
        return;
    }
    let data = STANDARD.encode(&buffer[..]);
    buffer.clear();
    let _ = on_event.send(TerminalEvent::Data { data });
}
