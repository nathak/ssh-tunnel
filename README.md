# SSH Tunnel

Tauri 2, React 19, TypeScript, Vite로 구성한 데스크톱 앱 기본 프로젝트입니다.

## 개발 환경

Windows에서 실행하려면 다음 항목이 필요합니다.

- Node.js LTS와 npm
- Rust MSVC 툴체인
- Microsoft C++ Build Tools (`Desktop development with C++` 워크로드)
- Microsoft Edge WebView2 Runtime (최신 Windows에는 기본 설치됨)

## 실행

```powershell
npm install
npm run tauri dev
```

프런트엔드만 확인하려면 다음 명령을 사용합니다.

```powershell
npm run dev
```

## 빌드

```powershell
npm run tauri build
```

빌드 결과는 `src-tauri/target/release/bundle`에 생성됩니다.

## GitHub Actions 패키징

GitHub 저장소의 `Actions` 탭에서 `Windows package` 워크플로를 선택하고
`Run workflow`를 누르면 Windows NSIS 설치 파일을 빌드합니다.

완료된 설치 파일은 워크플로 실행 화면의 `Artifacts`에서 내려받을 수 있으며
7일 후 자동 삭제됩니다. 이 워크플로는 비용 제어를 위해 수동 실행만 지원합니다.

## 주요 구조

- `src`: React 프런트엔드
- `src-tauri/src`: Rust 백엔드와 Tauri 명령
- `src-tauri/tauri.conf.json`: 창, 앱 식별자, 번들 설정
- `src-tauri/capabilities`: Tauri 권한 설정
