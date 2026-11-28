# WinSerialNotifier

[![CI](https://github.com/siklosi/WinSerialNotifier/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/siklosi/WinSerialNotifier/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#licence)
[![Windows 11](https://img.shields.io/badge/platform-Windows%2011%20x64-0078D4.svg)](#requirements)
A modern serial-port notifier for Windows 11, written in Rust. It sits in the
notification area, watches every COM port on the machine, and raises a native
Windows toast the moment a serial device is plugged in or removed — showing the
assigned `COMx`, the Device Manager name, and any label you gave that device.

![Settings window](docs/settings.png)

*Screenshots:* [Ports](docs/settings.png) · [Launchers](docs/settings-launchers.png) · [General](docs/settings-general.png)

It is a from-scratch successor to the classic *Serial Port Notifier*: no console
window, no polling, no installer, no runtime to deploy — a single executable.

---

## Contents

- [Features](#features)
- [Requirements](#requirements)
- [Build](#build)
- [First run](#first-run)
- [Using it](#using-it)
- [Custom labels](#custom-labels)
- [Launchers and template variables](#launchers-and-template-variables)
- [Configuration file](#configuration-file)
- [Command-line switches](#command-line-switches)
- [How it works](#how-it-works)
- [Testing](#testing)
- [Troubleshooting](#troubleshooting)
- [Limitations](#limitations)

---

## Features

**Detection**
- Event driven hot-plug detection: a message-only window registered for
  `GUID_DEVINTERFACE_COMPORT` receives `WM_DEVICECHANGE`; no polling loop ever
  runs.
- Handles the real-world timing problem where the driver publishes the COM port
  a fraction of a second after the arrival event (bounded retries, then a
  reconcile against `SetupAPI`).
- Survives Explorer restarts: the icon is re-added when the shell broadcasts
  `TaskbarCreated`.
- Cleans up the garbage strings some legacy USB-UART drivers leave in the
  `PortName` registry value, so a port is always reported as clean `COMx` ASCII.

**Notifications**
- Native Windows 11 toasts with device name, VID:PID, custom label and a
  "Open in …" action button; connect/disconnect toggles, sound toggle, a pause
  switch and a banner length of about 7, 15 or 25 seconds (Windows offers 7 and
  25 natively; the 15 second option is shown as *long* and dismissed early).
- Clicking a toast starts your default launcher for that port.
- If toasts are unavailable (policy, focus assist), it falls back to a tray
  balloon instead of staying silent.

**Tray menu**
- Ports newest-first, each with a submenu: launch a configured program,
  copy `COMx`, rename.
- Global items: Settings, Pause, Run at startup, open configuration folder, exit.
- Light/dark adaptive icon, drawn procedurally at runtime (no image assets).

**Settings window** (created only when you ask for it)
- *Ports*: attached ports with a live status dot, VID:PID, friendly name and the
  baud rate / launcher in use. Clicking a port — attached **or** remembered —
  opens its settings: name, binding, baud rate and launcher. Removing a
  remembered port asks for confirmation first.
- *Program Launchers*: full CRUD with file/folder pickers, argument templates
  and the "default on notification click" choice.
- *General & Notifications*: the toggles above plus a test-notification button
  and shortcuts to the config file and log.
- Closing the window only hides it; the daemon keeps running.

**Robustness**
- Single instance via a named mutex (`Global\WinSerialNotifierSingleInstance`);
  a second launch asks the running instance to open its settings.
- Configuration is written atomically; a hand-edited file that fails to parse is
  preserved as `config.toml.broken-<timestamp>` and defaults are used.
- Rotating log file, so long-running installs cannot fill the disk.

---

## Requirements

| Item | Version |
|---|---|
| Windows | 11 (developed and verified here; Windows 10 1809+ uses the same APIs but was not tested) |
| Architecture | `x86_64-pc-windows-msvc` |
| Rust | 1.88 or newer (edition 2021) |
| Build tools | MSVC linker — *Visual Studio Build Tools* with the "Desktop development with C++" workload, or Visual Studio 2022 |

The project links the CRT statically (`.cargo/config.toml` sets
`target-feature=+crt-static`), so the produced executable has **no VC++
redistributable dependency** — copy it to a machine with no developer tooling and
it runs.

---

## Build

```powershell
git clone https://github.com/siklosi/WinSerialNotifier.git
cd WinSerialNotifier
cargo build --release
```

The executable is produced at:

```
target\release\winserialnotifier.exe
```

Release builds use size optimisation, LTO, symbol stripping and a static CRT,
producing a single ~6 MB executable with no external runtime. For a debug build,
use `cargo build` and run `target\debug\winserialnotifier.exe --diagnose`.

Optional checks:

```powershell
cargo test                 # 47 unit/integration tests
cargo clippy --all-targets # no warnings
```

### Deploying

Copy `winserialnotifier.exe` anywhere writable for your user — a typical choice
is `%LOCALAPPDATA%\Programs\WinSerialNotifier\`. Do not run it from a network
share. Start it once; enable **Run at Windows Startup** from the tray menu (or
the settings window) to make it permanent.

The program is per-user: configuration, logs and the two registry keys it needs
live in your own profile, and no administrator rights are required.

---

## Releases

Releases are cut from a tag; nothing is published from a plain branch push.

```powershell
# bump `version` in Cargo.toml first, then
git tag v0.1.0
git push origin v0.1.0
```

The `Release` workflow checks that the tag matches `Cargo.toml`, builds in release
mode, runs the tests and clippy, and attaches `winserialnotifier.exe` plus
`SHA256SUMS.txt` to the GitHub Release.

## First run

1. Start `winserialnotifier.exe`. Nothing opens — that is deliberate. Look for
   the icon next to the clock (Windows 11 may hide new icons in the overflow
   flyout; drag it onto the taskbar if you want it always visible).
2. The first start writes `%APPDATA%\WinSerialNotifier\config.toml` with three
   ready-to-use launchers (Windows Terminal, PuTTY, PowerShell).
3. Left-click or right-click the icon to open the port menu.

---

## Using it

### Tray menu

```
WinSerialNotifier — 2 serial ports
──────────────────────────────────
[Scope] COM13 — USB Serial Device (COM13)   ▸
COM1 — Communications Port (COM1)           ▸
──────────────────────────────────
Settings & Launchers…
Pause Notifications
Run at Windows Startup
──────────────────────────────────
Open Configuration Folder
Exit
```

Opening a port's submenu shows:

```
Open in Windows Terminal
Open in PuTTY (115200)
Open in PowerShell serial session
──────────────────────────
VID_303A&PID_1001
Copy “COM13”
Rename / Set Custom Label…
```

Ports appear in the order they were attached (newest first). Ports that existed
before the application started are listed by port number, because Windows does
not record when they were plugged in.

### Notifications

An arrival toast carries the port name, the Device Manager friendly name, the
VID:PID and your label. Clicking the body (or the "Open in …" button) starts the
launcher marked as the default. Removal toasts open the settings window when
clicked.

`Send test notification` in *General & Notifications* raises a real toast, which
is the quickest way to confirm Windows is delivering them.

---

## Custom labels

A label does two things: it is shown in the tray menu and in toasts, and it makes
a port identifiable at a glance.

When you rename a port you choose what the label is attached to:

| Binding | Meaning | Use when |
|---|---|---|
| **This physical device** | Stored against the adapter's VID/PID plus USB serial number | The device is a real USB adapter that Windows may renumber (`COM7` → `COM9` after replugging another device). The label follows the hardware. |
| **This COM port number** | Stored against `COM7` itself | The port is virtual (Bluetooth SPP, `com0com`, a debugger's virtual port) or the device has no serial number. |

A device binding always wins over a port binding for the same connection, so you
can keep a generic `COM7` name *and* a specific name for one particular adapter.

Unplugged devices keep their labels under *Remembered labels*, where they can be
edited or deleted.

---

## Launchers and template variables

![Launchers](docs/settings-launchers.png)

Each launcher has a name, an executable, an argument template, an optional
working folder, an enabled flag and the "default on notification click" radio.

The template is split into arguments with Windows quoting rules *first*, then
each variable is substituted into its own argument and passed to `CreateProcess`
with correct quoting. A device label containing spaces, quotes or `&` therefore
cannot break the command line.

| Variable | Expands to | Example |
|---|---|---|
| `{port}` | port name | `COM11` |
| `{port_num}` | numeric part | `11` |
| `{label}` | your label, empty if none | `Bench scope` |
| `{title}` | label and port, or just the port | `Bench scope — COM11` |
| `{friendly_name}` | Device Manager name | `CP210x USB to UART Bridge (COM11)` |
| `{vid_pid}` | vendor/product id | `VID_10C4&PID_EA60` |
| `{device_key}` | stable adapter identity | `VID_10C4&PID_EA60\|SN:0001` |

Unknown `{…}` sequences are left untouched, so a PowerShell script block in a
template survives. The child process additionally receives `WSN_PORT`,
`WSN_PORT_NUM`, `WSN_LABEL` and `WSN_FRIENDLY_NAME` in its environment.

Bare program names (`wt.exe`, `pwsh.exe`) are resolved against `PATH` *and* the
per-user `WindowsApps` folder, which is where App Execution Aliases such as
Windows Terminal live. If a program cannot be found the tray shows a balloon with
the exact name that failed instead of failing silently.

The first-run defaults are *PowerShell serial session* (spawned directly — the
default for a notification click), *Windows Terminal* and *PuTTY*. One caveat
decides their templates: **Windows Terminal treats `;` as its own command
separator**, so a PowerShell one-liner containing semicolons is split by WT and
the tail of the command line is passed to `CreateProcess` as a program name
(`error 0x80070002`). Templates for `wt.exe` therefore avoid `;`, while the
PowerShell launcher, spawned directly, may use full scripts.

---

## Configuration file

`%APPDATA%\WinSerialNotifier\config.toml`, written atomically and safe to edit by
hand while the application is not running (or with the settings window, which
writes it for you).

```toml
version = 1

[general]
notify_connect = true     # toast when a port appears
notify_disconnect = true  # toast when a port disappears
play_sound = true         # include the notification sound
paused = false            # master mute (also a tray menu item)
run_at_startup = false    # mirror of the HKCU Run entry
toast_duration = "short"  # "short" (7 s), "medium" (15 s) or "long" (25 s)
log_enabled = false       # write winserialnotifier.log

[[launchers]]
id = "default-terminal"                       # internal, do not reuse
name = "Windows Terminal"
path = "wt.exe"
args = "new-tab --title \"{title}\" pwsh -NoExit -Command \"...\""
workdir = ""
default_on_toast = true                       # at most one launcher
enabled = true

[[aliases]]
label = "Bench scope"
bind = "device"                               # "device" or "port"
baud = 115200                                 # per-device baud rate
launcher_id = "securecrt"                     # per-device launcher (optional)
device_key = "VID_10C4&PID_EA60|SN:0001"
com_port = "COM11"
vid_pid = "VID_10C4&PID_EA60"
friendly_name = "Silicon Labs CP210x USB to UART Bridge (COM11)"
instance_id = "USB\\VID_10C4&PID_EA60\\0001"
last_seen = "2026-11-27 23:49:47"
```

Other files in the same folder:

| File | Purpose |
|---|---|
| `winserialnotifier.log` | rotating log (1 MiB, one previous file kept). **Off by default** for new installs; enable *Write a log file* under General → Diagnostics |
| `diagnostics.txt` | written by `--diagnose` |
| `config.toml.broken-*` | preserved copy of a file that failed to parse |

---

## Command-line switches

| Switch | Purpose |
|---|---|
| *(none)* | Start the tray agent (normal use). |
| `--tray` | Same; used by the "Run at Windows Startup" entry. |
| `winserialnotifier://open?port=COM11` | What a toast click passes. Starts the launcher for a port; forwarded to the running instance if there is one. |
| `winserialnotifier://settings` | Open the settings window. |
| `--test-toast` | Raise one real notification and exit — end-to-end check of the notification path. |
| `--diagnose` | Write `%APPDATA%\WinSerialNotifier\diagnostics.txt` (ports with all metadata, theme, startup entry, integrity level, configuration) and print it. |
| `--quit` | Ask the running instance to exit cleanly (removes its tray icon and saves the configuration). Prints whether an instance was found. |
| `--clear-toasts` | Remove this application's notifications from the Windows Notification Center (`Win+N`) and print how many were removed. Works whether or not the daemon is running. |
| `--ui-selftest` | Developer check: verifies the settings window can be created on its own thread. Exits 0/1. |

---

## How it works

```
        ┌──────────────── main thread (hidden host window, message loop) ──────────────┐
        │  tray icon + menus · single writer of AppState · lifecycle · single instance │
        └───────▲───────────────────────────────▲──────────────────────▲───────────────┘
   WM_DEVICECHANGE  │  WM_APP "events pending"  │  commands (channel) │  winserialnotifier://
        ┌───────────┴──────────────┐   ┌────────┴────────┐   ┌─────────┴──────────────┐
        │ wsn-device-monitor       │   │ wsn-toast-worker│   │ wsn-gui (on demand)    │
        │ message-only window      │   │ WinRT toasts    │   │ eframe/egui settings   │
        │ RegisterDeviceNotification│  │ AUMID registry  │   │ reads state, sends     │
        │ SetupAPI enumeration     │   │ own COM apartment│  │ CoreCmd, hides on close│
        └──────────────────────────┘   └─────────────────┘   └────────────────────────┘
```

- **Message-only window** (`HWND_MESSAGE`) on the monitor thread registers for
  `GUID_DEVINTERFACE_COMPORT` and reconciles the enumerated port set on arrival,
  removal and `DBT_DEVNODES_CHANGED`. Removals are reported with the metadata
  captured while the port was still present, so a disconnect toast still names
  the device.
- **State** is a single `Arc<RwLock<AppState>>`. Only the main thread writes it;
  the GUI takes short read locks and never blocks the daemon.
- **Toasts** are created on a dedicated worker with its own COM apartment. The
  AppUserModelID is registered per user, so Windows lists the app under
  *Settings → System → Notifications* with its own icon.
- **Activation** uses protocol activation rather than an out-of-process COM
  activator: the toast carries `winserialnotifier://open?port=COM11`, Windows
  starts the registered URI handler, and a running instance receives the link
  through `WM_COPYDATA` (with `SendMessageTimeout`, so a hung instance cannot
  hang the launcher). This works for unpackaged apps without registering a
  proxy/stub, and it also works when the tray agent is not running.
- **The GUI thread** is spawned on first use. Closing the window is intercepted
  (`ViewportCommand::CancelClose` + hide); re-opening only needs
  `ViewportCommand::Visible(true)` after `request_repaint()`.

### Source layout

| File | Contents |
|---|---|
| `src/main.rs` | entry point, `AppState`, command handling, single instance, message loop, diagnostics |
| `src/config.rs` | configuration model, atomic save/load, logging, registry helpers, startup entry |
| `src/device_monitor.rs` | message-only window, `WM_DEVICECHANGE`, SetupAPI enumeration, port-name sanitising |
| `src/notifications.rs` | toast XML, AppUserModelID + URI registration, WinRT worker, activation parsing |
| `src/tray.rs` | `Shell_NotifyIconW`, adaptive icon rendering, window procedure, menu realisation |
| `src/menu.rs` | the tray menu as data (labels, order, check states) + tests |
| `src/launcher.rs` | template tokenising/expansion, program resolution, process spawning, clipboard |
| `src/ui.rs` | the eframe settings window and its lifecycle |

---

## Testing

### 1. Unit tests

```powershell
cargo test
```

47 tests cover port-name sanitising, VID/PID and serial extraction, alias
resolution, template tokenising and expansion, toast XML, activation parsing,
menu planning, icon rendering and real process launching.

### 2. A physical adapter

1. Start the application.
2. Plug in a USB-to-UART adapter (CP210x, CH340, FTDI, an ESP32/Arduino board,
   or a Bluetooth SPP device).
3. Expect: a toast naming the port, and the port at the top of the tray menu.
4. Unplug it. Expect a removal toast; the port disappears from the menu, and any
   label moves to *Remembered labels*.

### 3. Virtual ports (no hardware)

Any virtual serial port driver produces the same device-interface events:

- **com0com** creates a pair (`COM10`/`COM11`) that both look like real ports.
  Install it, then *disable* and *enable* one of the pair in Device Manager
  (*Ports (COM & LPT) → right-click → Disable device*), or remove and rescan the
  device. Each enable/disable produces an arrival/removal event.
- A Bluetooth serial device works too: pairing creates a COM port, unpairing or
  disconnecting removes it.
- Already-open ports are also visible from PowerShell:
  `[System.IO.Ports.SerialPort]::GetPortNames()`.

> Disabling a device in Device Manager requires administrator rights; if you are
> not elevated the toggles are greyed out.

### 4. Notifications end to end

```powershell
.\target\release\winserialnotifier.exe --test-toast
```

A toast should appear within a second. If it does not, check *Settings → System →
Notifications* for the WinSerialNotifier entry (turn it on) and look at the log:
`%APPDATA%\WinSerialNotifier\winserialnotifier.log`.

### 5. Toast click

After the test toast appears, click it. The launcher marked *default for
notifications* starts with the port substituted. You can also exercise the same
path without a toast:

```powershell
Start-Process "winserialnotifier://open?port=COM11"
```

### 6. Single instance and lifecycle

```powershell
.\winserialnotifier.exe        # first instance: tray icon appears
.\winserialnotifier.exe        # second: exits at once and opens the settings window
```

Close the settings window with the X — the process stays alive and only the tray
icon remains, then re-open it from the tray menu.

---

## Troubleshooting

| Symptom | What to check |
|---|---|
| No tray icon | Windows 11 hides new icons: click the `^` chevron near the clock and drag the icon out. If Explorer was restarted, the app re-adds it automatically. Check the log for `Shell_NotifyIconW` errors. |
| No toasts, tray works | *Settings → System → Notifications → WinSerialNotifier* must be enabled, and *Do not disturb* must be off. The log says `toasts unavailable: …` when Windows reports it. `--test-toast` isolates the problem. |
| Toast appears but no sound | Sound is a per-notification setting; enable *Play the notification sound* and check the Windows notification sound scheme. |
| Device not detected | Confirm it appears in Device Manager under *Ports (COM & LPT)*. Some CH340 clones need a driver. `--diagnose` lists exactly the ports SetupAPI reports. |
| Wrong/odd port name | Run `--diagnose`; the report shows the raw and sanitised names. Legacy drivers occasionally need a reinstall. |
| Launcher does nothing | The tray shows the failing executable name. Use *Test* in the launchers tab; the log records the full command line it attempted. |
| Second instance does not open settings | Make sure the first instance is running as the same user (the mutex and window are per session). |
| Tray icon does not react to clicks | A notification-area icon left by a process that was killed stays behind as a "ghost" and swallows clicks. Hover each icon: a live one shows the tooltip with its port count, a ghost shows nothing and disappears. Restarting Explorer clears all of them; this application re-adds its own icon. Exit cleanly (`--quit` or tray → Exit) to avoid creating ghosts. |
| Terminal window opens and closes immediately | Fixed in 0.1.0: the child's standard handles must not be nulled, otherwise `pwsh -NoExit` runs non-interactively. |
| Nothing works after a profile change | Delete `%APPDATA%\WinSerialNotifier\config.toml`; defaults are regenerated. |

Logs: `%APPDATA%\WinSerialNotifier\winserialnotifier.log`.

---

## Limitations

- **Per-user, per-session.** Toasts, the tray icon and the Run entry are all
  user-scoped. Running elevated is not recommended: User Interface Privilege
  Isolation blocks cross-integrity messages, and while this build explicitly
  allows the four messages it needs (tray callback, open-settings, wake, copy-data
  via `ChangeWindowMessageFilterEx`), a second launch also cannot open the running
  instance's settings while that instance is elevated. Nothing here needs
  administrator rights.
- **Toast click on a cold start.** If the agent is not running, the URI handler
  starts it and the link is handled immediately — but the window is only opened
  for `settings` links, and a port that is not connected cannot be launched.
- **Attach order before start-up** is unknown, so ports already present at start
  are ordered by port number rather than by attach time.
- **Unsigned binary.** Windows SmartScreen may warn the first time you run a
  locally built executable; that is expected for unsigned builds. Signing it
  with a code-signing certificate removes the warning and is recommended before
  distributing it to other people.

---

## Licence

Dual licensed under either of

- MIT Licence ([LICENSE-MIT](LICENSE-MIT))
- Apache Licence 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option. Unless you explicitly state otherwise, any contribution
intentionally submitted for inclusion in this project shall be dual licensed as
above, without any additional terms or conditions.

Windows, Windows Terminal and PuTTY are trademarks of their respective owners;
this project is not affiliated with or endorsed by them.