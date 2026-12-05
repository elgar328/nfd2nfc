# nfd2nfc

[![Homebrew](https://img.shields.io/homebrew/v/nfd2nfc)](https://formulae.brew.sh/formula/nfd2nfc)
[![Release](https://img.shields.io/github/v/release/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc/releases)
[![CI](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml/badge.svg)](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc#license)

[![English](https://img.shields.io/badge/lang-English_↗-blue)](../README.md)

> [!NOTE]
> **nfd2nfc가 homebrew-core에 등록되었습니다!** 기존 tap에서 설치한 경우 [마이그레이션](#마이그레이션) 안내를 확인하세요.

NFD 파일명을 실시간으로 감지해 NFC로 변환하는 macOS 도구입니다. 다른 OS와 파일을 주고받을 때 생기는 파일명 깨짐 문제를 해결합니다.

## NFD/NFC란?

유니코드에는 한글, 악센트 문자(é, ü, ñ), 일본어(が, ぱ) 같은 조합 문자를 표현하는 두 가지 정규화 방식이 있습니다:

- **NFC** (조합형): 하나의 코드포인트 — `가` = `U+AC00`
- **NFD** (분해형): 기본 문자 + 결합 문자 — `가` = `U+1100 U+1161`

macOS는 파일명을 NFD로 저장하지만, Windows와 Linux는 NFC를 사용합니다. 이 차이 때문에 다른 OS와 파일을 주고받으면 다음과 같은 문제가 생깁니다:

- 한글이 자모로 풀어져서 표시됨 (예: 한글 → ㅎㅏㄴㄱㅡㄹ)
- 악센트 문자가 잘못 표시되거나 정렬이 깨짐
- Git이 같은 파일을 변경된 것으로 인식
- 클라우드 동기화나 압축 해제 시 경로를 찾지 못함

**nfd2nfc**는 TUI와 CLI, 그리고 백그라운드 감시 서비스를 통해 이 문제를 자동으로 해결합니다.

## 주요 기능

- **실시간 감시** — NFD 파일명이 생성되면 즉시 NFC로 변환
- **놓치지 않는 변환** — 감시 폴더로 옮기거나 복사하거나 압축을 푼 폴더는 안의 항목까지 변환하고, watcher가 꺼져 있던 동안 생긴 이름은 시작할 때 변환하며, macOS가 파일 시스템 이벤트를 놓치면 다시 스캔. 정상 종료한 다음 시작할 때는 감시 폴더 전체를 다시 읽지 않고 macOS 변경 기록에서 바뀐 것만 처리하며, 그 기록에 기댈 수 없으면 전체를 다시 확인
- **즉시 적용되는 설정** — watcher를 재시작하지 않아도 설정 변경이 바로 반영
- **감시 경로 설정** — 폴더를 하위 폴더까지 또는 바로 아래 항목만 감시하고, 원하지 않는 폴더는 제외
- **보호 패턴** — 앱, 사진 보관함, 숨김 폴더, 시스템 위치 안의 항목은 이름을 바꾸지 않음
- **수동 변환** — 파일명을 NFD/NFC 간 변환, 폴더 단위 재귀 변환 지원
- **로그 뷰어** — 과거 감시 로그 조회 및 실시간 로그 스트리밍
- **직관적인 TUI** — 화면에 모든 단축키가 표시되며 마우스 조작도 가능
- **CLI 모드** — 스크립트와 AI 에이전트 친화적, `--json` 출력과 `--dry-run` 지원

## Home

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/home.png" alt="Home" width="750" />

Home 탭에서 watcher 서비스의 현재 상태를 확인하고, 시작/중지/재시작할 수 있습니다.

## Config

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/config.png" alt="Config" width="750" />

Config 탭은 **Watch paths**와 **Protect patterns** 두 화면으로 구성됩니다. `w`, `p` 키를 누르거나 제목을 클릭해 전환합니다.

**Watch paths**는 watcher가 감시할 디렉토리입니다. 각 항목에는 액션이 하나 있습니다.

| 액션 | 동작 |
|---|---|
| `watch` | 디렉토리 안의 모든 항목을 하위 디렉토리까지 변환 |
| `watch_top_level` | 디렉토리 바로 아래 항목만 변환 |
| `exclude` | 디렉토리 자신의 이름과 그 안의 모든 항목을 건드리지 않음 |

항목이 겹치면 더 안쪽(구체적인) 항목의 설정을 따릅니다. 등록한 디렉토리 자신의 이름과 그 디렉토리를 담고 있는 상위 폴더의 이름은 바꾸지 않습니다. 그래야 등록한 경로가 계속 맞습니다.

감시 디렉토리 안에 마운트된 다른 볼륨(디스크 이미지, 네트워크 공유 등)으로는 감시가 이어지지 않습니다. 그 볼륨의 이름도 변환하려면 해당 폴더를 별도 항목으로 등록하세요. 볼륨이 마운트된 폴더 자체의 이름은 바꾸지 않습니다.

**Protect patterns**는 watcher와 수동 변환(Protect가 켜져 있을 때) 모두에서 절대 이름을 바꾸지 않는 항목입니다. 패턴은 두 종류입니다.

- **이름**: `*.app`, `.*`처럼 쓰며(`*`, `?` 와일드카드 지원), 모든 파일과 폴더 이름에 대해 비교합니다.
- **경로**: `~/Library`처럼 `/` 또는 `~/`로 시작하며, 그 폴더와 그 안의 모든 항목을 보호합니다.

비교할 때 대소문자와 유니코드 정규화 형식은 구분하지 않습니다. 패턴은 감시 디렉토리 안쪽을 기준으로 판정하므로, 보호된 위치 안의 폴더도 직접 감시할 수 있습니다. 예를 들어 `~/Library` 안에 있는 iCloud Drive가 그렇습니다. Protect가 켜져 있으면 수동 변환도 보호된 대상이나 보호된 위치 안의 대상을 거부합니다. 판정 기준은 같습니다: 대상을 포함하는 감시 디렉토리, 없으면 `/`부터 봅니다. 기본값은 `~/Library`, macOS 시스템 폴더, 숨김 항목, 앱 번들, 미디어 보관함을 보호하며, `r` 키로 기본값을 복구할 수 있습니다.

`exclude`는 watcher의 감시 범위만 제한하지만, 보호 패턴은 수동 변환에도 적용됩니다. exclude 경로는 폴더가 없을 때도 적용되므로, 나중에 그 자리에 만들어진 폴더도 건드리지 않습니다.

설정 변경은 TUI, CLI, 설정 파일 직접 수정 중 어느 방법이든 바로 적용됩니다. 변경으로 새로 감시하게 된 곳은 스캔합니다. 설정 파일을 읽을 수 없으면 watcher는 이전 설정을 유지합니다. 어떤 경로를 watcher가 어떻게 처리하는지, 어느 규칙 때문인지는 `nfd2nfc config check <경로>`로 확인할 수 있습니다(설정 파일을 읽을 수 없으면 오류로 끝납니다).

설정 파일은 `~/.config/nfd2nfc/config.toml`입니다.

```toml
config_version = 3

protect_patterns = [
    "~/Library",
    ".*",
    "*.app",
]

[[paths]]
path = "~/Documents"
action = "watch"

[[paths]]
path = "~/Documents/Archive"
action = "exclude"
```

## Logs

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/logs.png" alt="Logs" width="750" />

Logs 탭에서 과거 watcher 로그를 조회하거나 실시간으로 확인할 수 있습니다. 로그는 macOS 시스템 로그에 기록되며, 보관 기간은 OS가 관리합니다.

## Browser

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/browser.png" alt="Browser" width="750" />

Browser 탭에서 파일과 디렉토리의 정규화 형식(NFD/NFC)을 확인하고 직접 변환할 수 있습니다. Watcher는 시작할 때 감시 디렉토리에 이미 있는 이름도 변환하므로, 이 탭은 감시하지 않는 위치를 변환하거나 NFD로 변환할 때 사용하세요.

**Protect**가 켜져 있으면 변환 시 보호 패턴에 해당하는 항목을 건너뛰고, 선택한 항목 자체가 보호되어 있으면 변환하지 않습니다(예: 감시 디렉토리 밖의 `~/Library` 안이나 `/tmp` 안). `p` 키로 끄면 보호된 항목까지 변환하며, 탭을 벗어나면 다시 켜집니다. 설정 파일을 읽을 수 없으면 Protect가 켜진 변환은 기본 패턴으로 대신하지 않고 거부됩니다. 파일을 고치거나 Protect를 끄세요(CLI에서는 `--no-protect`).

조합형과 분해형 문자가 섞인 이름은 **Mixed**로 표시되며 NFC로 변환됩니다.

폴더 변환(이 탭과 CLI)은 내용을 내려받지 않은 iCloud 폴더도 건너뛰고 몇 개를 건너뛰었는지 알려 줍니다. 변환하려고 내려받지 않게 하기 위해서입니다.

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

오류가 나면 종료 코드 1로 끝납니다. 변환하지 못한 항목이 하나라도 남은 경우도 마찬가지이며, 이때도 결과(또는 JSON)는 그대로 출력됩니다. 보호 때문에 거부된 변환도 종료 코드 1로 끝나며 stdout에는 아무것도 출력하지 않습니다. 파싱할 수 없는 인수(알 수 없는 옵션이나 `--mode bogus`, `config remove 0`, `log show --last 1x` 같은 값)는 종료 코드 2로 끝납니다.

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

## 제한 사항

nfd2nfc는 macOS가 파일명을 NFD로 저장하여 다른 OS에서 파일명이 깨지는 문제를 근본적으로 해결합니다. 다만 브라우저, 이메일 서비스, 클라우드 스토리지, 메시징 앱, 압축 도구 등은 파일을 주고받는 과정에서 자체적으로 파일명을 NFD로 변환할 수 있습니다. 이는 각 앱 고유의 동작으로, nfd2nfc가 관여할 수 없는 영역입니다.

이름을 바꾼 대로 저장하는 볼륨에서만 변환합니다. HFS+는 이름을 항상 분해형으로 저장하고, 대소문자 구분 APFS는 이름을 처음 만든 형태 그대로 유지하며, exFAT·FAT·UDF는 저장 형태와 관계없이 macOS에서 분해형으로 보여 주므로, 이런 볼륨의 이름은 그대로 둡니다(볼륨마다 한 번 로그를 남깁니다).

## 설치 방법

[Homebrew](https://brew.sh)를 통해 설치할 수 있습니다:

```bash
brew install nfd2nfc
```

실행:

```bash
nfd2nfc
```

처음 실행하면 watcher 서비스가 LaunchAgent로 자동 등록됩니다. 이후 TUI나 CLI에서 시작/중지할 수 있습니다. watcher가 비정상 종료되면 다시 시작되며, 10분 안에 세 번 실패하면 직접 시작할 때까지 멈춰 있습니다.

### 권한 설정

Watcher가 macOS 개인정보 보호 설정으로 보호되는 폴더(데스크탑, 문서 등)를 감시하기 시작할 때 macOS가 접근 허용 여부를 물을 수 있습니다. 응답할 때까지 watcher는 기다리며, TUI에는 해당 폴더와 함께 **Waiting**이, `nfd2nfc status`에는 `running, waiting to open <폴더>`가 표시됩니다.

Watcher가 파일을 변환할 때 macOS가 폴더 접근 권한을 반복적으로 요청한다면, watcher 바이너리에 **전체 디스크 접근 권한**을 부여하세요:

1. `which nfd2nfc-watcher`를 실행하여 바이너리 경로 확인
2. **시스템 설정 → 개인정보 보호 및 보안 → 전체 디스크 접근 권한** 열기
3. 이미 `nfd2nfc-watcher`가 목록에 있다면 **토글을 끄는 것이 아니라 완전히 제거** (항목 선택 후 `-` 버튼)
4. `+` 클릭 → `Cmd+Shift+G`를 눌러 1단계의 경로를 입력하고 추가
5. `nfd2nfc status`를 실행하여 **Full Disk Access**가 `granted`로 표시되는지 확인

새 버전으로 업데이트한 후에는 위 단계를 다시 진행하여 전체 디스크 접근 권한을 다시 설정해야 합니다.

> **참고:** macOS Tahoe 26.1~26.2에서는 시스템 버그로 인해 커맨드라인 바이너리에 전체 디스크 접근 권한이 적용되지 않습니다. 이 문제는 macOS 26.3에서 해결되었습니다.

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

3.0 이후 버전에서 업그레이드하면 실행 중인 watcher가 새 버전으로 스스로 재시작합니다.

전체 디스크 접근 권한을 사용 중이라면, 업그레이드 후 해당 권한을 다시 설정해야 합니다. 그다음 `nfd2nfc watcher restart`를 실행하면 시작 스캔이 그동안 읽지 못한 폴더까지 다시 확인합니다.

**2.x에서 업그레이드하는 경우:** 실행 중이던 2.x watcher는 업그레이드 중에 멈추고 서비스 등록도 해제됩니다. 업그레이드 후 `nfd2nfc`(또는 `nfd2nfc watcher start`)를 한 번 실행하면 새 버전이 등록되고 시작됩니다. 또한 3.0부터 설정 파일 형식이 바뀌었습니다. 업그레이드 후 `nfd2nfc`를 처음 실행하면 설정이 자동으로 변환되고(`ignore` → `exclude`, `children` → `watch_top_level`; `children` 모드의 `ignore` 항목은 그 아래 전체를 제외합니다. 같은 폴더에 대한 항목이 여러 개면 2.x가 실제로 적용하던 하나만 남깁니다) 기본 보호 패턴이 추가됩니다. 이전 파일은 `~/.config/nfd2nfc/config.toml.v2.bak`으로 보관됩니다. 업그레이드 후 watcher가 처음 시작할 때 감시 디렉토리에 이미 있는 NFD 이름도 변환합니다. 그 뒤에 전체 디스크 접근 권한을 부여했다면 watcher를 재시작해 이 스캔을 다시 실행하세요.

## 제거 방법

```bash
brew uninstall nfd2nfc
```

## License

[MIT](../LICENSE)
