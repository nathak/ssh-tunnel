# Tunnel Desk

## 최신 릴리스 다운로드

- [GitHub에서 최신 릴리스 확인 및 다운로드](https://github.com/nathak/ssh-tunnel/releases/latest)
- [Windows x64 설치 파일 다운로드 (v0.1.0)](https://github.com/nathak/ssh-tunnel/releases/download/v0.1.0/SSH.Tunnel_0.1.0_x64-setup.exe)

Tauri 2, Rust, React, TypeScript로 만든 Windows용 SSH 로컬 포트 포워딩 관리 앱입니다.

## 주요 기능

- 프로젝트 하나에서 동일한 Bastion을 공유하는 여러 로컬 터널 관리
- SSH 비밀번호 또는 PEM 개인 키 인증
- 프로젝트별 연결/해제 및 실시간 상태 표시
- SSH ping 상태 확인과 연결 종료 시 자동 재시도
- JSON 설정 가져오기/내보내기
- Bastion 호스트 키 최초 신뢰(TOFU) 후 지문 고정

일반 설정은 실행 파일이 있는 폴더의 `ssh-tunnel-data/projects.json`에 저장됩니다. 비밀번호와 PEM 암호는 설정 파일에 기록하지 않고 Windows 자격 증명 관리자에 저장합니다. 내보낸 JSON에도 인증 정보는 포함되지 않습니다.

## 개발 실행

Windows에서 Node.js LTS, Rust MSVC 툴체인, Microsoft C++ Build Tools, WebView2 Runtime이 필요합니다.

```powershell
npm install
npm run tauri dev
```

프론트엔드만 확인하려면 다음 명령을 사용합니다.

```powershell
npm run dev
```

## 패키징

```powershell
npm run tauri build -- --bundles nsis
```

설치 파일은 `src-tauri/target/release/bundle/nsis`에 생성됩니다.

GitHub 저장소의 `Actions` 탭에서 `Windows package` 워크플로를 수동 실행해도 NSIS 설치 파일을 만들 수 있습니다. 결과는 실행 화면의 Artifacts에서 7일 동안 내려받을 수 있습니다.

## 설정 예시

기존 명령의 각 `-L 로컬포트:대상호스트:대상포트` 항목을 프로젝트 안의 터널 한 개로 등록합니다. 예를 들어 `-L 3306:rds.example.com:3306`은 로컬 포트 `3306`, 대상 호스트 `rds.example.com`, 대상 포트 `3306`으로 입력합니다.
