# Tunnel Desk

## 최신 릴리스 다운로드

- [GitHub에서 최신 릴리스 확인 및 다운로드](https://github.com/nathak/ssh-tunnel/releases/latest)
- [Windows x64 설치 파일 다운로드 (v0.6.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.6.0/SSH.Tunnel_0.6.0_x64-setup.exe)
- [macOS Apple Silicon DMG 다운로드 (v0.6.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.6.0/SSH.Tunnel_0.6.0_aarch64.dmg)
- [macOS Intel DMG 다운로드 (v0.6.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.6.0/SSH.Tunnel_0.6.0_x64.dmg)

Tauri 2, Rust, React, TypeScript로 만든 Windows/macOS용 SSH 로컬 포트 포워딩 관리 앱입니다.

## 주요 기능

- 프로젝트 하나에서 동일한 Bastion을 공유하는 여러 로컬 터널 관리
- SSH 비밀번호 또는 PEM 개인 키 인증
- 프로젝트별 연결/해제 및 실시간 상태 표시
- SSH ping 상태 확인과 연결 종료 시 자동 재시도
- JSON 설정 가져오기/내보내기
- Bastion 호스트 키 최초 신뢰(TOFU) 후 지문 고정
- Bastion에 접속하는 내장 SSH 터미널(여러 탭, 한글 입력·출력, 창 크기 변경 지원)
- SFTP 파일 탐색기: 업로드·다운로드(폴더 포함, 끌어다 놓기), 복사·이동·이름 변경, 새 폴더
  - 같은 이름의 폴더는 합치고, 겹치는 파일만 덮어쓸지 묻습니다.
  - 정렬, 이름 필터, 숨김 파일 표시 전환, 폴더 즐겨찾기
  - 여러 항목과 내용이 있는 폴더 삭제(링크가 가리키는 대상은 지우지 않음), 속성 보기와 권한 변경
  - 2MB 이하 텍스트 파일 편집, 전송 대기열(동시 3개)과 다시 시도
  - 단축키: F2 이름 변경, F4 편집, F5 새로고침, Delete 삭제, Enter 열기, Backspace 상위 폴더, Ctrl+A 전체 선택
- 터미널과 SFTP는 터널과 별도의 연결을 쓰므로 터널을 재연결해도 세션이 끊기지 않음
- 처음 접속하는 서버는 호스트 키 지문을 확인한 뒤에만 연결하고, 지문이 바뀌면 연결을 거부
- Windows Credential Manager 및 macOS Keychain 인증정보 저장

일반 설정은 운영체제의 앱 데이터 폴더 아래 `ssh-tunnel-data/projects.json`에 저장됩니다. 이전 Windows 버전이 실행 파일 옆에 저장한 설정은 새 위치로 처음 실행할 때 자동 복사됩니다. 비밀번호와 PEM 암호는 JSON에 기록하지 않으며 내보낸 파일에도 포함되지 않습니다.

## 개발 실행

공통으로 Node.js LTS와 Rust 툴체인이 필요합니다.

### Windows

Microsoft C++ Build Tools와 WebView2 Runtime을 준비합니다.

```powershell
npm install
npm run tauri dev
```

### macOS

Xcode Command Line Tools를 설치한 Mac에서 실행합니다.

```bash
xcode-select --install
npm install
npm run tauri dev
```

## 로컬 패키징

Windows NSIS 설치 파일:

```powershell
npm run tauri build -- --bundles nsis
```

macOS DMG:

```bash
npm run tauri build -- --bundles dmg
```

macOS 패키지는 Mac에서 빌드해야 합니다.

## GitHub Actions 패키징

GitHub 저장소의 `Actions` 탭에서 `Desktop package` 워크플로를 수동 실행하면 다음 파일을 동시에 만듭니다.

- Windows x64 NSIS 설치 파일
- macOS Apple Silicon DMG
- macOS Intel DMG

워크플로는 수동 실행만 지원하므로 실행하지 않으면 비용이 발생하지 않습니다. private 저장소의 macOS 러너 사용 시간은 GitHub Actions 사용량에 포함됩니다.

빌드된 파일은 [v0.6.0 릴리스](https://github.com/nathak/ssh-tunnel/releases/tag/v0.6.0)에 정식 등록되어 있으며(2026-12-28, `Actions` 실행 [52206515387](https://github.com/nathak/ssh-tunnel/actions/runs/52206515387) 결과물), 위 "최신 릴리스 다운로드" 링크로 바로 받을 수 있습니다.

현재 macOS 빌드는 테스트용 ad-hoc 서명을 사용합니다. 외부 사용자에게 정식 배포할 때는 Apple Developer의 `Developer ID Application` 인증서와 Apple 공증 설정을 추가해야 아래 경고를 없앨 수 있습니다.

### macOS에서 "손상되었습니다" 오류 해결

ad-hoc 서명 + 다운로드 격리(quarantine) 속성 때문에 Gatekeeper가 앱을 신뢰하지 못해 나오는 오류입니다. 실제로 파일이 손상된 것은 아닙니다.

1. DMG를 열어 `SSH Tunnel.app`을 반드시 **`Applications` 폴더로 먼저 옮깁니다.** (DMG가 마운트된 상태인 `/Volumes/...` 위치는 읽기 전용이라 아래 명령이 조용히 실패합니다 — `xattr` 명령이 안 먹는 가장 흔한 원인입니다.)
2. 터미널에서 실행:
   ```bash
   sudo xattr -rd com.apple.quarantine "/Applications/SSH Tunnel.app"
   ```
   (관리자 비밀번호 입력 필요. `-cr` 대신 `-rd com.apple.quarantine`을 쓰면 다른 속성 삭제 중 권한 오류로 전체가 실패하는 것을 피할 수 있습니다.)
3. 그래도 안 열리면: `시스템 설정 > 개인정보 보호 및 보안`으로 이동해 화면 하단에 뜨는 "그래도 열기" 버튼을 클릭합니다. (앱을 한 번 더블클릭해서 차단 메시지를 먼저 띄운 뒤에만 이 버튼이 나타납니다.)
4. 다운로드한 DMG 파일이 실제로 깨졌을 수도 있으니, 계속 실패하면 릴리스 페이지에서 다시 내려받아 보세요.

## 설정 예시

기존 명령의 각 `-L 로컬포트:대상호스트:대상포트` 항목을 프로젝트 안의 터널 한 개로 등록합니다. 예를 들어 `-L 3306:rds.example.com:3306`은 로컬 포트 `3306`, 대상 호스트 `rds.example.com`, 대상 포트 `3306`으로 입력합니다.
