//! Serial port discovery and hot-plug monitoring.
//!
//! Detection is fully event driven: a dedicated thread owns a hidden top-level
//! window that is registered for `GUID_DEVINTERFACE_COMPORT` notifications.
//! Windows posts `WM_DEVICECHANGE` there for every arrival and removal (and
//! broadcasts `DBT_DEVNODES_CHANGED` on any device tree change), and the thread
//! then reconciles the set of present COM ports with `SetupAPI`. There is no
//! polling loop anywhere.
//!
//! A hidden *top-level* window is used rather than a message-only
//! (`HWND_MESSAGE`) window on purpose: message-only windows are outside the
//! desktop hierarchy and therefore never receive the `WM_DEVICECHANGE`
//! broadcasts that carry `DBT_DEVNODES_CHANGED`.
//!
//! Device metadata comes from two places:
//!   * `SetupAPI` for the friendly name, hardware id and instance id,
//!   * the driver's device registry key (`Device Parameters\PortName`) for the
//!     actual `COMx` name, which is where legacy USB-UART drivers used to leave
//!     unterminated garbage. All strings pass through [`super::config::clean_string`]
//!     so a port name is always clean ASCII.

#![allow(unsafe_op_in_unsafe_fn)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use crossbeam_channel::{unbounded, Receiver, Sender};
use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDevRegKey,
    DICS_FLAG_GLOBAL, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DIREG_DEV, HDEVINFO, SP_DEVINFO_DATA,
    SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID, SPDRP_MFG,
};
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Ioctl::GUID_DEVINTERFACE_COMPORT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegCloseKey, KEY_QUERY_VALUE};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterDeviceNotificationW, SetTimer, SetWindowLongPtrW, TranslateMessage,
    UnregisterDeviceNotification, CREATESTRUCTW, DEVICE_NOTIFY_WINDOW_HANDLE,
    DEV_BROADCAST_DEVICEINTERFACE_W, DEV_BROADCAST_HDR, DBT_DEVICEARRIVAL,
    DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE, GWLP_USERDATA, MSG, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP, WM_APP, WM_DEVICECHANGE, WM_NCCREATE, WM_TIMER,
};

use crate::config::{clean_string, log_info, log_warn, registry};

/// `WM_USER`-range message used to wake the monitor thread up for a clean stop.
const WM_APP_STOP: u32 = WM_APP + 0x51;
/// Timer id used for the short arrival grace period.
const TIMER_RECONCILE: usize = 0x51;
/// `DBT_DEVNODES_CHANGED` is not in the generated bindings under that name.
const DBT_DEVNODES_CHANGED: u32 = 0x0007;
/// How many 120 ms retries to attempt while a freshly attached port is still
/// being published by the driver stack.
const ARRIVAL_RETRIES: u32 = 10;

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

/// Everything known about one present serial port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComPortInfo {
    /// Clean port name, e.g. `COM11`.
    pub port: String,
    /// Numeric part of the port name (0 when the name is not a plain `COMx`).
    pub port_num: u32,
    /// Device Manager friendly name, e.g.
    /// `Silicon Labs CP210x USB to UART Bridge (COM11)`.
    pub friendly_name: String,
    /// Generic device description, used when no friendly name exists.
    pub description: String,
    /// Manufacturer string when the driver provides one.
    pub manufacturer: String,
    /// First hardware id, e.g. `USB\VID_10C4&PID_EA60&REV_0100`.
    pub hardware_id: String,
    /// `VID_10C4&PID_EA60` (empty when the device has no USB vendor id).
    pub vid_pid: String,
    /// `USB\VID_10C4&PID_EA60\0001`.
    pub instance_id: String,
    /// Serial number suffix of the instance id when it really is one.
    pub serial: String,
    /// Stable identity of the physical adapter, used to bind custom labels.
    pub device_key: String,
    /// Monotonic attach counter, newest port has the highest value.
    pub seq: u64,
    /// Wall clock time the port was last seen.
    pub last_seen: SystemTime,
}

impl ComPortInfo {
    /// `COM11 — Silicon Labs CP210x USB to UART Bridge (COM11)`, without a label.
    pub fn plain_display(&self) -> String {
        if self.friendly_name.is_empty() {
            self.port.clone()
        } else {
            format!("{} — {}", self.port, self.friendly_name)
        }
    }

    /// `[Scope] COM11 — Silicon Labs CP210x …`, the format used in the tray menu.
    pub fn display(&self, label: &str) -> String {
        let label = label.trim();
        if label.is_empty() {
            self.plain_display()
        } else {
            format!("[{}] {}", label, self.plain_display())
        }
    }

    /// `VID_10C4&PID_EA60` for tables, or `—` when unknown.
    pub fn vid_pid_display(&self) -> String {
        if self.vid_pid.is_empty() {
            "—".to_string()
        } else {
            self.vid_pid.clone()
        }
    }
}

/// Something the monitor thread tells the rest of the application.
#[derive(Debug, Clone)]
pub enum DeviceEvent {
    /// Initial enumeration after start-up (one event, never toasted).
    Snapshot(Vec<ComPortInfo>),
    /// A port appeared.
    Arrived(ComPortInfo),
    /// A port disappeared; the info is the last known state of the port.
    Removed(ComPortInfo),
}

// ---------------------------------------------------------------------------
// String hygiene
// ---------------------------------------------------------------------------

/// Reduce a raw registry value to a canonical `COMx` name.
///
/// Handles the classic legacy-driver defects: trailing garbage after the digits
/// (`COM11abc`), embedded spaces, lower case and unterminated buffers.
pub fn normalize_com_port(raw: &str) -> String {
    let ascii: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase();
    if let Some(rest) = ascii.strip_prefix("COM") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return format!("COM{digits}");
        }
    }
    ascii
}

/// Numeric part of a `COMx` name, `0` when it is not of that shape.
pub fn port_number(port: &str) -> u32 {
    port.strip_prefix("COM")
        .and_then(|digits| digits.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Extract `VID_xxxx&PID_yyyy` from a hardware id.
fn vid_pid_from_hardware_id(hardware_id: &str) -> String {
    let upper = hardware_id.to_ascii_uppercase();
    let vid = find_token(&upper, "VID_", 4);
    let pid = find_token(&upper, "PID_", 4);
    match (vid, pid) {
        (Some(vid), Some(pid)) => format!("VID_{vid}&PID_{pid}"),
        (Some(vid), None) => format!("VID_{vid}"),
        _ => String::new(),
    }
}

fn find_token(haystack: &str, prefix: &str, len: usize) -> Option<String> {
    let start = haystack.find(prefix)? + prefix.len();
    let bytes: Vec<char> = haystack[start..].chars().collect();
    if bytes.len() < len || !bytes[..len].iter().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(bytes[..len].iter().collect())
}

/// Serial number of a USB device, taken from the last component of the instance
/// id. Location-derived ids (`5&1a2b3c&0&1`) are not serial numbers and are
/// rejected.
fn serial_from_instance_id(instance_id: &str) -> String {
    let Some((_, suffix)) = instance_id.rsplit_once('\\') else {
        return String::new();
    };
    if suffix.is_empty() || suffix.contains('&') || suffix.len() > 64 {
        return String::new();
    }
    if suffix.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        suffix.to_string()
    } else {
        String::new()
    }
}

/// Stable identity of an adapter: vendor/product plus serial number when the
/// device has one, otherwise vendor/product plus the instance id.
pub fn make_device_key(vid_pid: &str, serial: &str, instance_id: &str) -> String {
    let vid_pid = vid_pid.trim();
    let serial = serial.trim();
    if !vid_pid.is_empty() && !serial.is_empty() {
        format!("{vid_pid}|SN:{serial}")
    } else if !vid_pid.is_empty() {
        format!("{vid_pid}|ID:{instance_id}")
    } else {
        format!("ID:{instance_id}")
    }
}

/// `\\?\USB#VID_10C4&PID_EA60#0001#{guid}` -> `USB\VID_10C4&PID_EA60\0001`.
pub fn instance_id_from_interface_path(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_start_matches(r"\\?\").trim_start_matches(r"\??\");
    let (body, _guid) = trimmed.rsplit_once('#')?;
    if body.is_empty() {
        return None;
    }
    Some(body.replace('#', "\\"))
}

// ---------------------------------------------------------------------------
// Enumeration
// ---------------------------------------------------------------------------

/// Enumerate every present COM port, sorted by port number.
pub fn enumerate_ports() -> Vec<ComPortInfo> {
    unsafe { enumerate_ports_inner() }
}

unsafe fn enumerate_ports_inner() -> Vec<ComPortInfo> {
    let mut ports: Vec<ComPortInfo> = Vec::new();

    let flags = DIGCF_PRESENT | DIGCF_DEVICEINTERFACE;
    let device_set = match SetupDiGetClassDevsW(
        Some(&GUID_DEVINTERFACE_COMPORT),
        PCWSTR::null(),
        None,
        flags,
    ) {
        Ok(set) => set,
        Err(err) => {
            log_warn(format!("SetupDiGetClassDevsW failed: {}", err.message()));
            return ports;
        }
    };

    let mut index = 0u32;
    loop {
        let mut info = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if SetupDiEnumDeviceInfo(device_set, index, &mut info).is_err() {
            break; // ERROR_NO_MORE_ITEMS
        }
        index += 1;

        if let Some(port) = read_port(device_set, &info) {
            if !ports.iter().any(|p| p.port.eq_ignore_ascii_case(&port.port)) {
                ports.push(port);
            }
        }
    }

    let _ = SetupDiDestroyDeviceInfoList(device_set);
    ports.sort_by_key(|p| (p.port_num, p.port.clone()));
    ports
}

unsafe fn read_port(device_set: HDEVINFO, info: &SP_DEVINFO_DATA) -> Option<ComPortInfo> {
    let instance_id = device_instance_id(device_set, info).unwrap_or_default();

    // Prefer the driver's own PortName value; fall back to the "(COMx)" suffix
    // of the friendly name for drivers that do not publish one.
    let friendly_name = device_property(device_set, info, SPDRP_FRIENDLYNAME).unwrap_or_default();
    let raw_port = port_name_from_driver_key(device_set, info)
        .or_else(|| port_name_from_friendly_name(&friendly_name))
        .unwrap_or_default();
    let port = normalize_com_port(&raw_port);
    if port.is_empty() || !port.starts_with("COM") {
        return None;
    }

    let description = device_property(device_set, info, SPDRP_DEVICEDESC).unwrap_or_default();
    let manufacturer = device_property(device_set, info, SPDRP_MFG).unwrap_or_default();
    let hardware_id = device_property(device_set, info, SPDRP_HARDWAREID).unwrap_or_default();
    let vid_pid = vid_pid_from_hardware_id(&hardware_id);
    let serial = serial_from_instance_id(&instance_id);

    Some(ComPortInfo {
        port_num: port_number(&port),
        port,
        friendly_name: if friendly_name.is_empty() {
            description.clone()
        } else {
            friendly_name
        },
        description,
        manufacturer,
        hardware_id,
        device_key: make_device_key(&vid_pid, &serial, &instance_id),
        vid_pid,
        instance_id,
        serial,
        seq: 0,
        last_seen: SystemTime::now(),
    })
}

unsafe fn device_instance_id(device_set: HDEVINFO, info: &SP_DEVINFO_DATA) -> Option<String> {
    let mut buffer = vec![0u16; 512];
    let mut required = 0u32;
    SetupDiGetDeviceInstanceIdW(device_set, info, Some(&mut buffer), Some(&mut required)).ok()?;
    let len = (required as usize).saturating_sub(1).min(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..len]);
    let text = text.trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Read a string registry property of a device.
unsafe fn device_property(
    device_set: HDEVINFO,
    info: &SP_DEVINFO_DATA,
    property: windows::Win32::Devices::DeviceAndDriverInstallation::SETUP_DI_REGISTRY_PROPERTY,
) -> Option<String> {
    // The property buffer is a byte buffer that the API fills with UTF-16 or
    // REG_MULTI_SZ data; 2 KiB covers every friendly name in the wild.
    let mut buffer = vec![0u8; 2048];
    let mut required = 0u32;
    let mut kind = 0u32;
    SetupDiGetDeviceRegistryPropertyW(
        device_set,
        info,
        property,
        Some(&mut kind),
        Some(&mut buffer),
        Some(&mut required),
    )
    .ok()?;

    let bytes = if (required as usize) > 0 {
        (required as usize).min(buffer.len())
    } else {
        buffer.len()
    };
    let bytes = if bytes % 2 == 1 { bytes - 1 } else { bytes };
    let (pairs, _) = buffer[..bytes].as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    // REG_MULTI_SZ: only the first entry matters here.
    let first_end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let text = clean_string(&units[..first_end]);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// The `PortName` value lives in the device's own registry key
/// (`Device Parameters\PortName`), which is where drivers have historically
/// produced malformed strings.
unsafe fn port_name_from_driver_key(device_set: HDEVINFO, info: &SP_DEVINFO_DATA) -> Option<String> {
    let key = SetupDiOpenDevRegKey(
        device_set,
        info,
        DICS_FLAG_GLOBAL.0,
        0,
        DIREG_DEV,
        KEY_QUERY_VALUE.0,
    )
    .ok()?;
    let value = registry::read_string_hkey(key, "PortName");
    let _ = RegCloseKey(key);
    value.filter(|v| !v.trim().is_empty())
}

/// Last resort: the `(COM11)` suffix Device Manager appends to friendly names.
fn port_name_from_friendly_name(friendly: &str) -> Option<String> {
    let open = friendly.rfind('(')?;
    let close = friendly[open..].find(')')? + open;
    let inner = friendly[open + 1..close].trim();
    if inner.to_ascii_uppercase().starts_with("COM") {
        Some(inner.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Monitor thread
// ---------------------------------------------------------------------------

struct MonitorCtx {
    tx: Sender<DeviceEvent>,
    /// Last known state, keyed by `instance|port` so removals can report the
    /// metadata of a port that is already gone.
    active: HashMap<String, ComPortInfo>,
    first_scan: bool,
    retries_left: u32,
    pending_instance: Option<String>,
    seq: u64,
    hdevnotify: isize,
    /// Window to nudge after queueing events, and the message it understands.
    wake: HWND,
    wake_message: u32,
    /// The monitor window itself, so shutdown can destroy it from any path.
    window: HWND,
}

impl MonitorCtx {
    fn new(tx: Sender<DeviceEvent>, wake: HWND, wake_message: u32) -> Self {
        Self {
            tx,
            active: HashMap::new(),
            first_scan: true,
            retries_left: 0,
            pending_instance: None,
            seq: 1,
            hdevnotify: 0,
            wake,
            wake_message,
            window: HWND::default(),
        }
    }

    fn key(info: &ComPortInfo) -> String {
        format!("{}|{}", info.instance_id.to_ascii_lowercase(), info.port)
    }

    /// Compare the current enumeration with the last known state and emit the
    /// difference.
    fn reconcile(&mut self) -> bool {
        let mut seen: HashMap<String, ComPortInfo> = HashMap::new();
        for mut port in enumerate_ports() {
            let key = Self::key(&port);
            match self.active.get(&key) {
                Some(previous) => {
                    port.seq = previous.seq;
                }
                None => {
                    port.seq = self.seq;
                    self.seq += 1;
                }
            }
            port.last_seen = SystemTime::now();
            seen.insert(key, port);
        }

        let mut arrived: Vec<ComPortInfo> = Vec::new();
        for (key, port) in &seen {
            if !self.active.contains_key(key) {
                arrived.push(port.clone());
            }
        }
        let mut removed: Vec<ComPortInfo> = Vec::new();
        for (key, port) in &self.active {
            if !seen.contains_key(key) {
                removed.push(port.clone());
            }
        }

        arrived.sort_by_key(|p| p.seq);
        removed.sort_by_key(|port| std::cmp::Reverse(port.seq));

        let pending_found = self.pending_instance.as_ref().is_some_and(|want| {
            seen.values()
                .any(|p| p.instance_id.eq_ignore_ascii_case(want))
        });

        if self.first_scan {
            self.first_scan = false;
            let mut all: Vec<ComPortInfo> = seen.values().cloned().collect();
            all.sort_by_key(|p| (p.port_num, p.port.clone()));
            // Keep newest ports first for the menu: the snapshot order carries
            // no information about when a device was attached.
            let _ = self.tx.send(DeviceEvent::Snapshot(all));
            self.wake_owner();
        } else {
            let events = removed.len() + arrived.len();
            for port in removed {
                let _ = self.tx.send(DeviceEvent::Removed(port));
            }
            for port in arrived {
                let _ = self.tx.send(DeviceEvent::Arrived(port));
            }
            if events > 0 {
                self.wake_owner();
            }
        }

        self.active = seen;
        pending_found || self.first_scan
    }

    /// Tell the window-owning thread that events are waiting on the channel.
    ///
    /// Without this the main thread would sit in `GetMessage` with a full
    /// channel: the port set would only be applied the next time some unrelated
    /// message arrived (a click, for instance), so hot-plug notifications would
    /// appear to do nothing.
    fn wake_owner(&self) {
        if self.wake.0.is_null() {
            return;
        }
        let _ = unsafe {
            PostMessageW(
                Some(self.wake),
                self.wake_message,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

pub struct ComMonitor {
    rx: Receiver<DeviceEvent>,
    thread_id: u32,
    join: Option<JoinHandle<()>>,
    stopped: Arc<AtomicBool>,
}

impl ComMonitor {
    /// Start the monitor. `wake` receives a `WM_APP` message whenever an event
    /// is queued, so the window owning thread never has to poll the channel.
    pub fn start(wake: HWND, wake_message: u32) -> Self {
        let (tx, rx) = unbounded();
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_id_slot = Arc::new(std::sync::Mutex::new(0u32));
        let slot = Arc::clone(&thread_id_slot);
        // `HWND` is a raw pointer wrapper and therefore not `Send`; pass the
        // handle value across the thread boundary explicitly.
        let wake_raw = wake.0 as isize;

        let join = thread::Builder::new()
            .name("wsn-device-monitor".to_string())
            .spawn(move || {
                let wake = HWND(wake_raw as *mut core::ffi::c_void);
                let ctx = Box::new(MonitorCtx::new(tx, wake, wake_message));
                let ctx_ptr = Box::into_raw(ctx);
                unsafe {
                    let tid = GetCurrentThreadId();
                    if let Ok(mut guard) = slot.lock() {
                        *guard = tid;
                    }
                    run_monitor(ctx_ptr);
                }
            })
            .expect("cannot spawn device monitor thread");

        // The thread publishes its id before the first message; wait briefly so
        // stop() can never race a not-yet-started thread.
        let mut waited = 0;
        let thread_id = loop {
            let id = thread_id_slot.lock().map(|g| *g).unwrap_or(0);
            if id != 0 || waited > 2000 {
                break id;
            }
            thread::sleep(Duration::from_millis(2));
            waited += 2;
        };

        Self {
            rx,
            thread_id,
            join: Some(join),
            stopped,
        }
    }

    pub fn receiver(&self) -> &Receiver<DeviceEvent> {
        &self.rx
    }

    /// Ask the monitor thread to tear down its window and exit.
    pub fn stop(&mut self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.thread_id != 0 {
            unsafe { post_thread_message(self.thread_id, WM_APP_STOP) };
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ComMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `PostThreadMessageW` lives in the WindowsAndMessaging module but is not part
/// of every feature set; call it through a thin wrapper so the intent is clear.
unsafe fn post_thread_message(thread_id: u32, message: u32) {
    use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
    let _ = PostThreadMessageW(thread_id, message, WPARAM(0), LPARAM(0));
}

unsafe fn run_monitor(ctx: *mut MonitorCtx) {
    const CLASS: &str = "WinSerialNotifier.DeviceMonitor";
    let class_wide: Vec<u16> = CLASS.encode_utf16().chain(std::iter::once(0)).collect();

    let instance = match GetModuleHandleW(None) {
        Ok(module) => HINSTANCE(module.0),
        Err(err) => {
            log_warn(format!("GetModuleHandleW failed: {}", err.message()));
            HINSTANCE::default()
        }
    };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(monitor_wndproc),
        hInstance: instance,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        log_warn("RegisterClassW failed for the device monitor window");
    }

    // A *hidden top-level* window, not an `HWND_MESSAGE` window.
    //
    // Message-only windows can receive the direct notification sends, but they
    // are outside the desktop window hierarchy and therefore never see
    // `WM_DEVICECHANGE` broadcasts such as `DBT_DEVNODES_CHANGED`. A hidden
    // top-level window gets both, and being a `WS_POPUP` that is never shown it
    // is just as invisible.
    let window = match CreateWindowExW(
        WS_EX_TOOLWINDOW,
        PCWSTR(class_wide.as_ptr()),
        PCWSTR(class_wide.as_ptr()),
        WS_POPUP,
        0,
        0,
        0,
        0,
        None,
        None,
        Some(instance),
        Some(ctx as *const core::ffi::c_void),
    ) {
        Ok(hwnd) => hwnd,
        Err(err) => {
            log_warn(format!(
                "cannot create the hidden monitor window: {}",
                err.message()
            ));
            return;
        }
    };
    (*ctx).window = window;
    log_info(format!(
        "monitor window created (hidden top-level, hwnd {})",
        window.0 as isize
    ));

    // Register for serial port interface notifications.
    let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
        dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
        dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
        dbcc_classguid: GUID_DEVINTERFACE_COMPORT,
        ..Default::default()
    };
    match RegisterDeviceNotificationW(
        HANDLE(window.0),
        &filter as *const _ as *const core::ffi::c_void,
        DEVICE_NOTIFY_WINDOW_HANDLE,
    ) {
        Ok(handle) => {
            (*ctx).hdevnotify = handle.0 as isize;
            log_info(format!(
                "device notification window registered for GUID_DEVINTERFACE_COMPORT (handle {:#x})",
                handle.0 as isize
            ));
        }
        Err(err) => {
            log_warn(format!(
                "RegisterDeviceNotificationW failed: {}; only the initial scan is available",
                err.message()
            ));
        }
    }

    // Baseline scan, so the tray menu is correct before the first hot-plug.
    (*ctx).reconcile();

    log_info("monitor: entering the message loop");
    let mut msg = MSG::default();
    loop {
        let result = GetMessageW(&mut msg, None, 0, 0);
        if result.0 <= 0 {
            log_warn(format!(
                "monitor: message loop ended (GetMessage returned {})",
                result.0
            ));
            break;
        }
        // `WM_APP_STOP` arrives as a *thread* message (`PostThreadMessage`), so
        // it has no window and never reaches the window procedure: it has to be
        // handled here, or stopping would block forever in `join()`.
        if msg.message == WM_APP_STOP {
            shut_down_monitor(ctx, msg.hwnd);
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

/// Release the device notification and the window, whatever path led here.
unsafe fn shut_down_monitor(ctx: *mut MonitorCtx, hwnd: HWND) {
    if ctx.is_null() {
        return;
    }
    let ctx = &mut *ctx;
    if ctx.hdevnotify != 0 {
        let handle = windows::Win32::UI::WindowsAndMessaging::HDEVNOTIFY(ctx.hdevnotify as *mut _);
        let _ = UnregisterDeviceNotification(handle);
        ctx.hdevnotify = 0;
    }
    let window = if hwnd.0.is_null() { ctx.window } else { hwnd };
    if !window.0.is_null() {
        let _ = DestroyWindow(window);
    }
    log_info("monitor: stopped");
}

unsafe extern "system" fn monitor_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }

    let ctx = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MonitorCtx;
    if ctx.is_null() {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    let ctx = &mut *ctx;

    match message {
        WM_DEVICECHANGE => {
            let event = wparam.0 as u32;
            // Every device change is logged with its volume-change code, so a
            // support report shows whether Windows talks to us at all and how
            // many events a single plug produces.
            let device_type = if lparam.0 != 0 {
                (*(lparam.0 as *const DEV_BROADCAST_HDR)).dbch_devicetype.0
            } else {
                0
            };
            log_info(format!(
                "WM_DEVICECHANGE event=0x{event:04X} devicetype={device_type}"
            ));
            match event {
                DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE => {
                    if lparam.0 != 0 {
                        let header = &*(lparam.0 as *const DEV_BROADCAST_HDR);
                        if header.dbch_devicetype == DBT_DEVTYP_DEVICEINTERFACE {
                            let name = broadcast_interface_name(lparam.0);
                            log_info(format!(
                                "  interface {}: {name}",
                                if event == DBT_DEVICEARRIVAL {
                                    "arrived"
                                } else {
                                    "removed"
                                }
                            ));
                            if event == DBT_DEVICEARRIVAL {
                                ctx.pending_instance = instance_id_from_interface_path(&name);
                                ctx.retries_left = ARRIVAL_RETRIES;
                                let found = ctx.reconcile();
                                if !found && ctx.retries_left > 0 {
                                    let _ = SetTimer(Some(hwnd), TIMER_RECONCILE, 120, None);
                                } else if ctx.retries_left > 0 {
                                    ctx.retries_left = 0;
                                    let _ = KillTimer(Some(hwnd), TIMER_RECONCILE);
                                }
                            } else {
                                ctx.pending_instance = None;
                                ctx.retries_left = 0;
                                let _ = KillTimer(Some(hwnd), TIMER_RECONCILE);
                                ctx.reconcile();
                            }
                        }
                    }
                }
                DBT_DEVNODES_CHANGED => {
                    // Ports are renumbered here (driver install, COM number
                    // changes). Give the stack a moment, then reconcile once.
                    if ctx.retries_left == 0 {
                        ctx.retries_left = 3;
                        let _ = SetTimer(Some(hwnd), TIMER_RECONCILE, 150, None);
                    }
                }
                _ => {}
            }
            return LRESULT(1);
        }
        WM_TIMER if wparam.0 == TIMER_RECONCILE => {
            let found = ctx.reconcile();
            if found {
                ctx.retries_left = 0;
                ctx.pending_instance = None;
                let _ = KillTimer(Some(hwnd), TIMER_RECONCILE);
            } else if ctx.retries_left > 1 {
                ctx.retries_left -= 1;
                let _ = SetTimer(Some(hwnd), TIMER_RECONCILE, 120, None);
            } else {
                ctx.retries_left = 0;
                ctx.pending_instance = None;
                let _ = KillTimer(Some(hwnd), TIMER_RECONCILE);
            }
            return LRESULT(0);
        }
        WM_APP_STOP => {
            // Also reachable when a stop is posted straight to the window.
            shut_down_monitor(ctx as *mut MonitorCtx, hwnd);
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }

    DefWindowProcW(hwnd, message, wparam, lparam)
}

/// Copy the variable length `dbcc_name` out of a `DEV_BROADCAST_DEVICEINTERFACE_W`.
///
/// The read is bounded by the structure's own `dbcc_size`: the system allocates
/// exactly that many bytes, and reading past it could touch an unmapped page.
unsafe fn broadcast_interface_name(lparam: isize) -> String {
    let header = &*(lparam as *const DEV_BROADCAST_DEVICEINTERFACE_W);
    let total = header.dbcc_size as usize;
    let offset = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
    if total <= offset {
        return String::new();
    }
    let available_units = (total - offset) / 2;
    let name = (lparam as *const u8).add(offset) as *const u16;
    let mut units: Vec<u16> = Vec::with_capacity(available_units.min(256));
    for index in 0..available_units.min(512) {
        let unit = *name.add(index);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_legacy_garbage() {
        assert_eq!(normalize_com_port("COM11"), "COM11");
        assert_eq!(normalize_com_port("com7"), "COM7");
        assert_eq!(normalize_com_port("COM11\u{0}\u{0}\u{1}ab"), "COM11");
        assert_eq!(normalize_com_port("COM11abc"), "COM11");
        assert_eq!(normalize_com_port(" COM 3 "), "COM3");
        assert_eq!(normalize_com_port(""), "");
        assert_eq!(normalize_com_port("garbage"), "GARBAGE");
    }

    #[test]
    fn port_numbers() {
        assert_eq!(port_number("COM11"), 11);
        assert_eq!(port_number("COM256"), 256);
        assert_eq!(port_number("LPT1"), 0);
    }

    #[test]
    fn extracts_vid_pid() {
        assert_eq!(
            vid_pid_from_hardware_id(r"USB\VID_10C4&PID_EA60&REV_0100"),
            "VID_10C4&PID_EA60"
        );
        assert_eq!(
            vid_pid_from_hardware_id(r"USB\VID_0483&PID_5740"),
            "VID_0483&PID_5740"
        );
        assert_eq!(vid_pid_from_hardware_id(r"ACPI\PNP0501"), "");
    }

    #[test]
    fn serial_detection() {
        assert_eq!(
            serial_from_instance_id(r"USB\VID_10C4&PID_EA60\0001"),
            "0001"
        );
        assert_eq!(serial_from_instance_id(r"USB\VID_10C4&PID_EA60\5&1a2b3c&0&2"), "");
        assert_eq!(serial_from_instance_id(""), "");
    }

    #[test]
    fn device_keys_are_stable() {
        assert_eq!(
            make_device_key("VID_10C4&PID_EA60", "0001", r"USB\VID_10C4&PID_EA60\0001"),
            "VID_10C4&PID_EA60|SN:0001"
        );
        let key = make_device_key("VID_10C4&PID_EA60", "", r"USB\VID_10C4&PID_EA60\5&1&0&2");
        assert!(key.starts_with("VID_10C4&PID_EA60|ID:"));
        assert_eq!(make_device_key("", "", "ROOT\\PORTS\\0000"), "ID:ROOT\\PORTS\\0000");
    }

    #[test]
    fn parses_interface_paths() {
        assert_eq!(
            instance_id_from_interface_path(
                r"\\?\USB#VID_10C4&PID_EA60#0001#{86e0d1e0-8089-11d0-9ce4-08003e301f73}"
            ),
            Some(r"USB\VID_10C4&PID_EA60\0001".to_string())
        );
        assert_eq!(instance_id_from_interface_path("nonsense"), None);
    }

    #[test]
    fn friendly_name_fallback() {
        assert_eq!(
            port_name_from_friendly_name("Silicon Labs CP210x USB to UART Bridge (COM11)"),
            Some("COM11".to_string())
        );
        assert_eq!(port_name_from_friendly_name("Communications Port (COM1)"), Some("COM1".to_string()));
        assert_eq!(port_name_from_friendly_name("No port here"), None);
    }

    #[test]
    fn displays_with_and_without_label() {
        let info = ComPortInfo {
            port: "COM11".into(),
            port_num: 11,
            friendly_name: "CP210x (COM11)".into(),
            description: String::new(),
            manufacturer: String::new(),
            hardware_id: String::new(),
            vid_pid: "VID_10C4&PID_EA60".into(),
            instance_id: String::new(),
            serial: String::new(),
            device_key: String::new(),
            seq: 1,
            last_seen: SystemTime::now(),
        };
        assert_eq!(info.plain_display(), "COM11 — CP210x (COM11)");
        assert_eq!(info.display("Scope"), "[Scope] COM11 — CP210x (COM11)");
        assert_eq!(info.display("  "), "COM11 — CP210x (COM11)");
    }
}
