//! Configuration, application paths, logging and the small registry helpers the
//! rest of the program needs.
//!
//! The configuration file lives in `%APPDATA%\WinSerialNotifier\config.toml` and
//! is human readable and hand-editable (`serde` + `toml`). It is written
//! atomically (temp file + rename) so a crash mid-write can never leave a
//! half-parsed file behind.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{SYSTEMTIME, WIN32_ERROR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::SystemInformation::GetLocalTime;

/// Name shown in toasts, menus and the log.
pub const APP_NAME: &str = "WinSerialNotifier";
/// AppUserModelID used for toast notifications (registered per user at start-up).
pub const APP_ID: &str = "SiklosiSoftware.WinSerialNotifier";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const CONFIG_HEADER: &str = "\
# WinSerialNotifier configuration ------------------------------------------------
# This file is re-written by the application; edits made while it runs may be
# overwritten. Everything here is optional: missing keys fall back to defaults.
#
# Template variables available in launcher arguments:
#   {port}          COM11
#   {port_num}      11
#   {label}         custom label for the port (empty if not set)
#   {title}         label and port together, or just the port when unlabelled
#   {friendly_name} Device Manager friendly name
#   {vid_pid}       VID_10C4&PID_EA60 (empty when unknown)
#   {device_key}    stable identifier of the physical adapter
# Arguments are split on whitespace honouring double quotes, and every variable
# is substituted as exactly one argument, so paths and names with spaces are safe.
";

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// `%APPDATA%\WinSerialNotifier`, falling back to the executable's directory
/// when the profile is unavailable.
pub fn data_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())))
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = base.join(APP_NAME);
        if let Err(err) = fs::create_dir_all(&dir) {
            // Nothing is created here either: logging falls back to a no-op and
            // the configuration stays in memory. A tray agent must still start.
            eprintln!("WinSerialNotifier: cannot create {}: {err}", dir.display());
        }
        dir
    })
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

pub fn log_path() -> PathBuf {
    data_dir().join("winserialnotifier.log")
}

pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("winserialnotifier.exe"))
}

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

/// Whether the log file is written at all. Off by default for new installs;
/// the settings window and `config.toml` control it.
static LOGGING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_logging(enabled: bool) {
    LOGGING.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub fn logging_enabled() -> bool {
    LOGGING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Append one line to `%APPDATA%\WinSerialNotifier\winserialnotifier.log`.
///
/// The log rotates once past 1 MiB (`winserialnotifier.1.log`) so a long-running
/// tray application can never grow it without bound. Logging never panics and
/// never fails loudly: a broken log file must not take the daemon down.
pub fn log(level: &str, message: impl AsRef<str>) {
    if !logging_enabled() {
        return;
    }
    let stamp = now_string();
    let line = format!("{stamp} [{level:<5}] {}\r\n", message.as_ref());

    // Diagnostics during development, invisible in release GUI runs.
    #[cfg(debug_assertions)]
    eprint!("{line}");

    let path = log_path();
    let _ = rotate_log(&path);
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn rotate_log(path: &Path) -> std::io::Result<()> {
    const LIMIT: u64 = 1024 * 1024;
    match fs::metadata(path) {
        Ok(meta) if meta.len() > LIMIT => {
            let rotated = path.with_file_name("winserialnotifier.1.log");
            let _ = fs::remove_file(&rotated);
            fs::rename(path, rotated)
        }
        _ => Ok(()),
    }
}

pub fn log_info(message: impl AsRef<str>) {
    log("INFO", message);
}

pub fn log_warn(message: impl AsRef<str>) {
    log("WARN", message);
}

pub fn log_error(message: impl AsRef<str>) {
    log("ERROR", message);
}

/// `YYYY-MM-DD HH:MM:SS` in the local time zone.
pub fn now_string() -> String {
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Configuration model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Schema version, bumped when a migration is needed.
    pub version: u32,
    pub general: General,
    pub launchers: Vec<Launcher>,
    pub aliases: Vec<PortAlias>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 4,
            general: General::default(),
            launchers: default_launchers(),
            aliases: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    /// Toast notification when a port appears.
    pub notify_connect: bool,
    /// Toast notification when a port disappears.
    pub notify_disconnect: bool,
    /// Play the Windows notification sound with toasts.
    pub play_sound: bool,
    /// Master mute, toggled from the tray or the settings window.
    pub paused: bool,
    /// Mirror of the `Run` registry value (the registry is the source of truth).
    pub run_at_startup: bool,
    /// How long the banner stays on screen. Windows only offers two lengths.
    pub toast_duration: ToastDuration,
    /// Write `winserialnotifier.log`. Off for new installs.
    pub log_enabled: bool,
}

/// Windows supports exactly two toast banner durations; anything else has to be
/// done by dismissing the notification, which is not worth the flicker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToastDuration {
    /// Roughly 7 seconds (the Windows default).
    #[default]
    Short,
    /// About 15 seconds: Windows has no native length for this, so the toast is
    /// shown with the long duration and dismissed early.
    Medium,
    /// Roughly 25 seconds.
    Long,
}

impl ToastDuration {
    /// How long the banner should stay when Windows offers no matching length.
    pub fn dismiss_after(self) -> Option<std::time::Duration> {
        match self {
            ToastDuration::Short | ToastDuration::Long => None,
            ToastDuration::Medium => Some(std::time::Duration::from_secs(15)),
        }
    }
}

impl ToastDuration {
    pub fn label(self) -> &'static str {
        match self {
            ToastDuration::Short => "Short (about 7 seconds)",
            ToastDuration::Medium => "Medium (about 15 seconds)",
            ToastDuration::Long => "Long (about 25 seconds)",
        }
    }

    /// Value of the toasts' `duration` attribute, or `None` for the default.
    pub fn xml_attribute(self) -> Option<&'static str> {
        match self {
            ToastDuration::Short => None,
            // 15 s is expressed as "long" plus an early dismissal.
            ToastDuration::Medium | ToastDuration::Long => Some("long"),
        }
    }
}

impl Default for General {
    fn default() -> Self {
        Self {
            notify_connect: true,
            notify_disconnect: true,
            play_sound: true,
            paused: false,
            run_at_startup: false,
            toast_duration: ToastDuration::Short,
            log_enabled: false,
        }
    }
}

/// An external program that can be started for a port.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Launcher {
    /// Stable identifier, never shown to the user.
    pub id: String,
    pub name: String,
    /// Executable path or a bare command resolvable through `PATH`.
    pub path: String,
    /// Argument template, see the header comment in `config.toml`.
    pub args: String,
    /// Working directory (empty means "inherit").
    pub workdir: String,
    /// Started when the user clicks the "connected" toast.
    pub default_on_toast: bool,
    pub enabled: bool,
}

impl Default for Launcher {
    fn default() -> Self {
        Self {
            id: new_launcher_id(),
            name: "New launcher".to_string(),
            path: String::new(),
            args: "{port}".to_string(),
            workdir: String::new(),
            default_on_toast: false,
            enabled: true,
        }
    }
}

impl Launcher {
    /// A launcher that is usable: enabled, non-empty name and executable.
    pub fn is_usable(&self) -> bool {
        self.enabled && !self.path.trim().is_empty()
    }
}

fn new_launcher_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    format!("l{}-{}", now_millis(), SEQ.fetch_add(1, Ordering::Relaxed))
}

/// What a saved label is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AliasBind {
    /// Bound to the physical adapter (USB VID/PID + serial number) so the label
    /// survives Windows re-assigning the COM number.
    #[default]
    Device,
    /// Bound to the COM port number itself (for virtual or anonymous devices).
    Port,
}

impl AliasBind {
    pub fn as_str(self) -> &'static str {
        match self {
            AliasBind::Device => "device",
            AliasBind::Port => "port",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            AliasBind::Device => "This physical device (survives COM reassignment)",
            AliasBind::Port => "This COM port number (follows the port)",
        }
    }
}

/// A user-supplied name for a port, persisted in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PortAlias {
    pub label: String,
    pub bind: AliasBind,
    /// Stable device identity when `bind == Device`.
    pub device_key: String,
    /// Port name (e.g. `COM11`) when `bind == Port`.
    pub com_port: String,
    /// Last known VID/PID, friendly name and instance id, for the settings table
    /// and to recognise a device that is currently unplugged.
    pub vid_pid: String,
    pub friendly_name: String,
    pub instance_id: String,
    pub last_seen: String,
    /// Baud rate this device or port should be opened with. `None` uses the
    /// built-in default (115 200).
    #[serde(default)]
    pub baud: Option<u32>,
    /// Launcher to use for this device or port, overriding the global
    /// "default on notification click" choice.
    #[serde(default)]
    pub launcher_id: Option<String>,
}

impl Default for PortAlias {
    fn default() -> Self {
        Self {
            label: String::new(),
            bind: AliasBind::Device,
            device_key: String::new(),
            com_port: String::new(),
            vid_pid: String::new(),
            friendly_name: String::new(),
            instance_id: String::new(),
            last_seen: String::new(),
            baud: None,
            launcher_id: None,
        }
    }
}

impl PortAlias {
    /// The key a label is stored under; two aliases with the same key are the
    /// same entry.
    pub fn key(&self) -> String {
        match self.bind {
            AliasBind::Device => format!("device:{}", self.device_key),
            AliasBind::Port => format!("port:{}", self.com_port.to_ascii_uppercase()),
        }
    }
}

impl AppConfig {
    /// Index of the alias that applies to a device, device binding first.
    pub fn find_alias(&self, device_key: &str, com_port: &str) -> Option<usize> {
        if !device_key.is_empty() {
            if let Some(i) = self.aliases.iter().position(|a| {
                a.bind == AliasBind::Device && !a.device_key.is_empty() && a.device_key == device_key
            }) {
                return Some(i);
            }
        }
        self.aliases.iter().position(|a| {
            a.bind == AliasBind::Port && a.com_port.eq_ignore_ascii_case(com_port)
        })
    }

    pub fn alias_for(&self, device_key: &str, com_port: &str) -> Option<&PortAlias> {
        self.find_alias(device_key, com_port).map(|i| &self.aliases[i])
    }

    pub fn label_for(&self, device_key: &str, com_port: &str) -> String {
        self.alias_for(device_key, com_port)
            .map(|a| a.label.trim().to_string())
            .unwrap_or_default()
    }

    /// Insert or replace an alias, keyed by its binding.
    pub fn upsert_alias(&mut self, alias: PortAlias) {
        let key = alias.key();
        if let Some(existing) = self.aliases.iter_mut().find(|a| a.key() == key) {
            *existing = alias;
        } else {
            self.aliases.push(alias);
        }
    }

    /// Remove the alias with this key. Returns true when something was removed.
    pub fn remove_alias_key(&mut self, key: &str) -> bool {
        let before = self.aliases.len();
        self.aliases.retain(|a| a.key() != key);
        before != self.aliases.len()
    }

    /// Baud rate used when a template does not say otherwise.
    pub const DEFAULT_BAUD: u32 = 115_200;

    /// Baud rate configured for this device or port, or the built-in default.
    pub fn baud_for(&self, device_key: &str, com_port: &str) -> u32 {
        self.alias_for(device_key, com_port)
            .and_then(|alias| alias.baud)
            .filter(|baud| *baud > 0)
            .unwrap_or(Self::DEFAULT_BAUD)
    }

    /// Launcher that should open this device: the port's own choice when it has
    /// one, otherwise the global notification default.
    pub fn launcher_for(&self, device_key: &str, com_port: &str) -> Option<&Launcher> {
        if let Some(id) = self
            .alias_for(device_key, com_port)
            .and_then(|alias| alias.launcher_id.as_deref())
        {
            if let Some(launcher) = self
                .launchers
                .iter()
                .find(|launcher| launcher.id == id && launcher.is_usable())
            {
                return Some(launcher);
            }
        }
        self.toast_launcher()
    }

    /// The launcher used for toast clicks: the first enabled one marked as
    /// default, otherwise the first usable one.
    pub fn toast_launcher(&self) -> Option<&Launcher> {
        self.launchers
            .iter()
            .find(|l| l.is_usable() && l.default_on_toast)
            .or_else(|| self.launchers.iter().find(|l| l.is_usable()))
    }

    /// Make `id` the only launcher marked as default-on-toast.
    pub fn set_toast_launcher(&mut self, id: &str) {
        for launcher in &mut self.launchers {
            launcher.default_on_toast = launcher.id == id;
        }
    }
}

/// Windows Terminal treats `;` as *its own* command separator, so any template
/// for `wt.exe` must avoid it; a PowerShell one-liner full of semicolons is
/// split by WT and the tail is handed to CreateProcess as a program name (which
/// is exactly the `0x80070002` error users see). The terminal template therefore
/// uses a single expression, and the full serial snippet lives in the
/// PowerShell launcher, which is spawned directly and parses its own semicolons.
const WT_TEMPLATE: &str = "new-tab --title \"{title}\" pwsh -NoLogo -NoExit";
const POWERSHELL_TEMPLATE: &str = "-NoExit -Command \"$p=[IO.Ports.SerialPort]::new('{port}',{baud}); $p.Open(); Write-Host ('{port} open at {baud} 8N1 - receiving data, close this window to release the port'); while ($true) { if ($p.BytesToRead -gt 0) { Write-Host -NoNewline ([char]$p.ReadChar()) } Start-Sleep -Milliseconds 20 }\"";

fn default_launchers() -> Vec<Launcher> {
    vec![
        Launcher {
            id: "default-powershell".to_string(),
            name: "PowerShell serial session".to_string(),
            path: "pwsh.exe".to_string(),
            args: POWERSHELL_TEMPLATE.to_string(),
            workdir: String::new(),
            // Spawned directly, so this is the dependable default for a toast
            // click; Windows Terminal is offered as an alternative.
            default_on_toast: true,
            enabled: true,
        },
        Launcher {
            id: "default-terminal".to_string(),
            name: "Windows Terminal".to_string(),
            path: "wt.exe".to_string(),
            args: WT_TEMPLATE.to_string(),
            workdir: String::new(),
            default_on_toast: false,
            enabled: true,
        },
        Launcher {
            id: "default-putty".to_string(),
            name: "PuTTY (115200)".to_string(),
            path: r"C:\Program Files\PuTTY\putty.exe".to_string(),
            args: "-serial {port} -sercfg 115200,8,n,1,N".to_string(),
            workdir: String::new(),
            default_on_toast: false,
            enabled: true,
        },
    ]
}
// ---------------------------------------------------------------------------
// Load / save
// ---------------------------------------------------------------------------

impl AppConfig {
    /// Load the configuration, creating it with defaults on first run.
    ///
    /// A file that fails to parse is preserved as `config.toml.broken-<timestamp>`
    /// and defaults are used, so a typo can never keep the tray icon from
    /// starting.
    pub fn load() -> Self {
        let path = config_path();
        match fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<AppConfig>(&text) {
                Ok(mut cfg) => {
                    // A migration must reach the file: the running application
                    // compares against the *normalised* configuration, so
                    // without this write the old file would survive indefinitely.
                    let before = toml::to_string_pretty(&cfg).unwrap_or_default();
                    cfg.normalize();
                    let after = toml::to_string_pretty(&cfg).unwrap_or_default();
                    if before != after {
                        match cfg.save() {
                            Ok(()) => log_info(format!(
                                "configuration migrated to schema version {}",
                                cfg.version
                            )),
                            Err(err) => log_error(format!(
                                "cannot write the migrated configuration: {err}"
                            )),
                        }
                    }
                    set_logging(cfg.general.log_enabled);
                    log_info(format!("configuration loaded from {}", path.display()));
                    cfg
                }
                Err(err) => {
                    let backup = path.with_file_name(format!("config.toml.broken-{}", now_millis()));
                    let _ = fs::copy(&path, &backup);
                    log_error(format!(
                        "configuration is not valid TOML ({err}); using defaults, previous file kept at {}",
                        backup.display()
                    ));
                    let cfg = AppConfig::default();
                    let _ = cfg.save();
                    cfg
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                log_info("no configuration found, writing defaults");
                let cfg = AppConfig::default();
                if let Err(err) = cfg.save() {
                    log_error(format!("cannot write default configuration: {err}"));
                }
                cfg
            }
            Err(err) => {
                let cfg = AppConfig::default();
                set_logging(cfg.general.log_enabled);
                log_error(format!("cannot read {}: {err}; using defaults", path.display()));
                cfg
            }
        }
    }

    /// Repair invariants that hand editing can break.
    fn normalize(&mut self) {
        if self.version == 0 {
            self.version = 1;
        }
        if self.version < 2 {
            self.migrate_to_v2();
            self.version = 2;
        }
        if self.version < 3 {
            self.migrate_to_v3();
            self.version = 3;
        }
        if self.version < 4 {
            // The log used to be always on. Turning it off is only a new-install
            // default, so an existing configuration keeps writing it.
            self.general.log_enabled = true;
            self.version = 4;
        }
        // Exactly zero or one launcher may be the toast default.
        let mut seen_default = false;
        for launcher in &mut self.launchers {
            if launcher.id.trim().is_empty() {
                launcher.id = new_launcher_id();
            }
            launcher.label_fixup();
            if launcher.default_on_toast {
                if seen_default {
                    launcher.default_on_toast = false;
                }
                seen_default = true;
            }
        }
        self.aliases.retain(|a| !a.label.trim().is_empty());
        for alias in &mut self.aliases {
            alias.label = alias.label.trim().to_string();
            if alias.bind == AliasBind::Port {
                alias.com_port = alias.com_port.to_ascii_uppercase();
            }
        }
        // Drop duplicate alias keys, last one wins.
        let mut seen: Vec<String> = Vec::new();
        let mut deduped: Vec<PortAlias> = Vec::new();
        for alias in self.aliases.drain(..).rev() {
            let key = alias.key();
            if !seen.contains(&key) {
                seen.push(key);
                deduped.push(alias);
            }
        }
        deduped.reverse();
        self.aliases = deduped;
    }

    /// Version 2 fixes the Windows Terminal templates shipped with version 1.
    ///
    /// They contained PowerShell semicolons, which Windows Terminal consumes as
    /// its own command separators, so clicking a notification opened a terminal
    /// that failed with "The system cannot find the file specified". The
    /// template is rewritten and the toast default moves to the launcher that is
    /// spawned directly.
    fn migrate_to_v2(&mut self) {
        let mut needs_new_default = false;
        for launcher in &mut self.launchers {
            let is_terminal = launcher
                .path
                .trim()
                .trim_matches('"')
                .eq_ignore_ascii_case("wt.exe");
            if is_terminal && launcher.args.contains(';') {
                log_info(format!(
                    "migrating launcher “{}” to a Windows Terminal safe template",
                    launcher.name
                ));
                launcher.args = WT_TEMPLATE.to_string();
                if launcher.default_on_toast {
                    launcher.default_on_toast = false;
                    needs_new_default = true;
                }
            }
        }
        if needs_new_default {
            match self.launchers.iter_mut().find(|launcher| {
                launcher
                    .path
                    .trim()
                    .trim_matches('"')
                    .eq_ignore_ascii_case("pwsh.exe")
            }) {
                Some(powershell) => {
                    powershell.default_on_toast = true;
                    powershell.enabled = true;
                }
                None => {
                    if let Some(first) = self.launchers.first_mut() {
                        first.default_on_toast = true;
                    }
                }
            }
        }
    }

    /// Version 3 replaces the old "open the port and print its name" PowerShell
    /// template with a receive monitor that keeps the session useful, and stops
    /// the Windows Terminal template from grabbing the port at all.
    fn migrate_to_v3(&mut self) {
        for launcher in &mut self.launchers {
            let path = launcher.path.trim().trim_matches('"').to_ascii_lowercase();
            if path == "pwsh.exe" && launcher.args.contains("Write-Host ('{port} open at 115200 8N1')")
            {
                launcher.args = POWERSHELL_TEMPLATE.to_string();
            }
            if path == "wt.exe" && launcher.args.contains("IO.Ports.SerialPort") {
                launcher.args = WT_TEMPLATE.to_string();
            }
        }
    }

    /// Write the configuration atomically.
    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let tmp = path.with_extension("toml.tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(CONFIG_HEADER.as_bytes())?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)
    }
}

impl Launcher {
    /// Give a launcher a sane id and trim fields that should never be padded.
    fn label_fixup(&mut self) {
        self.name = self.name.trim().to_string();
        self.path = self.path.trim().trim_matches('"').to_string();
    }
}

// ---------------------------------------------------------------------------
// Startup with Windows (HKCU\...\Run)
// ---------------------------------------------------------------------------

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "WinSerialNotifier";

/// Whether the `Run` value exists for this user (the registry is authoritative).
pub fn startup_enabled() -> bool {
    registry::read_string(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Create or remove the `Run` entry that starts the tray agent at logon.
pub fn set_startup(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = exe_path();
        let command = format!("\"{}\" --tray", exe.display());
        registry::write_string(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, &command)
            .map_err(|err| format!("cannot write startup entry: {err}"))?;
        log_info(format!("startup entry created: {command}"));
    } else {
        registry::delete_value(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE)
            .map_err(|err| format!("cannot remove startup entry: {err}"))?;
        log_info("startup entry removed");
    }
    Ok(())
}

#[allow(dead_code)]
pub fn startup_command() -> String {
    format!("\"{}\" --tray", exe_path().display())
}

// ---------------------------------------------------------------------------
// Registry helpers
// ---------------------------------------------------------------------------

pub mod registry {
    use super::*;

    /// UTF-16 (NUL terminated) buffer from a Rust string.
    pub fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Convert a Win32 status into an `io::Error` with the system message.
    fn io_err(status: WIN32_ERROR) -> std::io::Error {
        std::io::Error::from_raw_os_error(status.0 as i32)
    }

    /// `HKEY` for a well-known root, opening or creating `subkey`.
    pub fn open_or_create(root: HKEY, subkey: &str) -> std::io::Result<HKEY> {
        let sub = wide(subkey);
        let mut key = HKEY::default();
        let mut disposition = Default::default();
        let status = unsafe {
            RegCreateKeyExW(
                root,
                PCWSTR(sub.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                None,
                &mut key,
                Some(&mut disposition),
            )
        };
        if status.is_ok() {
            Ok(key)
        } else {
            Err(io_err(status))
        }
    }

    pub fn open_read(root: HKEY, subkey: &str) -> std::io::Result<HKEY> {
        let sub = wide(subkey);
        let mut key = HKEY::default();
        let status =
            unsafe { RegOpenKeyExW(root, PCWSTR(sub.as_ptr()), Some(0), KEY_QUERY_VALUE, &mut key) };
        if status.is_ok() {
            Ok(key)
        } else {
            Err(io_err(status))
        }
    }

    /// Read a `REG_SZ` value, sanitising it (see [`clean_string`]).
    pub fn read_string(root: HKEY, subkey: &str, value: &str) -> Option<String> {
        let key = open_read(root, subkey).ok()?;
        let raw = read_string_raw(key, value);
        let _ = unsafe { RegCloseKey(key) };
        raw
    }

    pub fn read_string_hkey(key: HKEY, value: &str) -> Option<String> {
        read_string_raw(key, value)
    }

    fn read_string_raw(key: HKEY, value: &str) -> Option<String> {
        let name = wide(value);
        let mut kind: REG_VALUE_TYPE = REG_SZ;
        let mut size: u32 = 0;
        // First call: how many bytes?
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                None,
                Some(&mut size),
            )
        };
        if status.is_err() || size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buffer = vec![0u8; size as usize + 2];
        let mut size = buffer.len() as u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                Some(buffer.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if status.is_err() {
            return None;
        }        let (pairs, _) = buffer.as_chunks::<2>();
        let units: Vec<u16> = pairs
            .iter()
            .take((size as usize) / 2)
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        Some(clean_string(&units))
    }

    /// Read a `REG_DWORD` value.
    pub fn read_u32(root: HKEY, subkey: &str, value: &str) -> Option<u32> {
        let key = open_read(root, subkey).ok()?;
        let name = wide(value);
        let mut kind: REG_VALUE_TYPE = REG_SZ;
        let mut data = [0u8; 4];
        let mut size = 4u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut size),
            )
        };
        let _ = unsafe { RegCloseKey(key) };
        if status.is_err() || size != 4 {
            return None;
        }        Some(u32::from_le_bytes(data))
    }

    pub fn write_string(root: HKEY, subkey: &str, value: &str, data: &str) -> std::io::Result<()> {
        let key = open_or_create(root, subkey)?;
        let result = write_string_hkey(key, value, data);
        let _ = unsafe { RegCloseKey(key) };
        result
    }

    pub fn write_string_hkey(key: HKEY, value: &str, data: &str) -> std::io::Result<()> {
        let name = wide(value);
        let bytes: Vec<u8> = data
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let status =
            unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), Some(0), REG_SZ, Some(&bytes)) };
        if status.is_ok() {
            Ok(())
        } else {
            Err(io_err(status))
        }
    }

    pub fn write_u32(root: HKEY, subkey: &str, value: &str, data: u32) -> std::io::Result<()> {
        let key = open_or_create(root, subkey)?;
        let name = wide(value);
        let bytes = data.to_le_bytes();
        let status =
            unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), Some(0), REG_DWORD, Some(&bytes)) };
        let _ = unsafe { RegCloseKey(key) };
        if status.is_ok() {
            Ok(())
        } else {
            Err(io_err(status))
        }
    }

    pub fn delete_value(root: HKEY, subkey: &str, value: &str) -> std::io::Result<()> {
        let key = open_or_create(root, subkey)?;
        let name = wide(value);
        let status = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
        let _ = unsafe { RegCloseKey(key) };
        // Deleting a value that is not there is not an error for our callers.
        if status.is_ok() || status.0 == 2 {
            Ok(())
        } else {
            Err(io_err(status))
        }
    }
}

/// Turn a raw UTF-16 registry value into clean, printable ASCII text.
///
/// Some legacy USB-UART drivers (notably older Silicon Labs CP210x builds)
/// return buffers that are not properly NUL terminated, or that keep a tail of
/// garbage after the terminator. Everything after the first NUL is dropped, the
/// rest is reduced to printable ASCII and trimmed, which guarantees that a
/// `PortName` value always comes out as a usable `COMx` string.
pub fn clean_string(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let text: String = units[..end]
        .iter()
        .map(|&u| {
            if (0x20..0x7f).contains(&u) {
                char::from_u32(u as u32).unwrap_or(' ')
            } else if u == 0x09 || u == 0x0a || u == 0x0d {
                ' '
            } else {
                // Latin-1 range keeps accented manufacturer names readable;
                // everything else becomes a question mark rather than a
                // replacement-character soup.
                if (0xa0..=0xff).contains(&u) {
                    char::from_u32(u as u32).unwrap_or('?')
                } else {
                    '?'
                }
            }
        })
        .collect();
    text.trim().trim_matches('\u{feff}').trim().to_string()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_string_stops_at_nul() {
        let units: Vec<u16> = "COM11\0garbage\u{1}\u{2}"
            .encode_utf16()
            .collect();
        assert_eq!(clean_string(&units), "COM11");
    }

    #[test]
    fn clean_string_trims_padding() {
        let units: Vec<u16> = "  COM3  \0".encode_utf16().collect();
        assert_eq!(clean_string(&units), "COM3");
    }

    #[test]
    fn clean_string_without_terminator() {
        let units: Vec<u16> = "COM9".encode_utf16().collect();
        assert_eq!(clean_string(&units), "COM9");
    }

    #[test]
    fn aliases_are_upserted_by_binding() {
        let mut cfg = AppConfig::default();
        let alias = PortAlias {
            label: "Scope".into(),
            bind: AliasBind::Device,
            device_key: "VID_10C4&PID_EA60|SN:0001".into(),
            ..Default::default()
        };
        cfg.upsert_alias(alias.clone());
        cfg.upsert_alias(PortAlias {
            label: "Bench scope".into(),
            ..alias
        });
        assert_eq!(cfg.aliases.len(), 1);
        assert_eq!(cfg.aliases[0].label, "Bench scope");
        assert_eq!(
            cfg.label_for("VID_10C4&PID_EA60|SN:0001", "COM7"),
            "Bench scope"
        );
    }

    #[test]
    fn device_alias_wins_over_port_alias() {
        let mut cfg = AppConfig::default();
        cfg.upsert_alias(PortAlias {
            label: "by port".into(),
            bind: AliasBind::Port,
            com_port: "COM7".into(),
            ..Default::default()
        });
        cfg.upsert_alias(PortAlias {
            label: "by device".into(),
            bind: AliasBind::Device,
            device_key: "dev".into(),
            ..Default::default()
        });
        assert_eq!(cfg.label_for("dev", "COM7"), "by device");
        assert_eq!(cfg.label_for("other", "COM7"), "by port");
    }

    #[test]
    fn windows_terminal_templates_avoid_semicolons() {
        // WT consumes `;` as its own separator; a template containing one is
        // split and the tail is passed to CreateProcess as a program name.
        for launcher in default_launchers() {
            if launcher.path.eq_ignore_ascii_case("wt.exe") {
                assert!(
                    !launcher.args.contains(';'),
                    "wt.exe template must not contain ';': {}",
                    launcher.args
                );
            }
        }
    }

    #[test]
    fn migrates_the_broken_terminal_template() {
        let mut cfg = AppConfig {
            version: 1,
            general: General::default(),
            aliases: Vec::new(),
            launchers: vec![
                Launcher {
                    id: "default-terminal".into(),
                    name: "Windows Terminal".into(),
                    path: "wt.exe".into(),
                    args: r#"new-tab --title "{title}" pwsh -NoExit -Command "$p=1; $p.Open()""#
                        .into(),
                    default_on_toast: true,
                    ..Default::default()
                },
                Launcher {
                    id: "default-powershell".into(),
                    name: "PowerShell".into(),
                    path: "pwsh.exe".into(),
                    args: "-NoExit".into(),
                    default_on_toast: false,
                    ..Default::default()
                },
            ],
        };
        cfg.normalize();

        assert_eq!(cfg.version, 4);
        let terminal = cfg.launchers.iter().find(|l| l.path == "wt.exe").unwrap();
        assert!(!terminal.args.contains(';'), "{}", terminal.args);
        assert!(!terminal.default_on_toast);
        assert!(
            cfg.launchers
                .iter()
                .any(|l| l.path == "pwsh.exe" && l.default_on_toast),
            "the toast default must move to the PowerShell launcher"
        );
    }

    #[test]
    fn per_device_launcher_and_baud_override_the_defaults() {
        let mut cfg = AppConfig::default();
        let scope = cfg.launchers[0].clone();
        cfg.upsert_alias(PortAlias {
            label: "Rig".into(),
            bind: AliasBind::Device,
            device_key: "dev-A".into(),
            baud: Some(57_600),
            launcher_id: Some(scope.id.clone()),
            ..Default::default()
        });
        cfg.upsert_alias(PortAlias {
            label: "Other".into(),
            bind: AliasBind::Device,
            device_key: "dev-B".into(),
            ..Default::default()
        });

        assert_eq!(cfg.baud_for("dev-A", "COM3"), 57_600);
        assert_eq!(cfg.baud_for("dev-B", "COM4"), AppConfig::DEFAULT_BAUD);
        assert_eq!(cfg.baud_for("unknown", "COM5"), AppConfig::DEFAULT_BAUD);
        assert_eq!(
            cfg.launcher_for("dev-A", "COM3").map(|l| l.id.clone()),
            Some(scope.id)
        );
        // A device without its own choice falls back to the notification default.
        assert_eq!(
            cfg.launcher_for("dev-B", "COM4").map(|l| l.id.clone()),
            cfg.toast_launcher().map(|l| l.id.clone())
        );
    }

    #[test]
    fn logging_is_off_for_new_installs_and_kept_for_existing_ones() {
        // A fresh configuration does not write a log.
        assert!(!General::default().log_enabled);
        assert!(!AppConfig::default().general.log_enabled);

        // A configuration from before the change keeps writing it.
        let mut cfg = AppConfig {
            version: 3,
            general: General {
                log_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.normalize();
        assert_eq!(cfg.version, 4);
        assert!(
            cfg.general.log_enabled,
            "an existing install must keep its log"
        );
    }

    #[test]
    fn normalize_keeps_single_toast_default() {
        let mut cfg = AppConfig::default();
        for launcher in &mut cfg.launchers {
            launcher.default_on_toast = true;
        }
        cfg.normalize();
        assert_eq!(
            cfg.launchers.iter().filter(|l| l.default_on_toast).count(),
            1
        );
    }

    #[test]
    fn config_roundtrips_through_toml() {
        let mut cfg = AppConfig::default();
        cfg.aliases.push(PortAlias {
            label: "Rig".into(),
            bind: AliasBind::Port,
            com_port: "COM3".into(),
            ..Default::default()
        });
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.aliases.len(), 1);
        assert_eq!(back.launchers.len(), cfg.launchers.len());
    }
}
