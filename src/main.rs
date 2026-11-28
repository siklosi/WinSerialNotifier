//! WinSerialNotifier — a modern serial port notifier for Windows 11.
//!
//! The process has three long-lived threads of its own:
//!
//! * **main** — owns the hidden tray window and its message loop. It is the only
//!   writer of [`AppState`] and it applies every command coming from the menu,
//!   the device monitor or the settings window.
//! * **wns-device-monitor** — owns a message-only window registered for
//!   `GUID_DEVINTERFACE_COMPORT` and reports hot-plug events.
//! * **wns-toast-worker** — owns a COM apartment and the WinRT `ToastNotifier`,
//!   and turns port events into native Windows toasts. Toasts activate through
//!   the registered `winserialnotifier://` URI handler, so a click re-enters the
//!   application as a link rather than through COM.
//!
//! A fourth thread (`wns-gui`) exists only after the user opens the settings
//! window.
//!
//! There is no polling: every thread blocks on a Windows message queue or a
//! channel.

#![cfg_attr(not(test), windows_subsystem = "windows")]
#![deny(unsafe_op_in_unsafe_fn)]

mod config;
mod device_monitor;
mod icon_art;
mod launcher;
mod menu;
mod notifications;
mod tray;
mod ui;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crossbeam_channel::{unbounded, Receiver, Sender};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MessageBoxW, PostMessageW, TranslateMessage, MB_ICONERROR,
    MB_OK, MSG,
};

use config::{
    log_error, log_info, log_warn, AppConfig, General, Launcher, PortAlias, APP_NAME, APP_ID,
    APP_VERSION,
};
use device_monitor::{ComPortInfo, ComMonitor, DeviceEvent};
use launcher::PortContext;
use notifications::{Activation, ToastRequest, ToastService, ToastStatus};
use tray::{LauncherEntry, PortEntry, Tray, TrayAction, TrayModel, WM_APP_COMMANDS, WM_APP_DEVICE_EVENTS};
use ui::UiBridge;

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

pub struct AppState {
    pub config: AppConfig,
    /// Currently connected ports, most recently attached first.
    pub ports: Vec<ComPortInfo>,
    /// Bumped on every change, so the settings window knows to refresh drafts.
    pub revision: u64,
    pub toast: ToastStatus,
    pub startup_enabled: bool,
    pub last_error: Option<String>,
}

pub type Shared = Arc<RwLock<AppState>>;

/// A cheap, thread-safe way to wake the main thread.
#[derive(Clone)]
pub struct Waker {
    hwnd: isize,
    message: u32,
}

impl Waker {
    fn new(hwnd: HWND, message: u32) -> Self {
        Self {
            hwnd: hwnd.0 as isize,
            message,
        }
    }

    pub fn wake(&self) {
        if self.hwnd == 0 {
            return;
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut core::ffi::c_void)),
                self.message,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Commands from the settings window (and internally generated ones).
#[derive(Debug, Clone)]
pub enum CoreCmd {
    SetGeneral(General),
    TogglePause,
    SetStartup(bool),
    UpsertLauncher(Launcher),
    AddLauncher,
    DeleteLauncher(String),
    SetLabel {
        port: String,
        device_key: String,
        com_port: String,
        friendly_name: String,
        vid_pid: String,
        instance_id: String,
        label: String,
        bind: config::AliasBind,
        /// `None` keeps the built-in baud rate; `Some(0)` means "use default".
        baud: Option<u32>,
        /// `None` uses the global notification default.
        launcher_id: Option<String>,
    },
    ClearLabel { device_key: String, com_port: String },
    DeleteAlias(String),
    LaunchNow { port: String, launcher_id: String },
    CopyPort(String),
    OpenConfigFolder,
    OpenLogFile,
    /// Raise a real toast, so the user can check that notifications work.
    TestNotification,
    ReportError(String),
    Shutdown,
}

// ---------------------------------------------------------------------------
// The daemon
// ---------------------------------------------------------------------------

struct App {
    shared: Shared,
    tray: Tray,
    monitor: Option<ComMonitor>,
    toasts: ToastService,
    ui_bridge: Arc<UiBridge>,
    ui_started: bool,
    command_tx: Sender<CoreCmd>,
    command_rx: Receiver<CoreCmd>,
    /// Link waiting to be handled, from the command line or from another
    /// instance, held until the first port scan has completed.
    pending_uri: Option<String>,
    snapshot_seen: bool,
    last_saved_config: String,
    running: bool,
}

impl App {
    fn new(
        shared: Shared,
        tray: Tray,
        toasts: ToastService,
        command_tx: Sender<CoreCmd>,
        command_rx: Receiver<CoreCmd>,
        pending_uri: Option<String>,
    ) -> Self {
        let last_saved_config = shared
            .read()
            .map(|state| toml::to_string_pretty(&state.config).unwrap_or_default())
            .unwrap_or_default();
        Self {
            shared,
            tray,
            monitor: None,
            toasts,
            ui_bridge: Arc::new(UiBridge::default()),
            ui_started: false,
            command_tx,
            command_rx,
            pending_uri,
            snapshot_seen: false,
            last_saved_config,
            running: true,
        }
    }

    fn waker(&self) -> Waker {
        Waker::new(self.tray.hwnd(), WM_APP_COMMANDS)
    }

    fn device_waker(&self) -> Waker {
        Waker::new(self.tray.hwnd(), WM_APP_DEVICE_EVENTS)
    }

    /// Called after every dispatched message: applies everything that queued up.
    fn pump(&mut self) {
        let flags = self.tray.take_flags();

        if flags.open_settings {
            self.open_settings(None);
        }

        if flags.device_events {
            // Collect first: handling an event mutates `self`.
            let mut pending = Vec::new();
            if let Some(monitor) = self.monitor.as_ref() {
                while let Ok(event) = monitor.receiver().try_recv() {
                    pending.push(event);
                }
            }
            for event in pending {
                self.handle_device_event(event);
            }
        }

        if flags.commands {
            while let Ok(command) = self.command_rx.try_recv() {
                self.handle_command(command);
            }
        }

        // A toast click (or a manual link) arrives as a URI. It is only acted
        // on once the first scan has told us which ports exist.
        if self.snapshot_seen {
            let forwarded = self.tray.take_uri();
            let uri = forwarded.or_else(|| self.pending_uri.take());
            if let Some(uri) = uri {
                self.handle_uri(&uri);
            }
        }

        // The toast worker learns at start-up whether Windows accepts
        // notifications; mirror that into the shared state so the tray and the
        // settings window can show it and the balloon fallback can kick in.
        self.sync_toast_status();

        for action in self.tray.take_actions() {
            self.handle_action(action);
        }

        // Opening the menu reconciles the port set first. Device notifications
        // are the primary path, but a menu that lists a port which is no longer
        // there is worse than a slightly later toast, so the menu never trusts
        // the cached list.
        if flags.menu {
            loop {
                self.reconcile_now();
                self.refresh_tray();
                self.tray.show_menu();
                // A click delivered while the menu was open is pending again.
                if !self.tray.take_menu_request() {
                    break;
                }
            }
        }
    }

    /// Enumerate the present ports and apply the difference to the state.
    ///
    /// Used when the menu opens, so a missed device notification can never leave
    /// a stale entry on screen. Events that were missed are treated exactly like
    /// freshly reported ones, including their notification.
    fn reconcile_now(&mut self) {
        let present = device_monitor::enumerate_ports();
        let known: Vec<ComPortInfo> = match self.shared.read() {
            Ok(state) => state.ports.clone(),
            Err(poisoned) => poisoned.into_inner().ports.clone(),
        };

        for previous in known.iter() {
            let still_there = present
                .iter()
                .any(|port| port.port.eq_ignore_ascii_case(&previous.port));
            if !still_there {
                log_info(format!(
                    "{} is gone (found by re-scan, no device notification)",
                    previous.port
                ));
                self.handle_device_event(DeviceEvent::Removed(previous.clone()));
            }
        }
        for current in present {
            let already_known = known
                .iter()
                .any(|port| port.port.eq_ignore_ascii_case(&current.port));
            if !already_known {
                log_info(format!(
                    "{} appeared (found by re-scan, no device notification)",
                    current.port
                ));
                self.handle_device_event(DeviceEvent::Arrived(current));
            }
        }
    }

    // -- device events ------------------------------------------------------

    fn handle_device_event(&mut self, event: DeviceEvent) {
        match event {
            DeviceEvent::Snapshot(ports) => {
                self.snapshot_seen = true;
                let count = ports.len();
                let mut state = match self.shared.write() {
                    Ok(state) => state,
                    Err(poisoned) => poisoned.into_inner(),
                };
                state.ports = ports;
                state.revision += 1;
                drop(state);
                log_info(format!("initial scan found {count} serial port(s)"));
            }
            DeviceEvent::Arrived(info) => {
                let already_known = {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let known = state
                        .ports
                        .iter()
                        .any(|port| port.port.eq_ignore_ascii_case(&info.port));
                    state
                        .ports
                        .retain(|port| !port.port.eq_ignore_ascii_case(&info.port));
                    state.ports.insert(0, info.clone());
                    state.revision += 1;
                    known
                };
                log_info(format!(
                    "port arrived: {} ({}) {}",
                    info.port, info.friendly_name, info.vid_pid
                ));
                // The event path and the menu's re-scan can both report the same
                // arrival; only the first one notifies.
                if !already_known {
                    self.notify(&info, true);
                }
            }
            DeviceEvent::Removed(info) => {
                let was_known = {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let known = state
                        .ports
                        .iter()
                        .any(|port| port.port.eq_ignore_ascii_case(&info.port));
                    state
                        .ports
                        .retain(|port| !port.port.eq_ignore_ascii_case(&info.port));
                    state.revision += 1;
                    known
                };
                log_info(format!("port removed: {} ({})", info.port, info.friendly_name));
                if was_known {
                    self.notify(&info, false);
                }
            }
        }
        self.refresh_tray();
    }

    /// Show the toast (or the balloon fallback) for a hot-plug event.
    fn notify(&mut self, info: &ComPortInfo, arrived: bool) {
        let (enabled, general, label, launcher_name, toasts_available) = {
            let state = match self.shared.read() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let general = state.config.general.clone();
            let label = state.config.label_for(&info.device_key, &info.port);
            let launcher_name = state
                .config
                .launcher_for(&info.device_key, &info.port)
                .map(|launcher| launcher.name.clone());
            (
                if arrived {
                    general.notify_connect
                } else {
                    general.notify_disconnect
                },
                general,
                label,
                launcher_name,
                state.toast.available,
            )
        };

        if !enabled || general.paused {
            return;
        }

        let request = ToastRequest {
            arrived,
            port: info.port.clone(),
            label: label.clone(),
            friendly_name: info.friendly_name.clone(),
            vid_pid: info.vid_pid.clone(),
            launcher: launcher_name.clone(),
            play_sound: general.play_sound,
            duration: general.toast_duration,
        };

        if toasts_available {
            self.toasts.show(request);
        } else {
            let title = notifications::toast_title(&request);
            let body = if info.friendly_name.is_empty() {
                info.port.clone()
            } else {
                info.friendly_name.clone()
            };
            self.tray.balloon(&title, &body, general.play_sound);
        }
    }

    // -- commands -----------------------------------------------------------

    fn handle_command(&mut self, command: CoreCmd) {
        match command {
            CoreCmd::SetGeneral(general) => {
                let logging_changed = general.log_enabled != config::logging_enabled();
                config::set_logging(general.log_enabled);
                if logging_changed && general.log_enabled {
                    log_info("logging enabled");
                }
                let paused_changed = {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let changed = state.config.general.paused != general.paused;
                    state.config.general = general;
                    state.revision += 1;
                    changed
                };
                if paused_changed {
                    log_info("notification settings changed");
                }
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::TogglePause => {
                let paused = {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    state.config.general.paused = !state.config.general.paused;
                    state.revision += 1;
                    state.config.general.paused
                };
                log_info(if paused {
                    "notifications paused"
                } else {
                    "notifications resumed"
                });
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::SetStartup(enabled) => match config::set_startup(enabled) {
                Ok(()) => {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    state.startup_enabled = enabled;
                    state.config.general.run_at_startup = enabled;
                    state.revision += 1;
                    drop(state);
                    self.persist();
                }
                Err(message) => {
                    log_error(&message);
                    self.set_error(message);
                }
            },
            CoreCmd::UpsertLauncher(launcher) => {
                {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    match state
                        .config
                        .launchers
                        .iter_mut()
                        .find(|existing| existing.id == launcher.id)
                    {
                        Some(existing) => *existing = launcher,
                        None => state.config.launchers.push(launcher),
                    }
                    state.revision += 1;
                }
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::AddLauncher => {
                let index = {
                    let state = match self.shared.read() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    state.config.launchers.len() + 1
                };
                let launcher = Launcher {
                    name: format!("Launcher {index}"),
                    path: "wt.exe".to_string(),
                    args: "new-tab --title \"{title}\" pwsh -NoExit".to_string(),
                    ..Default::default()
                };
                {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    state.config.launchers.push(launcher);
                    state.revision += 1;
                }
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::DeleteLauncher(id) => {
                {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    state.config.launchers.retain(|launcher| launcher.id != id);
                    state.revision += 1;
                }
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::SetLabel {
                port,
                device_key,
                com_port,
                friendly_name,
                vid_pid,
                instance_id,
                label,
                bind,
                baud,
                launcher_id,
            } => {
                // A device binding without a device key is meaningless: fall
                // back to the port number instead of losing the label.
                let bind = if bind == config::AliasBind::Device && device_key.trim().is_empty() {
                    config::AliasBind::Port
                } else {
                    bind
                };
                let com_port = device_monitor::normalize_com_port(&com_port);
                let alias = PortAlias {
                    label: label.trim().to_string(),
                    bind,
                    device_key: if bind == config::AliasBind::Device {
                        device_key
                    } else {
                        String::new()
                    },
                    com_port: if bind == config::AliasBind::Port {
                        com_port
                    } else {
                        port.clone()
                    },
                    vid_pid,
                    friendly_name,
                    instance_id,
                    last_seen: config::now_string(),
                    baud: baud.filter(|value| *value > 0),
                    launcher_id: launcher_id.filter(|id| !id.trim().is_empty()),
                };
                {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    state.config.upsert_alias(alias.clone());
                    state.revision += 1;
                }
                log_info(format!(
                    "label for {} set to “{}” ({})",
                    alias.com_port,
                    alias.label,
                    alias.bind.as_str()
                ));
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::ClearLabel {
                device_key,
                com_port,
            } => {
                {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let before = state.config.aliases.len();
                    state.config.aliases.retain(|alias| {
                        !(alias.bind == config::AliasBind::Device
                            && !device_key.is_empty()
                            && alias.device_key == device_key)
                            && !(alias.bind == config::AliasBind::Port
                                && alias.com_port.eq_ignore_ascii_case(&com_port))
                    });
                    if state.config.aliases.len() != before {
                        state.revision += 1;
                    }
                }
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::DeleteAlias(key) => {
                {
                    let mut state = match self.shared.write() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if state.config.remove_alias_key(&key) {
                        state.revision += 1;
                    }
                }
                self.persist();
                self.refresh_tray();
            }
            CoreCmd::LaunchNow {
                port,
                launcher_id,
            } => {
                self.launch(&port, Some(&launcher_id));
            }
            CoreCmd::CopyPort(port) => self.copy_port(&port),
            CoreCmd::OpenConfigFolder => {
                let target = config::data_dir().display().to_string();
                if let Err(message) = launcher::open_with_shell(&target) {
                    log_error(&message);
                    self.set_error(message);
                }
            }
            CoreCmd::OpenLogFile => {
                let path = config::log_path();
                if !path.exists() {
                    let _ = std::fs::write(&path, b"");
                }
                if let Err(message) = launcher::open_with_shell(&path.display().to_string()) {
                    log_error(&message);
                    self.set_error(message);
                }
            }

            CoreCmd::TestNotification => {
                // Uses a connected port when there is one, so the toast shows
                // real data and a real launcher action.
                let request = {
                    let state = match self.shared.read() {
                        Ok(state) => state,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    match state.ports.first() {
                        Some(port) => ToastRequest {
                            arrived: true,
                            port: port.port.clone(),
                            label: state.config.label_for(&port.device_key, &port.port),
                            friendly_name: port.friendly_name.clone(),
                            vid_pid: port.vid_pid.clone(),
                            launcher: state
                                .config
                                .toast_launcher()
                                .map(|launcher| launcher.name.clone()),
                            play_sound: state.config.general.play_sound,
                            duration: state.config.general.toast_duration,
                        },
                        None => ToastRequest {
                            arrived: true,
                            port: "COM42".into(),
                            label: "test notification".into(),
                            friendly_name: "Test device (COM42)".into(),
                            vid_pid: "VID_0000&PID_0000".into(),
                            launcher: None,
                            play_sound: state.config.general.play_sound,
                            duration: state.config.general.toast_duration,
                        },
                    }
                };
                self.toasts.show(request);
            }
            CoreCmd::ReportError(message) => {
                log_warn(&message);
                self.set_error(message);
            }
            CoreCmd::Shutdown => {
                self.running = false;
                tray::quit();
            }
        }
    }

    // -- tray actions -------------------------------------------------------

    fn handle_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::Launch {
                port,
                launcher_id,
            } => self.launch(&port, Some(&launcher_id)),
            TrayAction::CopyPort(port) => self.copy_port(&port),
            TrayAction::Rename(port) => self.open_settings(Some(port)),
            TrayAction::OpenSettings => self.open_settings(None),
            TrayAction::TogglePause => self.handle_command(CoreCmd::TogglePause),
            TrayAction::ToggleStartup => {
                let enabled = !self
                    .shared
                    .read()
                    .map(|state| state.startup_enabled)
                    .unwrap_or(false);
                self.handle_command(CoreCmd::SetStartup(enabled));
            }
            TrayAction::OpenConfigFolder => self.handle_command(CoreCmd::OpenConfigFolder),
            TrayAction::Refresh => {
                self.tray_refresh_theme();
                self.refresh_tray();
            }
            TrayAction::Exit => {
                log_info("exit requested");
                self.running = false;
                tray::quit();
            }
        }
    }

    /// Handle a `winserialnotifier://` link or a toast click.
    fn handle_uri(&mut self, uri: &str) {
        log_info(format!("handling link: {uri}"));
        self.handle_activation(notifications::parse_activation(uri));
    }

    fn handle_activation(&mut self, activation: Activation) {
        match activation.action.as_str() {
            "open" => {
                if activation.port.is_empty() {
                    return;
                }
                self.launch(&activation.port, None);
            }
            "settings" | "" => {
                if !activation.port.is_empty() {
                    self.open_settings(Some(activation.port));
                } else {
                    self.open_settings(None);
                }
            }
            other => log_warn(format!("unknown toast action “{other}”")),
        }
    }

    // -- actions ------------------------------------------------------------

    fn launch(&mut self, port_name: &str, launcher_id: Option<&str>) {
        let (info, label, baud, launcher) = {
            let state = match self.shared.read() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let Some(info) = state
                .ports
                .iter()
                .find(|port| port.port.eq_ignore_ascii_case(port_name))
                .cloned()
            else {
                drop(state);
                let message = format!("{port_name} is not connected any more");
                log_warn(&message);
                self.tray.balloon_warning(APP_NAME, &message);
                return;
            };
            let label = state.config.label_for(&info.device_key, &info.port);
            let baud = state.config.baud_for(&info.device_key, &info.port);
            let launcher = match launcher_id {
                Some(id) => state
                    .config
                    .launchers
                    .iter()
                    .find(|launcher| launcher.id == id)
                    .cloned(),
                // The port's own launcher wins over the global default.
                None => state
                    .config
                    .launcher_for(&info.device_key, &info.port)
                    .cloned(),
            };
            (info, label, baud, launcher)
        };

        let Some(launcher) = launcher else {
            let message = "No launcher configured: open Settings & Launchers to add one.";
            self.tray.balloon_warning(APP_NAME, message);
            self.set_error(message.to_string());
            return;
        };

        let context = PortContext::new(&info, &label, baud);
        if let Err(message) = launcher::launch(&launcher, &context) {
            self.tray
                .balloon_warning(APP_NAME, &format!("{message}\n\nCheck the path in Settings."));
            self.set_error(message);
        }
    }

    fn copy_port(&mut self, port: &str) {
        match launcher::copy_to_clipboard(port) {
            Ok(()) => log_info(format!("copied {port} to the clipboard")),
            Err(message) => {
                log_error(&message);
                self.set_error(message);
            }
        }
    }

    fn open_settings(&mut self, rename: Option<String>) {
        if !self.ui_started {
            ui::spawn_ui_thread(
                Arc::clone(&self.shared),
                Arc::clone(&self.ui_bridge),
                self.command_tx.clone(),
                self.waker(),
            );
            self.ui_started = true;
            log_info("settings window thread started");
        }
        self.ui_bridge.request_show(rename);
    }

    /// Copy the notification service status into the shared state.
    fn sync_toast_status(&mut self) {
        let status = self.toasts.status();
        let changed = {
            let mut state = match self.shared.write() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            if state.toast.available == status.available && state.toast.reason == status.reason {
                false
            } else {
                state.toast = status;
                state.revision += 1;
                true
            }
        };
        if changed {
            self.refresh_tray();
        }
    }

    fn set_error(&mut self, message: String) {
        if let Ok(mut state) = self.shared.write() {
            state.last_error = Some(message);
            state.revision += 1;
        }
    }

    fn tray_refresh_theme(&mut self) {
        self.tray.refresh_theme();
    }

    /// Push the current state into the tray menu model and tooltip.
    fn refresh_tray(&mut self) {
        let state = match self.shared.read() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let ports: Vec<PortEntry> = state
            .ports
            .iter()
            .map(|port| PortEntry {
                port: port.port.clone(),
                label: state.config.label_for(&port.device_key, &port.port),
                friendly_name: port.friendly_name.clone(),
                vid_pid: port.vid_pid.clone(),
            })
            .collect();
        let launchers: Vec<LauncherEntry> = state
            .config
            .launchers
            .iter()
            .filter(|launcher| launcher.is_usable())
            .map(|launcher| LauncherEntry {
                id: launcher.id.clone(),
                name: launcher.name.clone(),
            })
            .collect();
        let model = TrayModel {
            status: if state.config.general.paused {
                Some("Notifications are paused".to_string())
            } else if !state.toast.available {
                Some(format!("Toasts unavailable: {}", state.toast.reason))
            } else {
                None
            },
            ports: ports.clone(),
            launchers,
            paused: state.config.general.paused,
            run_at_startup: state.startup_enabled,
        };
        drop(state);

        let tooltip = if ports.is_empty() {
            format!("{APP_NAME} — no serial ports")
        } else {
            let list = ports
                .iter()
                .take(3)
                .map(|port| port.port.clone())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{APP_NAME} — {} port(s): {list}",
                ports.len()
            )
        };
        self.tray.set_model(model);
        self.tray.set_tooltip(&tooltip);
    }

    /// Save the configuration if it actually changed.
    fn persist(&mut self) {
        let (text, config) = {
            let state = match self.shared.read() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            (
                toml::to_string_pretty(&state.config).unwrap_or_default(),
                state.config.clone(),
            )
        };
        if text == self.last_saved_config {
            return;
        }
        match config.save() {
            Ok(()) => {
                self.last_saved_config = text;
                log_info("configuration saved");
            }
            Err(err) => log_error(format!("cannot save the configuration: {err}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let toast_activation = args
        .iter()
        .any(|arg| arg.eq_ignore_ascii_case(notifications::TOAST_ACTIVATION_ARG)
            || arg.eq_ignore_ascii_case("-Embedding"));

    if args.iter().any(|arg| arg == "--diagnose") {
        run_diagnostics();
        return;
    }
    if args.iter().any(|arg| arg == "--clear-toasts") {
        // A CLI invocation has no COM apartment yet; WinRT needs one.
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            );
        }
        let result = notifications::clear_notification_center();
        unsafe { windows::Win32::System::Com::CoUninitialize() };
        match result {
            Ok(removed) => println!("removed {removed} notification(s) from the Notification Center"),
            Err(message) => println!("{message}"),
        }
        return;
    }
    if args.iter().any(|arg| arg == "--quit") {
        let stopped = tray::quit_existing();
        log_info(if stopped {
            "--quit: asked the running instance to exit"
        } else {
            "--quit: no instance was running"
        });
        println!(
            "{}",
            if stopped {
                "asked the running instance to exit"
            } else {
                "no instance was running"
            }
        );
        return;
    }
    if args.iter().any(|arg| arg == "--ui-selftest") {
        run_ui_selftest();
        return;
    }
    if args.iter().any(|arg| arg == "--test-toast") {
        run_toast_selftest();
        return;
    }

    enable_dpi_awareness();

    let config = AppConfig::load();
    config::set_logging(config.general.log_enabled);

    log_info(format!(
        "{APP_NAME} {APP_VERSION} starting (pid {})",
        std::process::id()
    ));
    let integrity = integrity_level();
    log_info(format!("process integrity: {integrity}"));
    if integrity.contains("elevated") {
        log_warn(
            "running elevated: Windows blocks some cross-integrity messages, so a toast click or \
             a second launch started without elevation may not reach this instance. Running \
             unelevated is recommended.",
        );
    }

    // The lock must live for the whole process: dropping it would release the
    // mutex and let the next launch become a second daemon.
    let Some(_instance_lock) = acquire_single_instance() else {
        let uri = args
            .iter()
            .find(|arg| notifications::is_activation_uri(arg))
            .cloned();
        match uri {
            Some(uri) => {
                log_info(format!("another instance is running; forwarding {uri}"));
                if !tray::forward_uri(&uri) {
                    // Windows refuses cross-integrity messages, which happens
                    // when the tray agent runs elevated and the link comes from
                    // a non-elevated process (Explorer, a toast click). Serving
                    // the link here is better than dropping the click.
                    let activation = notifications::parse_activation(&uri);
                    if activation.action == "open" && !activation.port.is_empty() {
                        log_warn(
                            "the running instance did not accept the link; starting the \
                             launcher from this process instead",
                        );
                        launch_for_port(&activation.port);
                    } else {
                        log_warn("the running instance did not accept the link");
                    }
                }
            }
            None => {
                log_info("another instance is already running; asking it to open its settings");
                tray::signal_existing_instance();
            }
        }
        return;
    };

    // The AppUserModelID + activator registration must exist before the first
    // toast is raised.
    if let Err(message) = notifications::register_toast_identity() {
        log_error(&message);
    }
    notifications::set_process_app_id();

    let startup_enabled = config::startup_enabled();
    log_info(format!(
        "startup entry present: {startup_enabled}, launcher(s): {}, label(s): {}",
        config.launchers.len(),
        config.aliases.len()
    ));

    let tray = match Tray::create() {
        Ok(tray) => tray,
        Err(message) => {
            fatal(&message);
            return;
        }
    };

    // A link on our own command line (URI handler start-up) is handled once the
    // first port scan has run.
    let pending_uri = args
        .iter()
        .find(|arg| notifications::is_activation_uri(arg))
        .cloned();

    let (command_tx, command_rx) = unbounded();

    let shared: Shared = Arc::new(RwLock::new(AppState {
        config,
        ports: Vec::new(),
        revision: 1,
        toast: ToastStatus::default(),
        startup_enabled,
        last_error: None,
    }));

    let toasts = ToastService::start();

    let mut app = App::new(
        Arc::clone(&shared),
        tray,
        toasts,
        command_tx,
        command_rx,
        pending_uri,
    );

    if toast_activation {
        log_info("launched by the notification platform; the tray agent takes over");
    }

    // The device monitor needs the tray window to already exist: it posts its
    // wake-up messages there.
    app.monitor = Some(ComMonitor::start(
        app.tray.hwnd(),
        WM_APP_DEVICE_EVENTS,
    ));
    app.device_waker().wake();
    app.refresh_tray();

    run_message_loop(&mut app);

    log_info("shutting down");
    // Remove the icon and write the configuration first: those are the two
    // visible effects the user can notice, and they must survive even if a
    // helper thread refuses to stop.
    app.tray.remove();
    app.persist();
    log_info("shutdown: tray icon removed, configuration saved");
    if let Some(mut monitor) = app.monitor.take() {
        monitor.stop();
    }
    app.toasts.stop();
    log_info("bye");
    // A tray agent must never linger: if a worker thread is still parked in
    // COM or a shell call, end the process anyway.
    std::process::exit(0);
}

/// Start the default launcher for a port from a short-lived process.
///
/// Used when a link could not be delivered to the running instance, which is the
/// normal outcome when that instance is elevated and the click arrives from a
/// non-elevated process.
fn launch_for_port(port_name: &str) {
    let config = AppConfig::load();
    let Some(info) = device_monitor::enumerate_ports()
        .into_iter()
        .find(|port| port.port.eq_ignore_ascii_case(port_name))
    else {
        log_error(format!("{port_name} is not connected"));
        return;
    };
    let Some(launcher) = config
        .launcher_for(&info.device_key, &info.port)
        .cloned()
    else {
        log_error("no launcher configured for the default notification action");
        return;
    };
    let label = config.label_for(&info.device_key, &info.port);
    let baud = config.baud_for(&info.device_key, &info.port);
    let context = PortContext::new(&info, &label, baud);
    match launcher::launch(&launcher, &context) {
        Ok(pid) => log_info(format!("started pid {pid} for {port_name}")),
        Err(message) => log_error(message),
    }
}

/// Drain the Win32 queue, letting the application react after every message.
fn run_message_loop(app: &mut App) {
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        app.pump();
        if !app.running {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Process-wide setup
// ---------------------------------------------------------------------------

fn enable_dpi_awareness() {
    // Per-monitor v2 keeps the tray menu text crisp on mixed-DPI setups; egui
    // picks up the same information for the settings window.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// A process-wide named mutex, held for the lifetime of the process.
struct InstanceLock {
    handle: isize,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if self.handle != 0 {
            let _ = unsafe {
                windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(
                    self.handle as *mut core::ffi::c_void,
                ))
            };
        }
    }
}

fn acquire_single_instance() -> Option<InstanceLock> {
    // `Global\` is what the specification calls for; a plain named mutex is the
    // fallback if the namespace is unavailable (restricted session).
    for name in [
        r"Global\WinSerialNotifierSingleInstance",
        r"Local\WinSerialNotifierSingleInstance",
    ] {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        match unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) } {
            Ok(handle) => {
                let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
                if already {
                    let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
                    return None;
                }
                return Some(InstanceLock {
                    handle: handle.0 as isize,
                });
            }
            Err(err) => {
                // ERROR_ACCESS_DENIED means the mutex exists but belongs to an
                // instance with a higher integrity level (started "as
                // administrator"). That is still another instance: starting a
                // second daemon would duplicate the tray icon and fight over the
                // configuration file.
                let code = unsafe { GetLastError() }.0;
                if code == 5 {
                    log_warn(format!(
                        "the instance mutex {name} exists but is not accessible (access denied): \
                         another instance is running with higher privileges"
                    ));
                    return None;
                }
                log_warn(format!("cannot create the instance mutex {name}: {err}"));
            }
        }
    }
    // If even the mutex cannot be created, run anyway rather than not at all.
    log_warn("single instance enforcement unavailable");
    Some(InstanceLock { handle: 0 })
}

fn fatal(message: &str) {
    log_error(message);
    let text: Vec<u16> = format!("{APP_NAME} cannot start.\n\n{message}\n\nA log file is at:\n{}", config::log_path().display())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let title: Vec<u16> = APP_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// `WinSerialNotifier.exe --diagnose` writes a support report next to the
/// configuration and prints it when a console is attached.
fn run_diagnostics() {
    let mut report = String::new();
    report.push_str(&format!("{APP_NAME} {APP_VERSION} diagnostics\n"));
    report.push_str(&format!("time: {}\n", config::now_string()));
    report.push_str(&format!("exe:  {}\n", config::exe_path().display()));
    report.push_str(&format!("appid: {APP_ID}\n"));
    report.push_str(&format!("config: {}\n", config::config_path().display()));
    report.push_str(&format!("log: {}\n\n", config::log_path().display()));

    report.push_str(&format!("integrity: {}\n", integrity_level()));

    let ports = device_monitor::enumerate_ports();
    report.push_str(&format!("serial ports ({}):\n", ports.len()));
    for port in &ports {
        report.push_str(&format!(
            "  {:<7} num={:<3} vid_pid={:<20} device_key={}\n            friendly: {}\n            instance: {}\n            hwid:     {}\n",
            port.port, port.port_num, port.vid_pid, port.device_key, port.friendly_name,
            port.instance_id, port.hardware_id
        ));
    }
    if ports.is_empty() {
        report.push_str("  (none)\n");
    }

    report.push_str(&format!(
        "\nwindows theme: {}\nstartup entry: {}\n",
        if tray::system_uses_light_theme() {
            "light"
        } else {
            "dark"
        },
        config::startup_enabled()
    ));

    let config_text = std::fs::read_to_string(config::config_path()).unwrap_or_default();
    report.push_str(&format!(
        "\nconfiguration ({} bytes):\n{}",
        config_text.len(),
        config_text
    ));

    let path: PathBuf = config::data_dir().join("diagnostics.txt");
    match std::fs::write(&path, &report) {
        Ok(()) => println!("report written to {}", path.display()),
        Err(err) => eprintln!("cannot write {}: {err}", path.display()),
    }
    println!("{report}");
}

/// Integrity level of the current process, e.g. `medium`. A low-integrity
/// process cannot write the registry, the profile or the notification area,
/// which explains otherwise mysterious "access denied" errors.
fn integrity_level() -> String {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{
        GetTokenInformation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return "unknown".to_string();
        }
        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut size);
        let mut buffer = vec![0u8; size.max(64) as usize];
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
            buffer.len() as u32,
            &mut size,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(token);
        if !ok {
            return "unknown".to_string();
        }
        let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid.0 as *const windows::Win32::Security::SID;
        if sid.is_null() {
            return "unknown".to_string();
        }
        // The RID of the last sub-authority is the integrity level.
        let count = (*sid).SubAuthorityCount as usize;
        if count == 0 {
            return "unknown".to_string();
        }
        let rid = *(*sid).SubAuthority.as_ptr().add(count - 1);
        match rid {
            0x0000 => "untrusted".to_string(),
            0x1000 => "low".to_string(),
            0x2000 => "medium".to_string(),
            0x2100 => "medium-plus".to_string(),
            0x3000 => "high (elevated)".to_string(),
            0x4000 => "system".to_string(),
            other => format!("unknown (0x{other:x})"),
        }
    }
}

/// `--test-toast` raises one real notification and exits. Useful to check the
/// whole WinRT path on a machine where the tray is not obviously working.
fn run_toast_selftest() {
    log_info("toast selftest: starting");
    if let Err(message) = notifications::register_toast_identity() {
        log_error(&message);
        eprintln!("{message}");
    }
    notifications::set_process_app_id();
    let mut toasts = ToastService::start();

    let port = device_monitor::enumerate_ports().into_iter().next();
    let request = match &port {
        Some(port) => ToastRequest {
            arrived: true,
            port: port.port.clone(),
            label: "test".into(),
            friendly_name: port.friendly_name.clone(),
            vid_pid: port.vid_pid.clone(),
            launcher: Some("Settings › Program Launchers".into()),
            play_sound: true,
            duration: config::ToastDuration::Short,
        },
        None => ToastRequest {
            arrived: true,
            port: "COM42".into(),
            label: "test".into(),
            friendly_name: "Test device (COM42)".into(),
            vid_pid: "VID_0000&PID_0000".into(),
            launcher: None,
            play_sound: true,
            duration: config::ToastDuration::Short,
        },
    };
    let title = notifications::toast_title(&request);
    toasts.show(request);
    std::thread::sleep(Duration::from_millis(1200));
    let status = toasts.status();
    println!(
        "test notification sent: “{title}” (notifications available: {}, {})",
        status.available, status.reason
    );
    toasts.stop();
}

/// `--ui-selftest` proves the settings window can be created off the main
/// thread. Used by the build verification, harmless otherwise.
fn run_ui_selftest() {
    enable_dpi_awareness();
    log_info("ui selftest: starting");

    let shared: Shared = Arc::new(RwLock::new(AppState {
        config: AppConfig::default(),
        ports: device_monitor::enumerate_ports(),
        revision: 1,
        toast: ToastStatus::default(),
        startup_enabled: false,
        last_error: None,
    }));

    let (tx, _rx) = unbounded();
    let bridge = Arc::new(UiBridge::default());
    let waker = Waker {
        hwnd: 0,
        message: 0,
    };
    ui::spawn_ui_thread(Arc::clone(&shared), Arc::clone(&bridge), tx, waker);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if bridge.has_context() {
            log_info("ui selftest: eframe context created off the main thread");
            println!("ui selftest: OK");
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    log_error("ui selftest: the eframe context never appeared");
    println!("ui selftest: FAILED");
    std::process::exit(1);
}

