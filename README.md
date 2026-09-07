# Tunnel Desk

## 최신 릴리스 다운로드

- [GitHub에서 최신 릴리스 확인 및 다운로드](https://github.com/nathak/ssh-tunnel/releases/latest)
- [Windows x64 설치 파일 다운로드 (v0.1.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.1.0/SSH.Tunnel_0.1.0_x64-setup.exe)
- [macOS Apple Silicon DMG 다운로드 (v0.1.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.1.0/SSH.Tunnel_0.1.0_aarch64.dmg)
- [macOS Intel DMG 다운로드 (v0.1.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.1.0/SSH.Tunnel_0.1.0_x64.dmg)

Tauri 2, Rust, React, TypeScript로 만든 Windows/macOS용 SSH 로컬 포트 포워딩 관리 앱입니다.

## 주요 기능

- 프로젝트 하나에서 동일한 Bastion을 공유하는 여러 로컬 터널 관리
- SSH 비밀번호 또는 PEM 개인 키 인증
- 프로젝트별 연결/해제 및 실시간 상태 표시
- SSH ping 상태 확인과 연결 종료 시 자동 재시도
- JSON 설정 가져오기/내보내기
- Bastion 호스트 키 최초 신뢰(TOFU) 후 지문 고정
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

빌드된 파일은 [v0.1.0 릴리스](https://github.com/nathak/ssh-tunnel/releases/tag/v0.1.0)에 정식 등록되어 있으며(2026-09-07, `Actions` 실행 [34093332367](https://github.com/nathak/ssh-tunnel/actions/runs/34093332367) 결과물), 위 "최신 릴리스 다운로드" 링크로 바로 받을 수 있습니다.

현재 macOS 빌드는 테스트용 ad-hoc 서명을 사용합니다. 실행 시 Gatekeeper 경고가 뜨면 파일을 마우스 우클릭 후 "열기"를 선택하세요. 외부 사용자에게 정식 배포할 때는 Apple Developer의 `Developer ID Application` 인증서와 Apple 공증 설정을 추가해야 경고를 없앨 수 있습니다.

## 설정 예시

기존 명령의 각 `-L 로컬포트:대상호스트:대상포트` 항목을 프로젝트 안의 터널 한 개로 등록합니다. 예를 들어 `-L 3306:rds.example.com:3306`은 로컬 포트 `3306`, 대상 호스트 `rds.example.com`, 대상 포트 `3306`으로 입력합니다.
