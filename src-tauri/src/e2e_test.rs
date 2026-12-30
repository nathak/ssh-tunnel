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

pub(crate) fn env(name: &str) -> String {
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

pub(crate) fn project_input(fingerprint: Option<String>) -> ProjectInput {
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
            ssh: None,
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

pub(crate) fn temp_dir() -> PathBuf {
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
        Err(ConnectError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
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
        Err(ConnectError::HostKeyMismatch { expected, got, .. }) => {
            assert_eq!(expected, "SHA256:wrong");
            assert_eq!(got, fingerprint);
        }
        other => panic!("HostKeyMismatch를 기대했지만 {:?}", other.err()),
    }

    // 3) 사용자가 신뢰하면 연결되고, 같은 연결을 재사용한다.
    store.lock().unwrap().trust_target_fingerprint(&project.id, &crate::model::SessionTarget::Bastion, fingerprint.clone()).unwrap();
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

    // 4-1) 16MB 붙여넣기(수정 전 코드는 여기서 교착된다): 쓰기가 막혀도 읽기가 계속 소비돼야 연결이 교착되지 않는다.
    let (channel, paste_events) = collector::<TerminalEvent>();
    let paste_session = terminals.open(Arc::clone(&handle), 80, 24, channel).await.unwrap();
    let line = format!("{}\n", "x".repeat(63));
    let large_paste = line.repeat(16 * 1024 * 1024 / line.len());
    terminals.write(&paste_session, b"cat > /dev/null\n".to_vec()).await.unwrap();
    terminals.write(&paste_session, large_paste.clone().into_bytes()).await.unwrap();
    terminals.write(&paste_session, b"\x04echo paste-done; exit\n".to_vec()).await.unwrap();
    wait_for(&paste_events, |e| e.iter().any(|x| matches!(x, TerminalEvent::Closed { .. })), "대량 붙여넣기 후 종료").await;
    {
        let events = paste_events.lock().unwrap();
        let mut echoed = 0usize;
        let mut done = false;
        for event in events.iter() {
            if let TerminalEvent::Data { data } = event {
                let bytes = STANDARD.decode(data).unwrap();
                echoed += bytes.len();
                done |= String::from_utf8_lossy(&bytes).contains("paste-done");
            }
        }
        assert!(done, "붙여넣기 뒤에도 셸이 응답해야 한다 (에코 {echoed}바이트)");
        assert!(echoed >= large_paste.len(), "에코가 입력 크기만큼 와야 한다: {echoed}");
    }
    // 교착되지 않았다면 같은 연결에서 새 채널도 바로 열린다.
    assert!(!handle.is_closed());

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
    sftp.upload(&opened.session_id, local_src.to_string_lossy().into(), remote_file.clone(), false, None, channel)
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
    sftp.upload(&opened.session_id, local_src.to_string_lossy().into(), remote_file.clone(), false, None, channel).await.unwrap();
    wait_for(&dup_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Failed { .. } | TransferEvent::Completed)), "중복 업로드").await;
    assert!(dup_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Failed { .. })));

    let local_dst = dir.join("dst.bin");
    let (channel, down_events) = collector::<TransferEvent>();
    sftp.download(&opened.session_id, remote_file.clone(), local_dst.to_string_lossy().into(), false, channel).await.unwrap();
    wait_for(&down_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Completed | TransferEvent::Failed { .. })), "다운로드").await;
    assert!(down_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Completed)), "다운로드 실패: {:?}", down_events.lock().unwrap());
    assert_eq!(std::fs::read(&local_dst).unwrap(), payload, "다운로드한 내용이 같아야 한다");
    assert!(!dir.join("dst.bin.part").exists(), ".part 파일이 남으면 안 된다");

    // 덮어쓰기 업로드: 내용이 바뀌고 임시 파일이 남지 않는다.
    let payload2: Vec<u8> = payload.iter().map(|byte| byte.wrapping_add(1)).collect();
    std::fs::write(&local_src, &payload2).unwrap();
    let (channel, ow_events) = collector::<TransferEvent>();
    sftp.upload(&opened.session_id, local_src.to_string_lossy().into(), remote_file.clone(), true, None, channel).await.unwrap();
    wait_for(&ow_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Completed | TransferEvent::Failed { .. })), "덮어쓰기 업로드").await;
    assert!(ow_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Completed)), "덮어쓰기 실패: {:?}", ow_events.lock().unwrap());
    let local_dst2 = dir.join("dst2.bin");
    let (channel, down2_events) = collector::<TransferEvent>();
    sftp.download(&opened.session_id, remote_file.clone(), local_dst2.to_string_lossy().into(), false, channel).await.unwrap();
    wait_for(&down2_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Completed | TransferEvent::Failed { .. })), "덮어쓴 파일 다운로드").await;
    assert_eq!(std::fs::read(&local_dst2).unwrap(), payload2, "덮어쓴 내용이어야 한다");
    let names: Vec<String> = sftp.list(&opened.session_id, &work).await.unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["file.bin".to_string()], "임시 파일이 남았다: {names:?}");

    // 취소: 큰 파일 업로드를 시작하자마자 취소하면 최종 파일도 .part도 남지 않는다.
    let big = dir.join("big.bin");
    std::fs::write(&big, vec![7u8; 64 * 1024 * 1024]).unwrap();
    let big_remote = format!("{work}/big.bin");
    let (channel, big_events) = collector::<TransferEvent>();
    let transfer = sftp.upload(&opened.session_id, big.to_string_lossy().into(), big_remote, false, None, channel).await.unwrap();
    wait_for(&big_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Started { .. })), "큰 업로드 시작").await;
    sftp.cancel(&transfer).await;
    wait_for(&big_events, |e| e.iter().any(|x| matches!(x, TransferEvent::Cancelled | TransferEvent::Completed | TransferEvent::Failed { .. })), "취소").await;
    assert!(big_events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Cancelled)), "{:?}", big_events.lock().unwrap());
    let names: Vec<String> = sftp.list(&opened.session_id, &work).await.unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["file.bin".to_string()], "취소 후 부분 파일이 남았다: {names:?}");

    let renamed = format!("{work}/renamed.bin");
    sftp.rename(&opened.session_id, &remote_file, &renamed, false).await.unwrap();
    assert_eq!(sftp.list(&opened.session_id, &work).await.unwrap()[0].name, "renamed.bin");
    let (channel, removed) = collector::<TransferEvent>();
    sftp.delete(&opened.session_id, vec![work.clone()], 2, channel).await.unwrap();
    assert!(matches!(finished(&removed).await, TransferEvent::Completed), "{:?}", removed.lock().unwrap());
    assert!(sftp.list(&opened.session_id, &work).await.is_err(), "삭제한 디렉터리는 읽을 수 없어야 한다");
    sftp.close(&opened.session_id).await;

    // 6) 프로젝트 연결을 닫으면 풀에서 빠지고, 다음 acquire는 새 연결을 만든다.
    pool.close_project(&project.id).await;
    let fresh = pool.acquire(&store, &project.id).await.unwrap();
    assert!(!Arc::ptr_eq(&handle, &fresh));
    pool.close_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// 포트포워딩 대상(Bastion 뒤)에 직접 접속한다. 테스트에서는 Bastion과 대상이 같은 sshd다.
#[tokio::test]
#[ignore]
async fn tunnel_target_through_bastion() {
    use crate::model::SessionTarget;

    let dir = temp_dir();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let store = Arc::new(Mutex::new(ConfigStore::in_dir(dir.join("data"))));
    let mut input = project_input(None);
    input.tunnels[0].remote_port = env("E2E_PORT").parse().unwrap();
    let project = store.lock().unwrap().save_project(input).unwrap();
    let tunnel_id = project.tunnels[0].id.clone();
    let target = SessionTarget::Tunnel { tunnel_id: tunnel_id.clone() };
    let pool = SessionPool::new();

    // Bastion 지문부터 신뢰한다.
    let bastion_fp = match pool.acquire(&store, &project.id).await {
        Err(ConnectError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    store.lock().unwrap().trust_target_fingerprint(&project.id, &SessionTarget::Bastion, bastion_fp).unwrap();

    // 접속 정보가 없으면 거부된다.
    assert!(pool.acquire_target(&store, &project.id, &target, None).await.is_err());
    store
        .lock()
        .unwrap()
        .update_tunnel_ssh(&project.id, &tunnel_id, env("E2E_USER"), AuthType::Pem, env("E2E_KEY"), None, false)
        .unwrap();

    // 대상 지문이 확인되기 전에는 거부되고, 오류는 대상이 터널임을 알려 준다.
    let fingerprint = match pool.acquire_target(&store, &project.id, &target, None).await {
        Err(ConnectError::HostKeyUnknown { fingerprint, target: reported }) => {
            assert_eq!(reported, target);
            fingerprint
        }
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    store.lock().unwrap().trust_target_fingerprint(&project.id, &target, fingerprint).unwrap();

    let handle = pool.acquire_target(&store, &project.id, &target, None).await.expect("신뢰 후 연결");
    let bastion = pool.acquire(&store, &project.id).await.unwrap();
    assert!(!Arc::ptr_eq(&handle, &bastion), "대상 연결은 Bastion 연결과 달라야 한다");

    let terminals = Arc::new(TerminalManager::new());
    let (channel, events) = collector::<TerminalEvent>();
    let session = terminals.open(handle, 80, 24, channel).await.unwrap();
    terminals.write(&session, b"echo via-$((6*7)); exit 0\n".to_vec()).await.unwrap();
    wait_for(&events, |e| e.iter().any(|x| matches!(x, TerminalEvent::Closed { .. })), "터미널 종료").await;
    let mut output = Vec::new();
    for event in events.lock().unwrap().iter() {
        if let TerminalEvent::Data { data } = event {
            output.extend(STANDARD.decode(data).unwrap());
        }
    }
    assert!(String::from_utf8_lossy(&output).contains("via-42"));

    // 대상 주소가 바뀌면 저장된 지문은 비워진다.
    let mut changed = store.lock().unwrap().project(&project.id).unwrap();
    changed.tunnels[0].remote_host = "10.9.9.9".into();
    let saved = store.lock().unwrap().save_project(ProjectInput {
        id: changed.id.clone(), name: changed.name.clone(), bastion: changed.bastion.clone(),
        tunnels: changed.tunnels.clone(), auto_reconnect: false, retry_interval_secs: 5,
        health_check_interval_secs: 15, password: None, pem_passphrase: None,
    }).unwrap();
    let ssh = saved.tunnels[0].ssh.as_ref().expect("접속 정보는 유지");
    assert!(ssh.host_key_fingerprint.is_none(), "주소가 바뀌면 지문을 비워야 한다");
    pool.close_all().await;
}

/// 연결하는 동안 `close_project`가 끼어들어도 닫을 수 없는 연결이 풀 밖에 남지 않는다.
#[tokio::test]
#[ignore]
async fn close_during_connect_leaves_no_orphan() {
    let dir = temp_dir();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let store = Arc::new(Mutex::new(ConfigStore::in_dir(dir.join("data"))));
    let project = store.lock().unwrap().save_project(project_input(None)).unwrap();
    let probe = SessionPool::new();
    let fp = match probe.acquire(&store, &project.id).await {
        Err(ConnectError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    store.lock().unwrap().trust_target_fingerprint(&project.id, &crate::model::SessionTarget::Bastion, fp).unwrap();

    let pool = Arc::new(SessionPool::new());
    let (p, s, id) = (Arc::clone(&pool), Arc::clone(&store), project.id.clone());
    let acquiring = tokio::spawn(async move { p.acquire(&s, &id).await.map(|_| ()) });
    tokio::task::yield_now().await;
    pool.close_project(&project.id).await;
    let _ = acquiring.await.unwrap();
    // 어느 쪽이 먼저였든, 풀 안에 살아 있는 연결이 남아 있으면 안 된다.
    pool.acquire(&store, &project.id).await.expect("닫은 뒤에는 새로 연결된다");
    pool.close_project(&project.id).await;
}

/// A key the server does not know must surface as `Auth` so the tunnel stops retrying
/// instead of hammering the account until it locks.
#[tokio::test]
#[ignore]
async fn wrong_key_is_classified_as_auth_error() {
    use crate::model::SessionTarget;

    let dir = temp_dir();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let wrong_key = dir.join("wrong_key");
    let status = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&wrong_key)
        .status()
        .unwrap();
    assert!(status.success());

    let store = Arc::new(Mutex::new(ConfigStore::in_dir(dir.join("data"))));
    let mut input = project_input(None);
    input.bastion.pem_path = wrong_key.to_string_lossy().into_owned();
    let project = store.lock().unwrap().save_project(input).unwrap();
    let pool = SessionPool::new();

    let fingerprint = match pool.acquire(&store, &project.id).await {
        Err(ConnectError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    store
        .lock()
        .unwrap()
        .trust_target_fingerprint(&project.id, &SessionTarget::Bastion, fingerprint)
        .unwrap();

    match pool.acquire(&store, &project.id).await {
        Err(error @ ConnectError::Auth(_)) => assert!(!error.is_retryable()),
        other => panic!("Auth 오류를 기대했지만 {:?}", other.err()),
    }
}

async fn finished(events: &Arc<Mutex<Vec<TransferEvent>>>) -> TransferEvent {
    let done = |e: &TransferEvent| {
        matches!(e, TransferEvent::Completed | TransferEvent::Failed { .. } | TransferEvent::Cancelled)
    };
    wait_for(events, |e| e.iter().any(done), "전송 종료").await;
    events.lock().unwrap().iter().find(|e| done(e)).unwrap().clone()
}

fn skipped(events: &Arc<Mutex<Vec<TransferEvent>>>) -> usize {
    events.lock().unwrap().iter().filter(|e| matches!(e, TransferEvent::Skipped { .. })).count()
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Folder upload/download, remote copy and move. The test sshd runs on this machine, so the
/// "remote" tree can be inspected (and prepared) through the local file system.
#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn sftp_tree_transfer_copy_and_move() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = temp_dir().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let store = Arc::new(Mutex::new(ConfigStore::in_dir(dir.join("data"))));
    let project = store.lock().unwrap().save_project(project_input(None)).unwrap();
    let pool = SessionPool::new();
    let fingerprint = match pool.acquire(&store, &project.id).await {
        Err(ConnectError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    store.lock().unwrap().trust_target_fingerprint(&project.id, &crate::model::SessionTarget::Bastion, fingerprint).unwrap();
    let handle = pool.acquire(&store, &project.id).await.unwrap();
    let sftp = Arc::new(SftpManager::new());
    let id = sftp.open(handle).await.unwrap().session_id;

    let src = dir.join("src");
    let remote = dir.join("remote");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::create_dir_all(src.join("empty")).unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    let payload: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(src.join("a.bin"), &payload).unwrap();
    std::fs::set_permissions(src.join("a.bin"), std::fs::Permissions::from_mode(0o640)).unwrap();
    std::fs::write(src.join("sub/b.txt"), "hello").unwrap();
    symlink("a.bin", src.join("link")).unwrap();
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();

    // Folder upload: links are skipped, everything else arrives with its mode.
    let up = remote.join("up");
    let (channel, events) = collector::<TransferEvent>();
    sftp.upload(&id, path(&src), path(&up), false, None, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert_eq!(skipped(&events), 1);
    assert_eq!(names(&up), ["a.bin", "empty", "sub"]);
    assert_eq!(std::fs::read(up.join("a.bin")).unwrap(), payload);
    assert_eq!(std::fs::metadata(up.join("a.bin")).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(names(&remote), ["up"], "임시 폴더가 남았다");

    let (channel, events) = collector::<TransferEvent>();
    sftp.upload(&id, path(&src), path(&up), false, None, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }), "병합을 지정하지 않으면 기존 폴더는 그대로다");

    // Merge: new files arrive, existing ones change only when listed, links are not entered.
    let merge_src = dir.join("merge-src");
    for sub in ["sub", "linked", "new"] {
        std::fs::create_dir_all(merge_src.join(sub)).unwrap();
    }
    for (name, text) in [("a.txt", "new-a"), ("sub/b.txt", "new-b"), ("sub/c.txt", "new-c"), ("linked/d.txt", "d"), ("new/e.txt", "e")] {
        std::fs::write(merge_src.join(name), text).unwrap();
    }
    let merged = remote.join("merged");
    let elsewhere = dir.join("elsewhere");
    std::fs::create_dir_all(merged.join("sub")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(merged.join("a.txt"), "old-a").unwrap();
    std::fs::write(merged.join("sub/b.txt"), "old-b").unwrap();
    std::fs::set_permissions(merged.join("sub"), std::fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&elsewhere, merged.join("linked")).unwrap();

    let check = sftp.upload_check(&id, path(&merge_src), path(&merged)).await.unwrap();
    let mut found: Vec<(&str, bool)> = check.conflicts.iter().map(|c| (c.path.as_str(), c.can_overwrite)).collect();
    found.sort_unstable();
    assert!(check.merge);
    assert_eq!(found, [("a.txt", true), ("linked", false), ("sub/b.txt", true)]);

    std::fs::set_permissions(merged.join("sub/b.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    // Appears between the check and the upload: must survive.
    std::fs::write(merged.join("sub/c.txt"), "race").unwrap();
    let (channel, events) = collector::<TransferEvent>();
    sftp.upload(&id, path(&merge_src), path(&merged), false, Some(vec!["sub/b.txt".into()]), channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    let read = |name: &str| std::fs::read_to_string(merged.join(name)).unwrap();
    assert_eq!([read("a.txt"), read("sub/b.txt"), read("sub/c.txt"), read("new/e.txt")], ["old-a", "new-b", "race", "e"]);
    assert_eq!(skipped(&events), 3);
    assert!(names(&elsewhere).is_empty(), "링크 안으로 올라갔다");
    assert_eq!(std::fs::metadata(merged.join("sub")).unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(names(&merged), ["a.txt", "linked", "new", "sub"]);
    assert_eq!(names(&merged.join("sub")), ["b.txt", "c.txt"]);
    assert_eq!(std::fs::metadata(merged.join("sub/b.txt")).unwrap().permissions().mode() & 0o777, 0o600, "덮어쓴 파일의 권한");

    // Appears while its own upload runs: the plain rename is refused and the newcomer stays.
    std::fs::write(merge_src.join("race.bin"), vec![1u8; 64 * 1024 * 1024]).unwrap();
    let (channel, events) = collector::<TransferEvent>();
    sftp.upload(&id, path(&merge_src), path(&merged), false, Some(Vec::new()), channel).await.unwrap();
    wait_for(&events, |e| e.iter().any(|x| matches!(x, TransferEvent::Progress { done, .. } if *done > 0)), "전송 시작").await;
    let mut late = std::fs::OpenOptions::new().write(true).create_new(true).open(merged.join("race.bin")).expect("업로드가 먼저 끝났다");
    std::io::Write::write_all(&mut late, b"race").unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert_eq!(read("race.bin"), "race");
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, TransferEvent::Skipped { path, .. } if path.ends_with("/race.bin"))));
    assert_eq!(names(&merged), ["a.txt", "linked", "new", "race.bin", "sub"], "임시 파일이 남았다");
    std::fs::remove_file(merged.join("race.bin")).unwrap();
    std::fs::remove_file(merge_src.join("race.bin")).unwrap();

    // Cancelling a merge keeps what was there and leaves no temporary file or empty new folder.
    std::fs::create_dir_all(merge_src.join("late")).unwrap();
    std::fs::write(merge_src.join("late/big.bin"), vec![7u8; 64 * 1024 * 1024]).unwrap();
    let (channel, events) = collector::<TransferEvent>();
    let transfer = sftp.upload(&id, path(&merge_src), path(&merged), false, Some(Vec::new()), channel).await.unwrap();
    wait_for(&events, |e| e.iter().any(|x| matches!(x, TransferEvent::Progress { done, .. } if *done > 0)), "병합 진행").await;
    sftp.cancel(&transfer).await;
    assert!(matches!(finished(&events).await, TransferEvent::Cancelled), "{:?}", events.lock().unwrap());
    assert_eq!(names(&merged), ["a.txt", "linked", "new", "sub"]);
    assert_eq!(read("sub/b.txt"), "new-b");
    for extra in ["a.txt", "linked", "new/e.txt", "sub/b.txt", "sub/c.txt"] {
        std::fs::remove_file(merged.join(extra)).unwrap();
    }
    for extra in ["new", "sub", ""] {
        std::fs::remove_dir(merged.join(extra)).unwrap();
    }

    // Folder download: remote links and names that are unsafe locally are skipped.
    symlink("/etc/passwd", up.join("lnk")).unwrap();
    std::fs::write(up.join("a:b"), "x").unwrap();
    let down = dir.join("down");
    let (channel, events) = collector::<TransferEvent>();
    sftp.download(&id, path(&up), path(&down), false, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert_eq!(skipped(&events), 2);
    assert_eq!(names(&down), ["a.bin", "empty", "sub"]);
    assert_eq!(std::fs::read(down.join("sub/b.txt")).unwrap(), b"hello");

    let (channel, events) = collector::<TransferEvent>();
    sftp.download(&id, path(&up), path(&down), false, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }));

    // Remote copy keeps links as links (this also pins the SYMLINK argument order).
    let copy = remote.join("copy");
    let (channel, events) = collector::<TransferEvent>();
    sftp.copy(&id, path(&up), path(&copy), false, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert_eq!(std::fs::read_link(copy.join("lnk")).unwrap(), PathBuf::from("/etc/passwd"));
    assert_eq!(std::fs::read(copy.join("a.bin")).unwrap(), payload);
    assert_eq!(std::fs::metadata(copy.join("a.bin")).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(names(&copy), ["a.bin", "a:b", "empty", "lnk", "sub"]);

    for bad in [path(&copy), path(&up.join("sub/x"))] {
        let (channel, events) = collector::<TransferEvent>();
        sftp.copy(&id, path(&up), bad, false, channel).await.unwrap();
        assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }));
    }
    assert_eq!(names(&up.join("sub")), ["b.txt"]);

    // A FIFO would block forever when read, so the copy fails before writing anything.
    let special = remote.join("special");
    std::fs::create_dir_all(&special).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(special.join("pipe")).status().unwrap().success());
    let (channel, events) = collector::<TransferEvent>();
    sftp.copy(&id, path(&special), path(&remote.join("special-copy")), false, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }));
    assert_eq!(names(&remote), ["copy", "special", "up"]);

    // Move and rename never replace anything.
    let moved = copy.join("sub/a.bin");
    sftp.rename(&id, &path(&copy.join("a.bin")), &path(&moved), false).await.unwrap();
    assert!(moved.exists() && !copy.join("a.bin").exists());
    assert!(sftp.rename(&id, &path(&copy.join("a:b")), &path(&moved), false).await.is_err());
    assert_eq!(std::fs::read(&moved).unwrap(), payload);
    assert!(copy.join("a:b").exists());
    assert!(sftp.rename(&id, &path(&copy), &path(&copy.join("sub/inside")), false).await.is_err());
    assert!(sftp.rename(&id, &path(&copy.join("a:b")), &format!("{}/..", path(&copy)), false).await.is_err());

    // Overwrite is opt-in, file over file only, and never touches folders or the source itself.
    let target = copy.join("target");
    std::fs::write(&target, "old").unwrap();
    assert!(sftp.rename(&id, &path(&copy.join("a:b")), &path(&target), false).await.is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    sftp.rename(&id, &path(&copy.join("a:b")), &path(&target), true).await.unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"x");
    assert!(!copy.join("a:b").exists());
    assert!(sftp.rename(&id, &path(&target), &path(&copy.join("sub")), true).await.is_err());
    assert!(sftp.rename(&id, &path(&copy.join("empty")), &path(&target), true).await.is_err());
    assert!(sftp.rename(&id, &path(&target), &path(&target), true).await.is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"x");

    let (channel, events) = collector::<TransferEvent>();
    sftp.copy(&id, path(&copy.join("sub/b.txt")), path(&target), true, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert_eq!(std::fs::read(&target).unwrap(), b"hello");
    assert_eq!(names(&copy), ["empty", "lnk", "sub", "target"], "임시 파일이 남았다");
    for (from, to) in [(copy.join("sub"), target.clone()), (target.clone(), copy.join("sub")), (target.clone(), target.clone())] {
        let (channel, events) = collector::<TransferEvent>();
        sftp.copy(&id, path(&from), path(&to), true, channel).await.unwrap();
        assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }));
    }
    assert_eq!(std::fs::read(&target).unwrap(), b"hello");

    // Private sources stay private, also while the transfer is still running.
    let private = dir.join("private");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(private.join("secret"), vec![1u8; 32 * 1024 * 1024]).unwrap();
    std::fs::set_permissions(private.join("secret"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    for (source, destination) in [(private.clone(), remote.join("p-dir")), (private.join("secret"), remote.join("p-file"))] {
        let (channel, events) = collector::<TransferEvent>();
        sftp.upload(&id, path(&source), path(&destination), false, None, channel).await.unwrap();
        wait_for(&events, |e| e.iter().any(|x| matches!(x, TransferEvent::Progress { .. })), "진행").await;
        for name in names(&remote).iter().filter(|name| name.ends_with(".part")) {
            assert_eq!(mode(&remote.join(name)) & 0o077, 0, "전송 중 {name}이 노출됐다");
        }
        assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    }
    assert_eq!((mode(&remote.join("p-dir")), mode(&remote.join("p-dir/secret")), mode(&remote.join("p-file"))), (0o700, 0o600, 0o600));
    for extra in ["p-dir/secret", "p-file"] {
        std::fs::remove_file(remote.join(extra)).unwrap();
    }
    std::fs::remove_dir(remote.join("p-dir")).unwrap();

    // Cancelling a folder transfer leaves nothing behind.
    std::fs::write(src.join("big.bin"), vec![7u8; 64 * 1024 * 1024]).unwrap();
    let (channel, events) = collector::<TransferEvent>();
    let transfer = sftp.upload(&id, path(&src), path(&remote.join("cancelled")), false, None, channel).await.unwrap();
    wait_for(&events, |e| e.iter().any(|x| matches!(x, TransferEvent::Started { .. })), "시작").await;
    sftp.cancel(&transfer).await;
    assert!(matches!(finished(&events).await, TransferEvent::Cancelled), "{:?}", events.lock().unwrap());
    assert_eq!(names(&remote), ["copy", "special", "up"]);

    sftp.close(&id).await;
    pool.close_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Recursive delete, chmod and text editing against the same local server.
#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn sftp_delete_chmod_edit() {
    use crate::remote_ops::{Eol, SaveResult};
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = temp_dir().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let store = Arc::new(Mutex::new(ConfigStore::in_dir(dir.join("data"))));
    let project = store.lock().unwrap().save_project(project_input(None)).unwrap();
    let pool = SessionPool::new();
    let fingerprint = match pool.acquire(&store, &project.id).await {
        Err(ConnectError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
        other => panic!("HostKeyUnknown을 기대했지만 {:?}", other.err()),
    };
    store.lock().unwrap().trust_target_fingerprint(&project.id, &crate::model::SessionTarget::Bastion, fingerprint).unwrap();
    let handle = pool.acquire(&store, &project.id).await.unwrap();
    let sftp = Arc::new(SftpManager::new());
    let id = sftp.open(handle).await.unwrap().session_id;
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    let set = |p: &std::path::Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();

    let outside = dir.join("outside");
    let tree = dir.join("tree");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(outside.join("keep"), "keep").unwrap();
    set(&outside.join("keep"), 0o604);
    std::fs::write(tree.join("a"), "a").unwrap();
    std::fs::write(tree.join("sub/run"), "b").unwrap();
    set(&tree.join("a"), 0o644);
    set(&tree.join("sub/run"), 0o744);
    symlink(&outside, tree.join("ln")).unwrap();

    // Recursive chmod leaves link targets alone and keeps data files non-executable.
    let (channel, events) = collector::<TransferEvent>();
    sftp.chmod(&id, path(&tree), 0o750, true, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert_eq!((mode(&tree), mode(&tree.join("a")), mode(&tree.join("sub/run"))), (0o750, 0o640, 0o740));
    assert_eq!(mode(&outside.join("keep")), 0o604);
    let (channel, events) = collector::<TransferEvent>();
    sftp.chmod(&id, path(&tree.join("ln")), 0o777, false, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }));

    // Editing keeps CRLF and the mode, and notices changes made elsewhere.
    let note = dir.join("note.txt");
    std::fs::write(&note, "one\r\ntwo\r\n").unwrap();
    set(&note, 0o640);
    let file = sftp.read_text(&id, &path(&note)).await.unwrap();
    assert_eq!((file.text.as_str(), file.eol, file.editable), ("one\ntwo\n", Eol::Crlf, true));
    let saved = sftp.write_text(&id, &file.path, "one\nthree\n", file.eol, file.stamp, false).await.unwrap();
    let SaveResult::Saved { stamp } = saved else { panic!("{saved:?}") };
    assert_eq!(std::fs::read(&note).unwrap(), b"one\r\nthree\r\n");
    assert_eq!(mode(&note), 0o640);
    std::fs::write(&note, "changed elsewhere").unwrap();
    assert!(matches!(sftp.write_text(&id, &file.path, "mine", Eol::Lf, stamp, false).await.unwrap(), SaveResult::Changed { .. }));
    assert_eq!(std::fs::read(&note).unwrap(), b"changed elsewhere");
    assert!(matches!(sftp.write_text(&id, &file.path, "mine", Eol::Lf, stamp, true).await.unwrap(), SaveResult::Saved { .. }));
    assert_eq!(std::fs::read(&note).unwrap(), b"mine");
    std::fs::write(dir.join("binary"), [0xffu8, 0]).unwrap();
    std::fs::write(dir.join("huge"), vec![b'a'; 2 * 1024 * 1024 + 1]).unwrap();
    assert!(sftp.read_text(&id, &path(&dir.join("binary"))).await.is_err());
    assert!(sftp.read_text(&id, &path(&dir.join("huge"))).await.is_err());
    assert!(names(&dir).iter().all(|name| !name.ends_with(".part")));

    // Delete: counts, the confirmation limit, links, and a folder that cannot be emptied.
    let locked = tree.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("stuck"), "x").unwrap();
    set(&locked, 0o500);
    let summary = sftp.delete_scan(&id, vec![path(&tree), path(&tree.join("a"))]).await.unwrap();
    assert_eq!((summary.files, summary.dirs, summary.links, summary.total), (3, 3, 1, 7));
    for bad in ["/", "/.."] {
        assert!(sftp.delete_scan(&id, vec![bad.to_string()]).await.is_err(), "{bad}");
    }
    let (channel, events) = collector::<TransferEvent>();
    sftp.delete(&id, vec![path(&tree)], summary.total - 1, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Failed { .. }));
    assert!(tree.join("a").exists());

    let (channel, events) = collector::<TransferEvent>();
    sftp.delete(&id, vec![path(&tree)], summary.total, channel).await.unwrap();
    match finished(&events).await {
        TransferEvent::Failed { message } => assert!(message.contains("1개를 지우지 못했습니다 (4개 삭제됨)"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(names(&tree), ["locked"]);
    assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"keep", "링크 대상이 지워졌다");

    set(&locked, 0o700);
    let (channel, events) = collector::<TransferEvent>();
    sftp.delete(&id, vec![path(&tree)], 3, channel).await.unwrap();
    assert!(matches!(finished(&events).await, TransferEvent::Completed), "{:?}", events.lock().unwrap());
    assert!(!tree.exists());

    sftp.close(&id).await;
    pool.close_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
