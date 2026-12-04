//! 실제 sshd에 붙는 통합 테스트. 평소에는 `#[ignore]`이며 환경 변수로 서버를 지정한다.
//!
//! E2E_PORT: sshd 포트, E2E_USER: 사용자, E2E_KEY: 암호 없는 PEM/OpenSSH 개인 키 경로.
//! 실행: `cargo test --lib e2e -- --ignored --nocapture --test-threads=1`

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use tauri::ipc::{Channel, InvokeResponseBody};

use crate::{
    model::{AuthType, BastionConfig, ProjectInput, TunnelConfig},
    sftp::{SftpManager, TransferEvent},
    ssh::{connect::ConnectError, pool::SessionPool},
    storage::ConfigStore,
    terminal::{TerminalEvent, TerminalManager},
};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("환경 변수 {name}가 필요합니다"))
}

fn collector<T: serde::de::DeserializeOwned + Send + 'static>() -> (Channel<T>, Arc<Mutex<Vec<T>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let channel = Channel::new(move |body| {
        if let InvokeResponseBody::Json(json) = body {
            sink.lock().unwrap().push(serde_json::from_str(&json).unwrap());
        }
        Ok(())
    });
    (channel, events)
}

fn project_input(fingerprint: Option<String>) -> ProjectInput {
    ProjectInput {
        id: String::new(),
        name: "e2e".into(),
        bastion: BastionConfig {
            host: "127.0.0.1".into(),
            port: env("E2E_PORT").parse().unwrap(),
            username: env("E2E_USER"),
            auth_type: AuthType::Pem,
            pem_path: env("E2E_KEY"),
            has_secret: false,
            host_key_fingerprint: fingerprint,
        },
        tunnels: vec![TunnelConfig {
            id: String::new(),
            name: "t".into(),
            local_host: "127.0.0.1".into(),
            local_port: 15432,
            remote_host: "127.0.0.1".into(),
            remote_port: 22,
            enabled: true,
        }],
        auto_reconnect: false,
        retry_interval_secs: 5,
        health_check_interval_secs: 15,
        password: None,
        pem_passphrase: None,
    }
}

async fn wait_for<T>(events: &Arc<Mutex<Vec<T>>>, done: impl Fn(&[T]) -> bool, what: &str) {
    for _ in 0..300 {
        if done(&events.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("시간 초과: {what}");
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ssh-tunnel-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
#[ignore]
async fn host_key_terminal_and_sftp_against_real_server() {
    let dir = temp_dir();
    let store = Arc::new(Mutex::new(ConfigStore::in_dir(dir.join("data"))));
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let project = store.lock().unwrap().save_project(project_input(None)).unwrap();
    let pool = Arc::new(SessionPool::new());

    // 1) 지문이 없으면 확인 전에는 연결이 거부되고, 관측한 지문이 오류로 온다.
    let fingerprint = match pool.acquire(&store, &project.id).await {
        Err(ConnectError::HostKeyUnknown { fingerprint }) => fingerprint,
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    assert!(fingerprint.starts_with("SHA256:"));
    assert!(
        store.lock().unwrap().project(&project.id).unwrap().bastion.host_key_fingerprint.is_none(),
        "확인 전에는 지문이 저장되면 안 된다"
    );

    // 2) 다른 지문이 고정돼 있으면 거부된다.
    let wrong = store.lock().unwrap().save_project(project_input(Some("SHA256:wrong".into()))).unwrap();
    match pool.acquire(&store, &wrong.id).await {
        Err(ConnectError::HostKeyMismatch { expected, got }) => {
            assert_eq!(expected, "SHA256:wrong");
            assert_eq!(got, fingerprint);
        }
        other => panic!("HostKeyMismatch를 기대했지만 {:?}", other.err()),
    }

    // 3) 사용자가 신뢰하면 연결되고, 같은 연결을 재사용한다.
    store.lock().unwrap().update_fingerprint(&project.id, fingerprint.clone()).unwrap();
    let handle = pool.acquire(&store, &project.id).await.expect("신뢰 후에는 연결돼야 한다");
    let again = pool.acquire(&store, &project.id).await.unwrap();
    assert!(Arc::ptr_eq(&handle, &again), "풀은 살아 있는 연결을 재사용해야 한다");

    // 4) 터미널: 셸이 실행되고 출력이 오고 종료 코드가 온다. 한글도 깨지지 않는다.
    let terminals = Arc::new(TerminalManager::new());
    let (channel, events) = collector::<TerminalEvent>();
    let session = terminals.open(Arc::clone(&handle), 80, 24, channel).await.unwrap();
    terminals
        .write(&session, "echo hello-$((6*7)); echo 한글-테스트; stty size; exit 3\n".as_bytes().to_vec())
        .await
        .unwrap();
    terminals.resize(&session, 100, 30).await.unwrap();
    wait_for(&events, |e| e.iter().any(|x| matches!(x, TerminalEvent::Closed { .. })), "터미널 종료").await;
    {
        let events = events.lock().unwrap();
        let mut output = Vec::new();
        for event in events.iter() {
            if let TerminalEvent::Data { data } = event {
                output.extend(STANDARD.decode(data).unwrap());
            }
        }
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("hello-42"), "출력: {text}");
        assert!(text.contains("한글-테스트"), "출력: {text}");
        // 입력 직후 resize(100x30)를 보냈으므로 stty는 변경된 창 크기를 봐야 한다.
        assert!(text.contains("30 100"), "리사이즈가 PTY에 전달돼야 한다: {text}");
        assert!(events.iter().any(|e| matches!(e, TerminalEvent::Exit { code: 3 })), "종료 코드 3");
    }

    // 5) SFTP: 목록, mkdir, 업로드, 다운로드(무결성), 이름 변경, 삭제.
    let sftp = Arc::new(SftpManager::new());
    let opened = sftp.open(Arc::clone(&handle)).await.unwrap();
    let work = format!("{}/e2e-{}", opened.home.trim_end_matches('/'), uuid::Uuid::new_v4());
    sftp.mkdir(&opened.session_id, &work).await.unwrap();

    let payload: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let local_src = dir.join("src.bin");
    std::fs::write(&local_src, &payload).unwrap();
    let remote_file = format!("{work}/file.bin");

    let (channel, up_events) = collector::<TransferEvent>();
    sftp.upload(&opened.session_id, local_src.to_string_lossy().into(), remote_file.clone(), false, channel)
        .await
        .unwrap();
    wait_for(&up_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Completed | TransferEvent::Failed { .. })), "업로드").await;
    assert!(up_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Completed)), "업로드 실패: {:?}", up_events.lock().unwrap());

    let listing = sftp.list(&opened.session_id, &work).await.unwrap();
    assert_eq!(listing.len(), 1, "{listing:?}");
    assert_eq!(listing[0].name, "file.bin");
    assert_eq!(listing[0].size, payload.len() as u64);

    // 같은 이름은 overwrite=false면 거부된다.
    let (channel, dup_events) = collector::<TransferEvent>();
    sftp.upload(&opened.session_id, local_src.to_string_lossy().into(), remote_file.clone(), false, channel).await.unwrap();
    wait_for(&dup_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Failed { .. } | TransferEvent::Completed)), "중복 업로드").await;
    assert!(dup_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Failed { .. })));

    let local_dst = dir.join("dst.bin");
    let (channel, down_events) = collector::<TransferEvent>();
    sftp.download(&opened.session_id, remote_file.clone(), local_dst.to_string_lossy().into(), false, channel).await.unwrap();
    wait_for(&down_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Completed | TransferEvent::Failed { .. })), "다운로드").await;
    assert!(down_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Completed)), "다운로드 실패: {:?}", down_events.lock().unwrap());
    assert_eq!(std::fs::read(&local_dst).unwrap(), payload, "다운로드한 내용이 같아야 한다");
    assert!(!dir.join("dst.bin.part").exists(), ".part 파일이 남으면 안 된다");

    // 취소: 큰 파일 업로드를 시작하자마자 취소하면 최종 파일도 .part도 남지 않는다.
    let big = dir.join("big.bin");
    std::fs::write(&big, vec![7u8; 64 * 1024 * 1024]).unwrap();
    let big_remote = format!("{work}/big.bin");
    let (channel, big_events) = collector::<TransferEvent>();
    let transfer = sftp.upload(&opened.session_id, big.to_string_lossy().into(), big_remote, false, channel).await.unwrap();
    wait_for(&big_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Started { .. })), "큰 업로드 시작").await;
    sftp.cancel(&transfer).await;
    wait_for(&big_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Cancelled | TransferEvent::Completed | TransferEvent::Failed { .. })), "취소").await;
    assert!(big_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Cancelled)), "{:?}", big_events.lock().unwrap());
    let names: Vec<String> = sftp.list(&opened.session_id, &work).await.unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["file.bin".to_string()], "취소 후 부분 파일이 남았다: {names:?}");

    let renamed = format!("{work}/renamed.bin");
    sftp.rename(&opened.session_id, &remote_file, &renamed).await.unwrap();
    assert_eq!(sftp.list(&opened.session_id, &work).await.unwrap()[0].name, "renamed.bin");
    sftp.remove(&opened.session_id, &renamed, false).await.unwrap();
    sftp.remove(&opened.session_id, &work, true).await.unwrap();
    assert!(sftp.list(&opened.session_id, &work).await.is_err(), "삭제한 디렉터리는 읽을 수 없어야 한다");
    sftp.close(&opened.session_id).await;

    // 6) 프로젝트 연결을 닫으면 풀에서 빠지고, 다음 acquire는 새 연결을 만든다.
    pool.close_project(&project.id).await;
    let fresh = pool.acquire(&store, &project.id).await.unwrap();
    assert!(!Arc::ptr_eq(&handle, &fresh));
    pool.close_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
