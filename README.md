# Codex Reset

macOS 메뉴 막대와 Windows 알림 영역에서 Codex 계정의 남은 사용량을 확인하는 앱입니다. 아이콘을 누르면 한도별 잔량과 다음 리셋 시각을 볼 수 있습니다.

## 설치

| 운영체제 | 설치 파일 | 설치 방법 |
| --- | --- | --- |
| macOS · Apple Silicon | [DMG 다운로드](dist/macos/Codex%20Reset_0.2.3_aarch64.dmg?raw=1) | DMG를 열고 **Codex Reset**을 응용 프로그램 폴더로 옮긴 뒤 실행합니다. |
| Windows · x64 | [Codex Reset 0.2.3 설치 파일 다운로드 (.exe)](https://github.com/qpalzmowksmx/Codex_Reset-Public/raw/487909274ce636952cfea4a8cfa92157d64478eb/dist/windows/Codex%20Reset_0.2.3_x64-setup.exe) | 설치 파일을 실행한 뒤 시작 메뉴에서 **Codex Reset**을 엽니다. |

macOS 배포본은 Apple 공증을 받지 않았습니다. Windows 설치 파일에는 게시자 서명이 없습니다.

<details>
<summary>Windows 설치 파일의 SHA-256 확인</summary>

파일을 내려받은 폴더에서 PowerShell을 열고 다음 명령을 실행하세요.

```powershell
Get-FileHash -Algorithm SHA256 -LiteralPath '.\Codex Reset_0.2.3_x64-setup.exe'
```

`Hash` 값이 `9B6339BC7567701FCAABDF76B29AE472249A2EBEB1607D938A330217B826B50B`와 일치하면 이 배포본과 같은 파일입니다.

</details>

## 사용

- **Codex:** 앱 아이콘을 누르고 계정 목록에서 **Codex → 로그인**을 선택합니다. 잔량은 설정한 주기에 맞춰 갱신되며, **새로고침**으로 바로 확인할 수도 있습니다.
- **Google Antigravity (macOS):** **계정 추가 → Google Antigravity**를 선택합니다. [공식 CLI(`agy`)](https://antigravity.google/docs/getting-started/?tab=cli#download-and-install)에 이미 로그인했다면 **연결 확인**을, 로그인이 필요하면 **로그인 명령 복사**를 누르세요. 지원되는 CLI에서 잔량을 대조하고 계정을 고정하면 메뉴 막대에 `5시간 / 주간` 순서로 표시됩니다. 미확인·만료된 값은 `—`입니다.

## 소스에서 빌드

Node.js와 Rust, [운영체제별 Tauri 빌드 도구](https://v2.tauri.app/start/prerequisites/)를 설치한 뒤 프로젝트 폴더에서 실행합니다.

```sh
npm ci
npm run package
```

설치 파일은 `dist/` 아래에 생성됩니다.

[MIT 라이선스](LICENSE) · [동봉된 Codex의 라이선스](licenses/codex/LICENSE) · [고지](licenses/codex/NOTICE)
