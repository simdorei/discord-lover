# Windows 무인 호스트(24시간 상시 구동 PC) 운영 가이드

개인 사무실이나 홈 서버처럼 상시 켜 두고 `discord-lover`(`Codex Discord Bot` + `external` Remote MCP)를 돌리는 Windows PC의 무인 운영 설정을 정리한 런북입니다.

## 빠른 실행 (`scripts/Configure-UnattendedHost.ps1`)

기본 모드는 **읽기 전용 점검(`-Audit`, 변경 0건)**입니다.

```powershell
# 1) 현재 상태 점검 (읽기 전용, 일반 권한 가능)
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\Configure-UnattendedHost.ps1 -Audit

# 2) OS 레벨 무인 설정 일괄 적용 (관리자 PowerShell 필수)
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\Configure-UnattendedHost.ps1 -Apply

# 3) 적용한 업데이트·전원 설정 원복 (관리자 PowerShell 필수)
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\Configure-UnattendedHost.ps1 -Restore
```

> 안전 경계: 스크립트는 **Windows 업데이트 차단·전원/절전/빠른 시작/디스크/USB 절전 해제·BSOD 자동 재부팅**만 자동 적용합니다. **BIOS 설정과 Windows 계정 비밀번호 변경은 자동화하지 않으며**, 아래 절차로 직접 1회 설정합니다.

---

## 1. 정전 후 전원 복구 시 자동 켜짐 (BIOS / UEFI)

- **Windows가 켜진 상태에서는 변경할 수 없습니다.** 일반 소비자 메인보드(ASUS, Gigabyte, MSI, ASRock)는 Windows에서 `Restore AC Power Loss`를 쓰는 공식 WMI 인터페이스를 제공하지 않습니다. 비공식 NVRAM 변조 도구는 보드 손상 위험이 있으므로 사용하지 않습니다.
- 대신 관리자 PowerShell에서 아래 명령을 실행하면 재부팅 시 `Del`/`F2` 연타 없이 바로 UEFI BIOS 설정 화면으로 진입할 수 있습니다:

```powershell
shutdown /r /fw /t 0
```

| 메인보드 제조사 | BIOS 메뉴 경로 예시 | 권장 값 |
| --- | --- | --- |
| **ASUS** | `Advanced` → `APM Configuration` → `Restore AC Power Loss` | `Power On` |
| **Gigabyte** | `Settings` → `Platform Power` → `AC BACK` | `Always On` |
| **MSI** | `Settings` → `Advanced` → `Power Management Setup` → `Restore after AC Power Loss` | `Power On` |
| **ASRock** | `Advanced` → `Chipset Configuration` → `Restore on AC/Power Loss` | `Power On` |

설정 후 `F10`(Save & Exit)으로 저장합니다.

---

## 2. 재부팅 시 자동 로그인

`Codex Discord Bot`은 `Interactive` 로그온 세션(트레이·브라우저·컴퓨터 제어)에서 동작하므로, 정전·재부팅 후 사람이 키보드를 누르지 않아도 데스크톱에 자동 진입해야 합니다.

### 방식 A: 무비밀번호 로컬 계정 + RustDesk / Tailscale (개인 사무실 권장)
- **설정**: 로컬 계정의 비밀번호를 비워 두면(`PasswordRequired = false`) 부팅 시 암호 화면 없이 즉시 데스크톱으로 진입합니다.
- **장점**: 설정이 가장 단순하고, 별도 도구 없이 재부팅 후 즉시 자동 로그인됩니다.
- **알아둘 제약**: Windows 기본 정책(`LimitBlankPasswordUse = 1`) 때문에 빈 비밀번호 계정은 **Windows 원격 데스크톱(RDP)·네트워크 SMB 공유(`\\PC\C$`)·WinRM 로그인**이 차단됩니다. 원격 화면 접속은 **Tailscale + RustDesk** 조합으로 사용하세요.

### 방식 B: 계정 비밀번호 유지 + Sysinternals `Autologon64.exe` (RDP/SMB가 필요할 때)
- 계정 비밀번호를 유지하면서 RDP·네트워크 공유도 써야 한다면 Microsoft 공식 [Sysinternals Autologon](https://learn.microsoft.com/sysinternals/downloads/autologon) (`Autologon64.exe`)을 사용합니다.
- 비밀번호를 평문 레지스트리가 아니라 **Windows LSA Secret에 암호화 저장**하며 `Winlogon\AutoAdminLogon = 1`을 설정합니다.

> 공통 주의: 자동 로그인은 부팅 즉시 잠금 화면 없이 데스크톱에 진입하므로, 물리적 접근이 통제되는 개인 사무실·자택 PC에만 적용하세요.

---

## 3. Windows 업데이트 및 강제 재부팅 차단

`UpdateOrchestrator`의 재부팅 태스크만 꺼 두면 `UsoSvc`가 백그라운드에서 업데이트를 계속 스캔·다운로드할 수 있습니다. **GPO 레지스트리(Pro 이상) + `UpdateOrchestrator` 태스크 비활성화**를 함께 적용해야 합니다(`-Apply`가 일괄 처리).

- **GPO (`HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU`)**:
  - `NoAutoUpdate = 1`
  - `AUOptions = 2` (다운로드·설치 전 알림만)
  - `NoAutoRebootWithLoggedOnUsers = 1`
- **작업 스케줄러 (`\Microsoft\Windows\UpdateOrchestrator\`) 비활성화**:
  - `Reboot_AC`, `Reboot_Battery`, `Schedule Maintenance Work`, `Schedule Wake To Work`, `Schedule Work`

> 보안 운영 팁: 업데이트를 영구 방치하지 말고 분기별 1회 정도 유휴 시간대에 수동으로 보안 패치를 적용한 뒤 재부팅하세요.

---

## 4. 전원 · 절전 · 빠른 시작 · 디스크 · USB · BSOD 자동 복구

`-Apply`가 아래 7개 항목을 한 번에 고정합니다:

| 항목 | 적용 값 | 이유 |
| --- | --- | --- |
| 절전 (`standby-timeout-ac`) | `0` (안 함) | 유휴 시 봇·MCP·Tailscale 연결 끊김 방지 |
| 최대절전 (`powercfg /hibernate`) | `off` | 디스크 절약 및 비정상 복귀 상태 방지 |
| 모니터 끄기 (`monitor-timeout-ac`) | `0` (안 함) | 원격 화면 캡처·Computer Use 검은 화면 방지 |
| **빠른 시작 (`HiberbootEnabled`)** | **`0` (끔)** | 정전·강제 재부팅 시 하이브리드 커널 상태 꼬임 및 드라이버/네트워크 오동작 방지 |
| **디스크 끄기 (`disk-timeout-ac`)** | **`0` (안 함)** | 20분 유휴 후 디스크 스핀다운 지연 및 SQLite I/O 타임아웃 방지 |
| **USB 선택적 절전 (`usb_suspend`)** | **`0` (끔)** | USB 랜카드·동글 절전으로 인한 네트워크/입력 끊김 방지 |
| **BSOD 자동 재부팅 (`AutoReboot`)** | **`1` (켬)** | 커널 오류 발생 시 블루스크린에 멈추지 않고 자동 재부팅 → 자동 로그인 → 봇 자동 복구 |

---

## 5. 부팅 후 자동 기동 체크리스트

1. **작업 스케줄러 `Codex Discord Bot`**:
   - 대상: `<repo>\codex-discord-watchdog-hidden.vbs` (로그온 시 + 1분 주기 watchdog)
   - `CODEX_REMOTE_MCP_OWNERSHIP=external` 및 `.cdr-maintenance\mcp-ownership-state.json`이 커밋되어 있으면 `cdr-runtime.exe`(봇)와 `cdr-remote-agent.exe`(Remote MCP)를 독립적으로 상시 감시·복구합니다.
2. **네트워크 / 원격 제어**:
   - `Tailscale` 서비스 시작 유형: `Automatic`
   - 필요 시 `RustDesk`를 사용자 시작프로그램(`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup`)에 등록
3. **구형 작업 정리**:
   - 이전 설치본(`codex-discord-remote*`, 구형 롤아웃/TS 브릿지 예약작업, 이전 경로 Startup `.lnk`)이 남아 있으면 부팅 시 중복 프로세스가 뜰 수 있으므로 전환 후 반드시 제거합니다.
