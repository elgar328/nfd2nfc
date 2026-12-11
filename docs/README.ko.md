# nfd2nfc

[![Homebrew](https://img.shields.io/homebrew/v/nfd2nfc)](https://formulae.brew.sh/formula/nfd2nfc)
[![Release](https://img.shields.io/github/v/release/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc/releases)
[![CI](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml/badge.svg)](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc#license)

[![English](https://img.shields.io/badge/lang-English_↗-blue)](../README.md)

NFD 파일명을 실시간으로 감지해 NFC로 변환하는 macOS 도구입니다. 다른 OS와 파일을 주고받을 때 생기는 파일명 깨짐 문제를 해결합니다.

## NFD/NFC란?

유니코드에는 한글, 악센트 문자(é, ü, ñ), 일본어(が, ぱ) 같은 조합 문자를 표현하는 대표적인 두 가지 정규화 방식이 있습니다:

- **NFC** (조합형): 하나의 코드포인트 — `가` = `U+AC00`
- **NFD** (분해형): 기본 문자 + 결합 문자 — `가` = `U+1100 U+1161`

macOS는 파일명을 NFD로 저장하지만, Windows와 Linux는 NFC를 사용합니다. 이 차이 때문에 다른 OS와 파일을 주고받으면 다음과 같은 문제가 생깁니다:

- 한글이 자모로 풀어져서 표시됨 (예: 한글 → ㅎㅏㄴㄱㅡㄹ)
- 일본어 가나의 탁점·반탁점이 떨어져 표시됨 (예: ガ → カ゛, パ → ハ゜)
- 악센트 문자가 잘못 표시되거나 정렬이 깨짐
- Git이 같은 파일을 추적되지 않거나 변경된 것으로 인식
- 클라우드 동기화나 압축 해제 시 경로를 찾지 못함

**nfd2nfc**는 TUI와 CLI, 그리고 변환을 자동으로 처리하는 백그라운드 감시 서비스를 제공합니다.

## 주요 기능

- **자동 변환** — 백그라운드에서 동작하며, 지정한 폴더의 NFD 파일명을 NFC로 변환
- **가벼운 동작** — 감시 항목이 100만 개여도 대기 중 메모리 2.2~2.4 MB, CPU 사용률 거의 0%
- **감시 경로 설정** — 폴더를 하위 폴더까지 또는 바로 아래 항목만 감시하고, 원하지 않는 폴더는 제외
- **보호 패턴** — 앱, 사진 보관함, 숨김 폴더, 시스템 위치 등은 그 안의 항목까지 이름을 바꾸지 않음
- **수동 변환** — 파일 하나 또는 폴더 전체의 파일명을 NFD↔NFC로 변환
- **로그 뷰어** — 과거 watcher 로그 조회 및 실시간 로그 스트리밍
- **직관적인 TUI** — 화면에 모든 단축키가 표시되며 마우스 조작도 가능
- **CLI 모드** — 스크립트와 AI 에이전트 친화적, `--json` 출력과 `--dry-run` 지원

## Home

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/home.png" alt="Home" width="750" />

Home 탭에서 watcher 서비스의 현재 상태를 확인하고, 시작/중지/재시작할 수 있습니다.

## Config

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/config.png" alt="Config" width="750" />

Config 탭에서 감시할 폴더와 보호 패턴을 관리합니다. 폴더는 하위 폴더까지 감시하는 **Watch**, 바로 아래만 감시하는 **Watch (top level)**, 제외하는 **Exclude** 중 하나로 지정합니다. 보호 패턴에는 `~/Library`, `*.app`처럼 이름을 바꾸지 않을 항목을 등록합니다.

## Logs

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/logs.png" alt="Logs" width="750" />

Logs 탭에서 과거 watcher 로그를 조회하거나 실시간으로 확인할 수 있습니다. 로그는 macOS 시스템 로그에 기록되며, 보관 기간은 OS가 관리합니다.

## Browser

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/browser.png" alt="Browser" width="750" />

Browser 탭에서 파일과 폴더의 정규화 형식(NFD/NFC)을 확인하고 직접 변환할 수 있습니다.

## CLI 모드

인수 없이 `nfd2nfc`를 실행하면 TUI가 실행됩니다. 커맨드를 추가하면 CLI 모드로 동작합니다. 각 커맨드의 세부 옵션은 `nfd2nfc <command> --help`로 확인할 수 있습니다.

```
nfd2nfc status [--json]
nfd2nfc watcher start|stop|restart
nfd2nfc config list [--json]
nfd2nfc config add <path> [--action watch|watch_top_level|exclude] [--dry-run] [--json]
nfd2nfc config remove <index> [--dry-run] [--json]
nfd2nfc config protect list [--json]
nfd2nfc config protect add|remove <pattern> [--dry-run] [--json]
nfd2nfc config protect reset [--dry-run] [--json]
nfd2nfc config check <path>... [--json]
nfd2nfc convert <path> [--mode name|top_level|recursive] [--target nfc|nfd] [--no-protect] [--dry-run] [--json]
nfd2nfc log show [--last 30m] [--json]
nfd2nfc log stream [--json]
```

명령이나 옵션을 잘못 입력하면 종료 코드 2, 그 밖의 오류는 종료 코드 1로 끝납니다. 변환하지 못한 항목이 남거나 변환이 거부된 경우도 오류에 포함됩니다.

사용 예시:

```
$ nfd2nfc status
Watcher:          running
Version:          3.0.0
Binary:           /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc
Watcher binary:   /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc-watcher
Config:           ~/.config/nfd2nfc/config.toml
Config applied:   yes
Plist:            ~/Library/LaunchAgents/io.github.elgar328.nfd2nfc.plist
Registered paths: 6 total (4 active, 1 redundant, 1 not found)
Protect patterns: 16
Full Disk Access: granted
Update:           up to date
```

## 왜 일반 NFC가 아닌가?

일반 NFC는 분해된 글자를 합칠 뿐 아니라 CJK 호환 한자도 통합 한자로 바꿉니다. 예를 들어 `神` U+FA19는 `神` U+795E가 되는데, 일본어 글꼴에서는 두 글자의 모양이 다릅니다.

nfd2nfc는 파일명에서 분해된 부분만 합치고 나머지 글자는 그대로 둡니다. 분해된 한글, 가나, 악센트 문자는 일반 NFC와 똑같이 합쳐집니다.

## 제한 사항

nfd2nfc는 macOS가 파일명을 NFD로 저장하여 다른 OS에서 파일명이 깨지는 문제를 근본적으로 해결합니다. 다만 브라우저, 이메일 서비스, 클라우드 스토리지, 메시징 앱, 압축 도구 등은 파일을 주고받는 과정에서 자체적으로 파일명을 NFD로 변환할 수 있습니다. 이는 각 앱 고유의 동작으로, nfd2nfc가 관여할 수 없는 영역입니다.

HFS+, 대소문자 구분 APFS, exFAT, FAT, UDF 형식의 디스크(USB 메모리, SD 카드, 예전 Mac용 외장 드라이브 등)에서는 변환한 이름이 유지되지 않으므로 파일명을 그대로 둡니다.

## 설치 방법

[Homebrew](https://brew.sh)를 통해 설치할 수 있습니다:

```bash
brew install nfd2nfc
```

실행:

```bash
nfd2nfc
```

처음 실행하면 watcher 서비스가 LaunchAgent로 자동 등록됩니다. 이후 TUI나 CLI에서 시작/중지할 수 있습니다.

### 권한 설정

Watcher가 파일을 변환할 때 macOS가 폴더 접근 권한을 반복적으로 요청한다면, watcher 바이너리에 **전체 디스크 접근 권한**을 부여하세요:

1. `which nfd2nfc-watcher`를 실행하여 바이너리 경로 확인
2. **시스템 설정 → 개인정보 보호 및 보안 → 전체 디스크 접근 권한** 열기
3. 이미 `nfd2nfc-watcher`가 목록에 있다면 **토글을 끄는 것이 아니라 완전히 제거** (항목 선택 후 `-` 버튼)
4. `+` 클릭 → `Cmd+Shift+G`를 눌러 1단계의 경로를 입력하고 추가
5. `nfd2nfc status`를 실행하여 **Full Disk Access**가 `granted`로 표시되는지 확인

### 마이그레이션

v2.0.7부터 nfd2nfc가 개인 tap에서 homebrew-core로 이전되었습니다. v2.0.6 이하 버전을 사용 중이라면 다음 명령으로 마이그레이션할 수 있습니다:

```bash
brew uninstall nfd2nfc
brew untap elgar328/nfd2nfc
brew install nfd2nfc
```

### 업그레이드

```bash
brew upgrade nfd2nfc
```

전체 디스크 접근 권한을 사용 중이라면, 업그레이드 후 해당 권한을 다시 설정해야 합니다.

## 제거 방법

```bash
brew uninstall nfd2nfc
```

## License

[MIT](../LICENSE)
