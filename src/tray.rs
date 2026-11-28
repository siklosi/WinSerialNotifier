//! The system tray icon and its context menu, implemented directly on
//! `Shell_NotifyIconW` so the binary stays small and the menu can be rebuilt
//! from live state on every open.
//!
//! The tray owns one hidden top-level window. It is never shown; it exists to
//! receive the tray callback message, to receive `WM_SETTINGCHANGE` (so the icon
//! can follow the Windows light/dark theme) and to be findable by
//! `FindWindowW` when a second instance wants the settings window opened.
//!
//! Menu commands are returned to the caller as [`TrayAction`] values instead of
//! being executed inside the window procedure: the window procedure stays short
//! and never calls back into application state.

#![allow(unsafe_op_in_unsafe_fn)]

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    HBITMAP,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_NOSOUND,
    NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW,
    DestroyMenu, FindWindowW, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId,
    IsWindow, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow,
    SetWindowLongPtrW, SendMessageTimeoutW, TrackPopupMenu,
    ICONINFO, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS, WINDOW_STYLE,
    WNDCLASSW, CREATESTRUCTW, GWLP_USERDATA, HMENU, MSGFLT_ALLOW, SMTO_ABORTIFHUNG, WM_APP,
    WM_CONTEXTMENU, WM_COPYDATA,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE,
};

use crate::config::{log_error, log_info, log_warn, registry, APP_NAME};
use crate::menu::{plan_menu, MenuNode};

const WINDOW_CLASS: &str = "WinSerialNotifier.Host";
/// Class-independent title, used by `FindWindowW` from a second instance.
pub const WINDOW_TITLE: &str = "WinSerialNotifier";

/// Tray callback message (`WM_APP + 1`).
pub const WM_APP_TRAY: u32 = WM_APP + 1;
/// "Device events are pending" wake-up message.
pub const WM_APP_DEVICE_EVENTS: u32 = WM_APP + 2;
/// "Core commands are pending" wake-up message.
pub const WM_APP_COMMANDS: u32 = WM_APP + 3;
/// "A second instance asked for the settings window" message.
pub const WM_APP_SHOW_SETTINGS: u32 = WM_APP + 4;
/// "Exit cleanly" message, used by `--quit` and by an updater.
pub const WM_APP_EXIT: u32 = WM_APP + 5;

const TRAY_ID: u32 = 1;
const COMMAND_BASE: u32 = 100;

// ---------------------------------------------------------------------------
// Model handed to the menu
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct PortEntry {
    pub port: String,
    pub label: String,
    pub friendly_name: String,
    pub vid_pid: String,
}

#[derive(Debug, Clone)]
pub struct LauncherEntry {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct TrayModel {
    pub ports: Vec<PortEntry>,
    pub launchers: Vec<LauncherEntry>,
    pub paused: bool,
    pub run_at_startup: bool,
    /// Extra line shown at the top of the menu (e.g. notifications disabled).
    pub status: Option<String>,
}


/// What the user picked in the tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    Launch { port: String, launcher_id: String },
    CopyPort(String),
    Rename(String),
    OpenSettings,
    TogglePause,
    ToggleStartup,
    OpenConfigFolder,
    Refresh,
    Exit,
}

// ---------------------------------------------------------------------------
// Shared state between the API side and the window procedure
// ---------------------------------------------------------------------------

/// What the window procedure wants the owning thread to do after this message.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WakeFlags {
    /// Device events are queued on the monitor channel.
    pub device_events: bool,
    /// Commands are queued on the command channel.
    pub commands: bool,
    /// A second instance asked for the settings window.
    pub open_settings: bool,
    /// The user clicked the icon and the menu should open.
    pub menu: bool,
}

#[derive(Default)]
struct Flags {
    device_events: bool,
    commands: bool,
    open_settings: bool,
    menu: bool,
}

struct TrayShared {
    model: Mutex<TrayModel>,
    actions: Mutex<Vec<TrayAction>>,
    flags: Mutex<Flags>,
    hwnd: AtomicIsize,
    /// `winserialnotifier://` link forwarded by a freshly started instance.
    pending_uri: Mutex<Option<String>>,
    /// `Shell_NotifyIcon` needs the icon again when Explorer restarts, so the
    /// current handle and tooltip are mirrored here for the window procedure.
    icon: AtomicIsize,
    tooltip: Mutex<String>,
    /// The `TaskbarCreated` message registered by the shell.
    taskbar_created: AtomicU32,
}

impl TrayShared {
    fn push_action(&self, action: TrayAction) {
        if let Ok(mut actions) = self.actions.lock() {
            actions.push(action);
        }
    }

    fn model_snapshot(&self) -> TrayModel {
        self.model.lock().map(|m| m.clone()).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Public handle
// ---------------------------------------------------------------------------

pub struct Tray {
    shared: Arc<TrayShared>,
    hwnd: HWND,
    icon: isize,
    dark: bool,
}

impl Tray {
    /// Create the hidden host window and add the tray icon.
    pub fn create() -> Result<Self, String> {
        let shared = Arc::new(TrayShared {
            model: Mutex::new(TrayModel::default()),
            actions: Mutex::new(Vec::new()),
            flags: Mutex::new(Flags::default()),
            hwnd: AtomicIsize::new(0),
            pending_uri: Mutex::new(None),
            icon: AtomicIsize::new(0),
            tooltip: Mutex::new(format!("{APP_NAME} — starting…")),
            taskbar_created: AtomicU32::new(unsafe { register_taskbar_created() }),
        });

        let raw = Arc::into_raw(Arc::clone(&shared)) as *const core::ffi::c_void;
        let class = wide(WINDOW_CLASS);
        let title = wide(WINDOW_TITLE);

        let instance = match unsafe { GetModuleHandleW(None) } {
            Ok(module) => HINSTANCE(module.0),
            Err(err) => return Err(format!("GetModuleHandleW failed: {err}")),
        };

        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: instance,
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        unsafe { RegisterClassW(&wc) };

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                Some(raw),
            )
        }
        .map_err(|err| format!("cannot create the tray window: {}", err.message()))?;

        shared.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
        allow_cross_integrity_messages(hwnd);

        let dark = !system_uses_light_theme();
        let icon = create_tray_icon(dark)?;

        let mut tray = Tray {
            shared,
            hwnd,
            icon: icon.0 as isize,
            dark,
        };
        if let Err(message) = tray.add_icon() {
            log_error(&message);
            return Err(message);
        }
        log_info("tray icon created");
        Ok(tray)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Replace the state the menu is built from.
    pub fn set_model(&self, model: TrayModel) {
        if let Ok(mut guard) = self.shared.model.lock() {
            *guard = model;
        }
    }

    /// Drain the actions produced by menu clicks since the last call.
    pub fn take_actions(&self) -> Vec<TrayAction> {
        self.shared
            .actions
            .lock()
            .map(|mut actions| std::mem::take(&mut *actions))
            .unwrap_or_default()
    }

    /// Take a link forwarded by another instance, if any.
    pub fn take_uri(&self) -> Option<String> {
        self.shared
            .pending_uri
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// Drain the wake-up flags set by incoming messages.
    pub fn take_flags(&self) -> WakeFlags {
        self.shared
            .flags
            .lock()
            .map(|mut flags| {
                let result = WakeFlags {
                    device_events: flags.device_events,
                    commands: flags.commands,
                    open_settings: flags.open_settings,
                    menu: flags.menu,
                };
                *flags = Flags::default();
                result
            })
            .unwrap_or_default()
    }

    /// Show the tray menu now. Called by the owning thread after the port set
    /// has been reconciled, so the menu always reflects the live hardware.
    pub fn show_menu(&self) {
        unsafe { show_menu(self.hwnd, &self.shared) };
    }

    /// Take a pending "open the menu" request, if any.
    ///
    /// A click that arrives while a menu is already open is served afterwards
    /// instead of being dropped.
    pub fn take_menu_request(&self) -> bool {
        self.shared
            .flags
            .lock()
            .map(|mut flags| {
                let pending = flags.menu;
                flags.menu = false;
                pending
            })
            .unwrap_or(false)
    }

    /// Re-create the icon for the current Windows theme.
    pub fn refresh_theme(&mut self) {
        let dark = !system_uses_light_theme();
        if dark == self.dark {
            return;
        }
        match create_tray_icon(dark) {
            Ok(icon) => {
                let old = self.icon;
                self.icon = icon.0 as isize;
                self.dark = dark;
                let stored = self.icon;
                let _ = self.modify_icon(stored);
                if old != 0 {
                    let _ = unsafe {
                        windows::Win32::UI::WindowsAndMessaging::DestroyIcon(
                            windows::Win32::UI::WindowsAndMessaging::HICON(old as *mut core::ffi::c_void),
                        )
                    };
                }
                log_info(format!(
                    "tray icon switched to the {} theme",
                    if dark { "dark" } else { "light" }
                ));
            }
            Err(message) => log_error(message),
        }
    }

    /// Update the hover tooltip.
    pub fn set_tooltip(&self, text: &str) {
        if let Ok(mut stored) = self.shared.tooltip.lock() {
            *stored = text.to_string();
        }
        let mut data = self.base_data();
        data.uFlags = NIF_TIP;
        copy_wide(&mut data.szTip, text);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Fallback notification (used when the toast system refuses to cooperate).
    pub fn balloon(&self, title: &str, text: &str, sound: bool) {
        let mut data = self.base_data();
        data.uFlags = NIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = if sound {
            NIIF_INFO
        } else {
            NIIF_INFO | NIIF_NOSOUND
        };
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Balloon variant used for internal warnings.
    pub fn balloon_warning(&self, title: &str, text: &str) {
        let mut data = self.base_data();
        data.uFlags = NIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = NIIF_WARNING;
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    pub fn remove(&mut self) {
        let mut data = self.base_data();
        data.uFlags = Default::default();
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        if self.icon != 0 {
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::DestroyIcon(
                    windows::Win32::UI::WindowsAndMessaging::HICON(self.icon as *mut core::ffi::c_void),
                )
            };
            self.icon = 0;
        }
    }

    fn base_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    fn add_icon(&mut self) -> Result<(), String> {
        let tooltip = self
            .shared
            .tooltip
            .lock()
            .map(|text| text.clone())
            .unwrap_or_else(|_| format!("{APP_NAME} — starting…"));
        let added = unsafe { add_notification_icon(self.hwnd, self.icon, &tooltip) };
        if added.is_ok() {
            self.shared.icon.store(self.icon, Ordering::SeqCst);
        }
        added
    }

    fn modify_icon(&self, icon: isize) -> Result<(), String> {
        let mut data = self.base_data();
        data.uFlags = NIF_ICON;
        data.hIcon = windows::Win32::UI::WindowsAndMessaging::HICON(icon as *mut core::ffi::c_void);
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
            Ok(())
        } else {
            Err("Shell_NotifyIconW(NIM_MODIFY) failed".to_string())
        }
    }
}

/// Let lower-integrity processes deliver the handful of messages this window
/// needs.
///
/// User Interface Privilege Isolation blocks `WM_APP`-range messages sent from a
/// medium-integrity process to a high-integrity one. That silently breaks two
/// things when the application runs elevated: the shell (Explorer, medium) can
/// no longer deliver tray-icon clicks, and a second launch started without
/// elevation cannot ask this instance to open its settings or forward a
/// `winserialnotifier://` link. `ChangeWindowMessageFilterEx` is the documented
/// exemption; only these four messages are allowed.
fn allow_cross_integrity_messages(hwnd: HWND) {
    const ALLOWED: [(&str, u32); 5] = [
        ("tray callback", WM_APP_TRAY),
        ("open settings", WM_APP_SHOW_SETTINGS),
        ("wake", WM_APP_COMMANDS),
        ("copy data", WM_COPYDATA),
        ("exit", WM_APP_EXIT),
    ];
    for (label, message) in ALLOWED {
        match unsafe { ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, None) } {
            Ok(()) => log_info(format!(
                "cross-integrity messages allowed for {label} (0x{message:04X})"
            )),
            Err(err) => log_warn(format!(
                "cannot allow {label} (0x{message:04X}) across integrity levels: {err}"
            )),
        }
    }
}

/// Add (or re-add) the notification area icon.
///
/// Free-standing so the window procedure can call it again after Explorer has
/// restarted and broadcast `TaskbarCreated`.
unsafe fn add_notification_icon(hwnd: HWND, icon: isize, tooltip: &str) -> Result<(), String> {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: windows::Win32::UI::WindowsAndMessaging::HICON(icon as *mut core::ffi::c_void),
        ..Default::default()
    };
    copy_wide(&mut data.szTip, tooltip);
    // Explorer can be busy right after logon or a shell restart; a handful of
    // short retries is the documented cure and costs nothing.
    for attempt in 0..5 {
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            return Ok(());
        }
        let error = unsafe { GetLastError() };
        if attempt < 4 {
            log_warn(format!(
                "Shell_NotifyIconW(NIM_ADD) failed ({}), retrying",
                error.0
            ));
            std::thread::sleep(std::time::Duration::from_millis(120));
        } else {
            return Err(format!(
                "Shell_NotifyIconW(NIM_ADD) failed with Win32 error {} ({}): the taskbar \
                 rejected the icon",
                error.0,
                std::io::Error::from_raw_os_error(error.0 as i32)
            ));
        }
    }
    Err("Shell_NotifyIconW(NIM_ADD) did not succeed".to_string())
}

/// Register for the shell's `TaskbarCreated` broadcast.
unsafe fn register_taskbar_created() -> u32 {
    let name: Vec<u16> = "TaskbarCreated".encode_utf16().chain(std::iter::once(0)).collect();
    RegisterWindowMessageW(PCWSTR(name.as_ptr()))
}

// ---------------------------------------------------------------------------
// Message loop for the tray thread
// ---------------------------------------------------------------------------


/// Ask the running instance to exit cleanly. Returns false when none is running.
///
/// Going through the message queue (instead of terminating the process) lets the
/// application remove its notification-area icon, so no ghost icon is left
/// behind, and write its configuration.
pub fn quit_existing() -> bool {
    let class = wide(WINDOW_CLASS);
    let hwnd = match unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) } {
        Ok(hwnd) => hwnd,
        Err(_) => return false,
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    unsafe { PostMessageW(Some(hwnd), WM_APP_EXIT, WPARAM(0), LPARAM(0)) }.is_ok()
}

/// Ask the hidden host window of a running instance to open its settings.
pub fn signal_existing_instance() -> bool {
    let class = wide(WINDOW_CLASS);
    let hwnd = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) };
    match hwnd {
        Ok(hwnd) if unsafe { IsWindow(Some(hwnd)) }.as_bool() => {
            let posted =
                unsafe { PostMessageW(Some(hwnd), WM_APP_SHOW_SETTINGS, WPARAM(0), LPARAM(0)) };
            posted.is_ok()
        }
        _ => false,
    }
}

/// Identifier carried in `WM_COPYDATA` so an unrelated message cannot be
/// mistaken for a serial port link.
const URI_COPYDATA_ID: usize = 0x5753_4E31; // "WSN1"

/// Forward a `winserialnotifier://` link to the running instance.
pub fn forward_uri(uri: &str) -> bool {
    let class = wide(WINDOW_CLASS);
    let hwnd = match unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) } {
        Ok(hwnd) => hwnd,
        Err(_) => return false,
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let mut buffer: Vec<u16> = uri.encode_utf16().collect();
    buffer.push(0);
    let data = COPYDATASTRUCT {
        dwData: URI_COPYDATA_ID,
        cbData: (buffer.len() * 2) as u32,
        lpData: buffer.as_mut_ptr() as *mut core::ffi::c_void,
    };
    // Send with a timeout: if the running instance is stuck in a modal menu or
    // a hung dialog, this process must still exit instead of hanging with it.
    let mut result = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&data as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG,
            2000,
            Some(&mut result),
        )
    };
    if sent.0 == 0 {
        log_warn(format!(
            "forwarding the link timed out ({})",
            std::io::Error::from_raw_os_error(unsafe { GetLastError() }.0 as i32)
        ));
        return false;
    }
    result != 0
}

/// Stop the message loop of the current thread.
pub fn quit() {
    unsafe { PostQuitMessage(0) };
}

// ---------------------------------------------------------------------------
// Window procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == windows::Win32::UI::WindowsAndMessaging::WM_NCCREATE {
        let create = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }

    let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayShared;
    if shared.is_null() {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    let shared = &*shared;

    // Explorer restarted: the notification area is new and our icon is gone.
    let taskbar_created = shared.taskbar_created.load(Ordering::SeqCst);
    if taskbar_created != 0 && message == taskbar_created {
        let icon = shared.icon.load(Ordering::SeqCst);
        let tooltip = shared
            .tooltip
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default();
        log_info("Explorer restarted, re-adding the tray icon");
        // Drop the stale registration first: after a real restart it is already
        // gone, but when Explorer merely broadcasts, a plain NIM_ADD would be
        // rejected as a duplicate.
        let stale = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            ..Default::default()
        };
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &stale) };
        if let Err(message) = unsafe { add_notification_icon(hwnd, icon, &tooltip) } {
            log_error(message);
        }
        return LRESULT(0);
    }

    match message {
        WM_APP_TRAY => {
            let event = lparam.0 as u32;
            match event {
                WM_LBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU => {
                    // The owning thread opens the menu, after reconciling the
                    // port set so it can never show a stale entry.
                    //
                    // Explorer delivers this notification with a cross-process
                    // *send*, which runs this procedure inside the thread's
                    // `GetMessage` call — the message loop never regains control
                    // for it, so the work would sit pending until some unrelated
                    // message arrived. Posting a wake-up of our own puts a real
                    // message in the queue and lets the loop run.
                    if let Ok(mut flags) = shared.flags.lock() {
                        flags.menu = true;
                    }
                    let _ = PostMessageW(Some(hwnd), WM_APP_COMMANDS, WPARAM(0), LPARAM(0));
                }
                WM_LBUTTONDBLCLK => {
                    // Same delivery mechanism: queue the command and wake the loop.
                    shared.push_action(TrayAction::OpenSettings);
                    let _ = PostMessageW(Some(hwnd), WM_APP_COMMANDS, WPARAM(0), LPARAM(0));
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_DEVICE_EVENTS => {
            if let Ok(mut flags) = shared.flags.lock() {
                flags.device_events = true;
            }
            LRESULT(0)
        }
        WM_APP_COMMANDS => {
            if let Ok(mut flags) = shared.flags.lock() {
                flags.commands = true;
            }
            LRESULT(0)
        }
        WM_APP_SHOW_SETTINGS => {
            if let Ok(mut flags) = shared.flags.lock() {
                flags.open_settings = true;
            }
            LRESULT(0)
        }
        WM_APP_EXIT => {
            // Shut down through the normal path, so the tray icon is removed and
            // the configuration is written instead of being lost.
            log_info("exit requested by another process");
            shared.push_action(TrayAction::Exit);
            LRESULT(0)
        }
        WM_COPYDATA => {
            // A second instance (started by the URI handler or by a toast
            // click) forwards its link here.
            if lparam.0 != 0 {
                let data = &*(lparam.0 as *const COPYDATASTRUCT);
                if !data.lpData.is_null() && data.cbData >= 2 && data.dwData == URI_COPYDATA_ID {
                    let units = std::slice::from_raw_parts(
                        data.lpData as *const u16,
                        (data.cbData / 2) as usize,
                    );
                    let text = String::from_utf16_lossy(units);
                    let text = text.trim_end_matches('\u{0}').to_string();
                    if !text.is_empty() {
                        log_info(format!("link forwarded from a second instance: {text}"));
                        if let Ok(mut slot) = shared.pending_uri.lock() {
                            *slot = Some(text);
                        }
                        // This message is delivered while the loop is blocked in
                        // GetMessage, so nothing would wake the application to
                        // act on the link: post a wake-up of our own.
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_APP_COMMANDS,
                            WPARAM(0),
                            LPARAM(0),
                        );
                        return LRESULT(1);
                    }
                }
                log_warn("ignored a WM_COPYDATA message that is not a serial port link");
            }
            LRESULT(1)
        }
        WM_SETTINGCHANGE => {
            // lParam points at "ImmersiveColorSet" when the theme changed.
            let theme_changed = lparam.0 != 0 && {
                let text = pcwstr_to_string(lparam.0 as *const u16);
                text.eq_ignore_ascii_case("ImmersiveColorSet")
            };
            if theme_changed {
                shared.push_action(TrayAction::Refresh);
            }
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

unsafe fn pcwstr_to_string(pointer: *const u16) -> String {
    let mut units: Vec<u16> = Vec::new();
    for index in 0..256 {
        let unit = *pointer.add(index);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

// ---------------------------------------------------------------------------
// Menu
// ---------------------------------------------------------------------------

/// A clickable menu entry: command id, visible text and what it does.
#[derive(Debug, Clone)]
struct MenuCommand {
    id: u32,
    label: String,
    action: TrayAction,
}

struct MenuBuild {
    menu: HMENU,
    commands: Vec<MenuCommand>,
    next_id: u32,
}

impl MenuBuild {
    fn new() -> Option<Self> {
        let menu = unsafe { CreatePopupMenu() }.ok()?;
        Some(Self {
            menu,
            commands: Vec::new(),
            next_id: COMMAND_BASE,
        })
    }

    /// Turn a menu plan into Win32 menu items, collecting the command ids so a
    /// selection can be mapped back to a [`TrayAction`].
    fn realize(&mut self, parent: HMENU, nodes: &[MenuNode]) {
        for node in nodes {
            match node {
                MenuNode::Separator => {
                    let _ = unsafe { AppendMenuW(parent, MF_SEPARATOR, 0, PCWSTR::null()) };
                }
                MenuNode::Disabled(text) => {
                    self.append(parent, MF_GRAYED, text, 0);
                }
                MenuNode::Item { label, action } => {
                    let id = self.allocate();
                    self.commands.push(MenuCommand {
                        id,
                        label: label.clone(),
                        action: action.clone(),
                    });
                    self.append(parent, MF_STRING, label, id);
                }
                MenuNode::Checked {
                    label,
                    action,
                    checked,
                } => {
                    let id = self.allocate();
                    self.commands.push(MenuCommand {
                        id,
                        label: label.clone(),
                        action: action.clone(),
                    });
                    let flags = if *checked {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    self.append(parent, flags, label, id);
                }
                MenuNode::Submenu { label, children } => {
                    let Ok(submenu) = (unsafe { CreatePopupMenu() }) else {
                        continue;
                    };
                    let mut nested = MenuBuild {
                        menu: submenu,
                        commands: Vec::new(),
                        next_id: self.next_id,
                    };
                    nested.realize(submenu, children);
                    self.next_id = nested.next_id;
                    self.commands.append(&mut nested.commands);
                    let label = wide(&escape_mnemonics(label));
                    let _ = unsafe {
                        AppendMenuW(
                            parent,
                            MF_POPUP | MF_STRING,
                            submenu.0 as usize,
                            PCWSTR(label.as_ptr()),
                        )
                    };
                    // Ownership passes to the parent menu; DestroyMenu on the
                    // root destroys the whole tree.
                }
            }
        }
    }

    fn allocate(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn append(&mut self, parent: HMENU, flags: MENU_ITEM_FLAGS, text: &str, id: u32) {
        let label = wide(&escape_mnemonics(text));
        let _ = unsafe { AppendMenuW(parent, flags, id as usize, PCWSTR(label.as_ptr())) };
    }
}

unsafe fn show_menu(hwnd: HWND, shared: &TrayShared) {
    let model = shared.model_snapshot();
    log_info(format!(
        "tray menu opened: {} port(s), {} launcher(s)",
        model.ports.len(),
        model.launchers.len()
    ));
    let plan = plan_menu(&model);
    let Some(mut build) = MenuBuild::new() else {
        return;
    };
    build.realize(build.menu, &plan);

    // `TrackPopupMenu` only dismisses itself on a click *outside* the menu when
    // its owner is the foreground window. This window is deliberately invisible
    // and an invisible window cannot be made foreground, so borrow the current
    // foreground thread's input state for the duration of the call (the classic
    // tray-menu workaround). Without it the menu stays above every window until
    // a click lands on it and then beside it.
    let foreground = GetForegroundWindow();
    let mut attached_to = 0u32;
    if !foreground.0.is_null() {
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let our_thread = GetCurrentThreadId();
        if foreground_thread != 0
            && foreground_thread != our_thread
            && AttachThreadInput(our_thread, foreground_thread, true).as_bool()
        {
            attached_to = foreground_thread;
        }
    }
    let became_foreground = SetForegroundWindow(hwnd).as_bool();
    log_info(format!(
        "tray menu: foreground={became_foreground} attached={}",
        attached_to != 0
    ));

    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);

    let flags = TRACK_POPUP_MENU_FLAGS(TPM_RETURNCMD.0 | TPM_RIGHTBUTTON.0 | TPM_LEFTALIGN.0);
    let selected = TrackPopupMenu(build.menu, flags, point.x, point.y, None, hwnd, None).0 as u32;

    if attached_to != 0 {
        let _ = AttachThreadInput(GetCurrentThreadId(), attached_to, false);
    }
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(build.menu);

    if selected != 0 {
        if let Some(command) = build
            .commands
            .iter()
            .find(|command| command.id == selected)
            .cloned()
        {
            log_info(format!("tray menu: “{}”", command.label));
            shared.push_action(command.action);
        }
    }
}
// ---------------------------------------------------------------------------
// Theme and icon
// ---------------------------------------------------------------------------

/// `true` when Windows is configured for the light theme.
pub fn system_uses_light_theme() -> bool {
    const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    let root = windows::Win32::System::Registry::HKEY_CURRENT_USER;
    registry::read_u32(root, PERSONALIZE, "AppsUseLightTheme")
        .map(|value| value != 0)
        .unwrap_or(true)
}

/// Draw the tray glyph.
///
/// A rounded square with a connector slot reads as "serial port" at 16 px and
/// is generated at 4x supersampling, so it stays crisp on every DPI. The
/// colourway follows the Windows light/dark setting.
fn render_glyph(size: u32, foreground: [u8; 3], accent: [u8; 3]) -> Vec<u8> {
    const SAMPLES: u32 = 4;
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let step = 1.0 / SAMPLES as f32;

    for y in 0..size {
        for x in 0..size {
            let mut outline = 0.0f32;
            let mut slot = 0.0f32;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = (x as f32 + (sx as f32 + 0.5) * step) / s;
                    let py = (y as f32 + (sy as f32 + 0.5) * step) / s;
                    if in_rounded_rect(px, py, 0.055, 0.055, 0.945, 0.945, 0.26)
                        && !in_rounded_rect(px, py, 0.175, 0.175, 0.825, 0.825, 0.16)
                    {
                        outline += 1.0;
                    }
                    if in_rounded_rect(px, py, 0.30, 0.44, 0.70, 0.56, 0.05) {
                        slot += 1.0;
                    }
                }
            }
            let total = (SAMPLES * SAMPLES) as f32;
            let outline = outline / total;
            let slot = slot / total;

            // Accent slot on top of the outline colour.
            let alpha = outline.max(slot);
            if alpha <= 0.0 {
                continue;
            }
            let mut color = [0f32; 3];
            for channel in 0..3 {
                let base = foreground[channel] as f32 * outline;
                let top = accent[channel] as f32 * slot;
                color[channel] = (base + top) / (outline + slot).max(0.0001);
            }
            let index = ((y * size + x) * 4) as usize;
            pixels[index] = color[2] as u8; // B
            pixels[index + 1] = color[1] as u8; // G
            pixels[index + 2] = color[0] as u8; // R
            pixels[index + 3] = (alpha.clamp(0.0, 1.0) * 255.0) as u8;
        }
    }
    pixels
}

/// Signed-distance test for a rounded rectangle in normalised coordinates.
fn in_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32) -> bool {
    let half_w = (x1 - x0) * 0.5;
    let half_h = (y1 - y0) * 0.5;
    let cx = x0 + half_w;
    let cy = y0 + half_h;
    let dx = (x - cx).abs() - (half_w - radius);
    let dy = (y - cy).abs() - (half_h - radius);
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius <= 0.0
}

fn create_tray_icon(
    dark: bool,
) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String> {
    let size = 32u32;
    // Light theme: dark ink. Dark theme: near-white ink.
    let foreground: [u8; 3] = if dark { [0xF1, 0xF5, 0xF9] } else { [0x1B, 0x22, 0x2B] };
    let accent: [u8; 3] = if dark { [0x60, 0xCD, 0xFF] } else { [0x00, 0x67, 0xC0] };
    let pixels = render_glyph(size, foreground, accent);

    unsafe {
        let header = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            // Negative height: top-down rows, matching the renderer.
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color_bitmap: HBITMAP =
            CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|err| format!("CreateDIBSection failed: {}", err.message()))?;
        if bits.is_null() {
            let _ = DeleteObject(color_bitmap.into());
            return Err("CreateDIBSection returned no pixel buffer".to_string());
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());

        // 1bpp AND mask, all zeroes: transparency comes from the alpha channel.
        let mask_bitmap = CreateBitmap(size as i32, size as i32, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bitmap,
            hbmColor: color_bitmap,
        };
        let icon = CreateIconIndirect(&icon_info)
            .map_err(|err| format!("CreateIconIndirect failed: {}", err.message()));
        let _ = DeleteObject(color_bitmap.into());
        let _ = DeleteObject(mask_bitmap.into());
        icon
    }
}

/// Win32 menus treat `&` as a mnemonic prefix; `&&` shows a literal ampersand.
/// Device names and labels routinely contain one, so every menu string passes
/// through here.
fn escape_mnemonics(text: &str) -> String {
    text.replace('&', "&&")
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(target: &mut [u16], text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let limit = target.len().saturating_sub(1).min(units.len());
    target[..limit].copy_from_slice(&units[..limit]);
    if limit < target.len() {
        target[limit] = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn ampersands_are_escaped_for_menus() {
        assert_eq!(escape_mnemonics("Settings & Launchers…"), "Settings && Launchers…");
        assert_eq!(escape_mnemonics("VID_10C4&PID_EA60"), "VID_10C4&&PID_EA60");
        assert_eq!(escape_mnemonics("plain"), "plain");
    }

    #[test]
    fn glyph_is_transparent_at_the_corners_and_opaque_inside() {
        let pixels = render_glyph(32, [255, 255, 255], [0, 120, 215]);
        let alpha_at = |x: u32, y: u32| pixels[((y * 32 + x) * 4 + 3) as usize];
        assert_eq!(alpha_at(0, 0), 0);
        assert_eq!(alpha_at(31, 31), 0);
        // Centre of the connector slot.
        assert!(alpha_at(16, 16) > 200);
    }
}
