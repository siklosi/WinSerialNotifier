//! Native Windows 11 toast notifications and toast activation.
//!
//! ## Why there is no COM activator here
//!
//! A win32 program without a package identity can let Windows display toasts
//! once its AppUserModelID is registered, but *activating* a toast needs a
//! transport for the click. The usual suggestion is an out-of-process COM class
//! implementing `INotificationActivationCallback`; in practice that requires
//! marshaling of a non-automation interface across processes, which fails with
//! `E_NOINTERFACE` unless a proxy/stub is registered as well.
//!
//! This application therefore uses **protocol activation**, which the
//! notification platform supports for unpackaged apps and which needs no COM at
//! all: the toast carries `winserialnotifier://open?port=COM11`, Windows starts
//! the registered URI handler (this executable, with the URI as its argument),
//! and the running tray instance receives it through `WM_COPYDATA`. The same
//! URI also works from the Run dialog or a browser, and it activates correctly
//! when the tray application is not running yet.
//!
//! ## AppUserModelID
//!
//! `HKCU\Software\Classes\AppUserModelId\<APP_ID>` with a `DisplayName` and an
//! `IconUri` is what makes the toast appear, show the right name and icon, and
//! list the app in Settings → Notifications.

use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{unbounded, Receiver, Sender};
use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{
    NotificationSetting, ToastNotification, ToastNotificationManager, ToastNotifier,
};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;

use crate::config::{
    exe_path, log_error, log_info, log_warn, registry, ToastDuration, APP_ID, APP_NAME,
};

/// URI scheme used for toast activation and for manual links.
pub const URI_SCHEME: &str = "winserialnotifier";
/// Toast tag group, used to clear this application's toasts from Action Center.
const TOAST_GROUP: &str = "winserialnotifier.ports";
/// Command line switch Windows passes when it starts the URI handler.
pub const TOAST_ACTIVATION_ARG: &str = "-ToastActivated";

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// What the toast should say.
#[derive(Debug, Clone)]
pub struct ToastRequest {
    /// `true` for a port that appeared, `false` for one that disappeared.
    pub arrived: bool,
    pub port: String,
    pub label: String,
    pub friendly_name: String,
    pub vid_pid: String,
    /// Name of the launcher the toast offers, when there is one.
    pub launcher: Option<String>,
    /// `false` renders `<audio silent="true"/>`.
    pub play_sound: bool,
    /// How long the banner stays on screen.
    pub duration: ToastDuration,
}

/// What a toast click (or a `winserialnotifier://` link) asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activation {
    /// `open`, `settings` or empty.
    pub action: String,
    /// Port the toast was about, e.g. `COM11`.
    pub port: String,
}

/// Whether toasts can currently be shown and, if not, why.
#[derive(Debug, Clone)]
pub struct ToastStatus {
    pub available: bool,
    pub reason: String,
}

impl Default for ToastStatus {
    fn default() -> Self {
        Self {
            available: true,
            reason: String::new(),
        }
    }
}

enum ToastCmd {
    Show(Box<ToastRequest>),
    Shutdown,
}

// ---------------------------------------------------------------------------
// Toast text and XML
// ---------------------------------------------------------------------------

/// Escape text for XML content and attribute values.
pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Control characters are not valid XML.
            c if (c as u32) < 0x20 && c != '\t' && c != '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The `winserialnotifier://` link a toast click should open.
pub fn activation_uri(action: &str, port: &str) -> String {
    if port.is_empty() {
        format!("{URI_SCHEME}://{action}")
    } else {
        format!("{URI_SCHEME}://{action}?port={port}")
    }
}

/// Title line of the toast.
pub fn toast_title(request: &ToastRequest) -> String {
    let verb = if request.arrived {
        "connected"
    } else {
        "disconnected"
    };
    let label = request.label.trim();
    if label.is_empty() {
        format!("{} {verb}", request.port)
    } else {
        format!("{label} · {} {verb}", request.port)
    }
}

/// Second and third text lines of the toast.
fn toast_details(request: &ToastRequest) -> (String, String) {
    let friendly = if request.friendly_name.trim().is_empty() {
        if request.arrived {
            "Serial port available".to_string()
        } else {
            "Serial port removed".to_string()
        }
    } else {
        request.friendly_name.trim().to_string()
    };

    let mut facts: Vec<String> = Vec::new();
    let label = request.label.trim();
    if !label.is_empty() && toast_title(request).starts_with(&format!("{label} · ")) {
        // The label already leads the title; do not repeat it.
    } else if !label.is_empty() {
        facts.push(format!("Label: {label}"));
    }
    if !request.vid_pid.trim().is_empty() {
        facts.push(request.vid_pid.trim().to_string());
    }
    if facts.is_empty() {
        facts.push(if request.arrived {
            "Ready to use".to_string()
        } else {
            "No longer available".to_string()
        });
    }
    (friendly, facts.join(" · "))
}

/// Build the toast XML. Pure so it can be unit tested.
pub fn build_toast_xml(request: &ToastRequest) -> String {
    let (second, third) = toast_details(request);
    let open_uri = activation_uri("open", &request.port);
    let settings_uri = activation_uri("settings", &request.port);
    // Clicking the body of a removal toast opens the settings window; on an
    // arrival toast it starts the default launcher.
    let launch = if request.arrived {
        open_uri.clone()
    } else {
        settings_uri.clone()
    };

    let mut xml = String::new();
    xml.push_str("<toast");
    xml.push_str(&format!(" launch=\"{}\"", xml_escape(&launch)));
    xml.push_str(" activationType=\"protocol\"");
    if let Some(duration) = request.duration.xml_attribute() {
        xml.push_str(&format!(" duration=\"{duration}\""));
    }
    xml.push('>');
    xml.push_str("<visual><binding template=\"ToastGeneric\">");
    xml.push_str(&format!("<text>{}</text>", xml_escape(&toast_title(request))));
    xml.push_str(&format!("<text>{}</text>", xml_escape(&second)));
    xml.push_str(&format!("<text>{}</text>", xml_escape(&third)));
    xml.push_str("</binding></visual>");

    if request.arrived {
        if let Some(launcher) = request.launcher.as_deref().map(str::trim) {
            if !launcher.is_empty() {
                xml.push_str("<actions>");
                xml.push_str(&format!(
                    "<action content=\"Open in {}\" arguments=\"{}\" activationType=\"protocol\"/>",
                    xml_escape(launcher),
                    xml_escape(&open_uri)
                ));
                xml.push_str("</actions>");
            }
        }
    }

    if !request.play_sound {
        xml.push_str("<audio silent=\"true\"/>");
    }
    xml.push_str("</toast>");
    xml
}

/// Parse `winserialnotifier://open?port=COM11` (or bare `action=open&port=COM11`).
pub fn parse_activation(arguments: &str) -> Activation {
    let mut activation = Activation::default();
    let mut text = arguments.trim();
    if let Some(rest) = text.strip_prefix(&format!("{URI_SCHEME}://")) {
        text = rest;
    } else if let Some(rest) = text.strip_prefix(&format!("{URI_SCHEME}:")) {
        text = rest.trim_start_matches('/');
    }

    let (action, query) = match text.split_once('?') {
        Some((action, query)) => (action, query),
        None => match text.split_once('&') {
            // Legacy form: "action=open&port=COM11".
            Some(_) => ("", text),
            None => (text, ""),
        },
    };
    if !action.is_empty() {
        activation.action = url_decode(action.trim_end_matches('/'));
    }

    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let value = url_decode(value);
        match key {
            "action" => {
                if activation.action.is_empty() {
                    activation.action = value;
                }
            }
            "port" | "com" => activation.port = value,
            _ => {}
        }
    }
    activation
}

/// `true` when an argument looks like one of our links.
pub fn is_activation_uri(text: &str) -> bool {
    text.trim_start()
        .to_ascii_lowercase()
        .starts_with(&format!("{URI_SCHEME}:"))
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the AppUserModelID, the toast icon and the URI handler for this user.
///
/// Idempotent; safe to call on every start. Stale COM activator entries from
/// earlier versions are removed, because a registered `CustomActivator` makes
/// Windows try COM activation before the protocol handler.
pub fn register_toast_identity() -> Result<(), String> {
    let exe = exe_path();
    let exe_text = exe.display().to_string();

    let aumid_key = format!(r"Software\Classes\AppUserModelId\{APP_ID}");
    registry::write_string(HKEY_CURRENT_USER, &aumid_key, "DisplayName", APP_NAME)
        .map_err(|err| format!("cannot register the toast app id: {err}"))?;
    registry::write_string(HKEY_CURRENT_USER, &aumid_key, "IconUri", &exe_text)
        .map_err(|err| format!("cannot register the toast icon: {err}"))?;
    let _ = registry::write_u32(HKEY_CURRENT_USER, &aumid_key, "ShowInSettings", 1);
    let _ = registry::delete_value(HKEY_CURRENT_USER, &aumid_key, "CustomActivator");

    // URI handler: winserialnotifier://open?port=COM11
    let scheme_key = format!(r"Software\Classes\{URI_SCHEME}");
    registry::write_string(
        HKEY_CURRENT_USER,
        &scheme_key,
        "",
        "URL:WinSerialNotifier serial port link",
    )
    .map_err(|err| format!("cannot register the URI scheme: {err}"))?;
    registry::write_string(HKEY_CURRENT_USER, &scheme_key, "URL Protocol", "")
        .map_err(|err| format!("cannot register the URI scheme: {err}"))?;
    registry::write_string(
        HKEY_CURRENT_USER,
        &format!(r"{scheme_key}\DefaultIcon"),
        "",
        &format!("{exe_text},0"),
    )
    .map_err(|err| format!("cannot register the URI icon: {err}"))?;
    registry::write_string(
        HKEY_CURRENT_USER,
        &format!(r"{scheme_key}\shell\open\command"),
        "",
        &format!("\"{exe_text}\" \"%1\""),
    )
    .map_err(|err| format!("cannot register the URI handler: {err}"))?;

    Ok(())
}

/// Attach the process to the AppUserModelID so it appears in Settings under its
/// own name (also required for the toast icon to resolve).
pub fn set_process_app_id() {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let id = HSTRING::from(APP_ID);
    if let Err(err) = unsafe { SetCurrentProcessExplicitAppUserModelID(&id) } {
        log_warn(format!(
            "SetCurrentProcessExplicitAppUserModelID failed: {err}"
        ));
    }
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

pub struct ToastService {
    tx: Sender<ToastCmd>,
    join: Option<JoinHandle<()>>,
    /// Signalled by the worker when it has left its loop and released COM.
    exit: Receiver<()>,
    status: Arc<Mutex<ToastStatus>>,
}

impl ToastService {
    /// Start the notification worker.
    ///
    /// The worker owns its own COM apartment and its own `ToastNotifier`, so
    /// nothing here is shared with the message loop.
    pub fn start() -> Self {
        let (tx, rx) = unbounded();
        let (exit_tx, exit_rx) = unbounded();
        let status = Arc::new(Mutex::new(ToastStatus::default()));
        let worker_status = Arc::clone(&status);

        let join = thread::Builder::new()
            .name("wsn-toast-worker".to_string())
            .spawn(move || toast_worker(rx, worker_status, exit_tx))
            .expect("cannot spawn toast worker thread");

        Self {
            tx,
            join: Some(join),
            exit: exit_rx,
            status,
        }
    }

    pub fn show(&self, request: ToastRequest) {
        let _ = self.tx.send(ToastCmd::Show(Box::new(request)));
    }


    pub fn status(&self) -> ToastStatus {
        match self.status.lock() {
            Ok(status) => status.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Stop the worker, waiting at most [`SHUTDOWN_TIMEOUT`].
    ///
    /// A plain `join()` can block forever if COM refuses to tear down the
    /// notifier, and a tray application that cannot exit is worse than one that
    /// leaves a thread behind while the process ends. The handle is detached
    /// rather than waited on indefinitely.
    pub fn stop(&mut self) {
        if self.join.is_none() {
            return;
        }
        let _ = self.tx.send(ToastCmd::Shutdown);
        match self.exit.recv_timeout(SHUTDOWN_TIMEOUT) {
            Ok(()) => log_info("notification worker stopped"),
            Err(_) => log_warn(
                "the notification worker did not stop in time; leaving it to process exit",
            ),
        }
        self.join = None;
    }
}

impl Drop for ToastService {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How long shutdown waits for a helper thread before detaching it.
pub const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn toast_worker(rx: Receiver<ToastCmd>, status: Arc<Mutex<ToastStatus>>, exit: Sender<()>) {
    // WinRT needs an initialized apartment; MTA is enough for showing toasts.
    unsafe {
        if let Err(err) = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        )
        .ok()
        {
            log_error(format!("CoInitializeEx failed in the toast worker: {err}"));
        }
    }

    let mut notifier = create_notifier(&status);
    // A toast that Windows cannot give the requested length is dismissed early;
    // this keeps the worker responsive while waiting for that deadline.
    let mut dismiss: Option<(std::time::Instant, ToastNotification)> = None;

    loop {
        if let Some((due, toast)) = dismiss.as_ref() {
            if std::time::Instant::now() >= *due {
                if let Some(notifier) = notifier.as_ref() {
                    let _ = notifier.Hide(toast);
                }
                dismiss = None;
            }
        }

        let timeout = if dismiss.is_some() {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(600)
        };
        let command = match rx.recv_timeout(timeout) {
            Ok(command) => command,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        match command {
            ToastCmd::Show(request) => {
                if notifier.is_none() {
                    notifier = create_notifier(&status);
                }
                if let Some(active) = notifier.as_ref() {
                    if let Some(toast) = show_toast(active, &request) {
                        dismiss = request
                            .duration
                            .dismiss_after()
                            .map(|after| (std::time::Instant::now() + after, toast));
                    }
                }
            }

            ToastCmd::Shutdown => break,
        }
    }

    // Release the WinRT objects *inside* the apartment, then leave COM.
    drop(dismiss.take());
    drop(notifier);
    unsafe { windows::Win32::System::Com::CoUninitialize() };
    let _ = exit.send(());
}
/// Remove this application's notifications from the Windows Notification
/// Center (`Win+N`), returning how many were queued.
///
/// `ClearWithId` names the application explicitly instead of relying on the
/// process AUMID and on every toast having been tagged with a group, which is
/// why an earlier `RemoveGroup` version silently did nothing.
///
/// The caller must be on a thread with an initialised COM apartment.
pub fn clear_notification_center() -> Result<usize, String> {
    let history = ToastNotificationManager::History()
        .map_err(|err| format!("cannot open the notification history: {err}"))?;
    let app_id = HSTRING::from(APP_ID);
    let before = history
        .GetHistoryWithId(&app_id)
        .and_then(|items| items.Size())
        .unwrap_or(0);
    history
        .ClearWithId(&app_id)
        .map_err(|err| format!("cannot clear the Notification Center: {err}"))?;
    Ok(before as usize)
}

fn create_notifier(status: &Arc<Mutex<ToastStatus>>) -> Option<ToastNotifier> {
    // Give the shell a moment on a cold start; notification registration is
    // per-session and occasionally not ready immediately.
    let mut last_error = String::new();
    for attempt in 0..5 {
        let app_id = HSTRING::from(APP_ID);
        match ToastNotificationManager::CreateToastNotifierWithId(&app_id) {
            Ok(notifier) => {
                let (available, reason) = match notifier.Setting() {
                    Ok(NotificationSetting::Enabled) => (true, String::new()),
                    Ok(NotificationSetting::DisabledForApplication) => (
                        false,
                        "notifications for WinSerialNotifier are turned off in Windows Settings"
                            .to_string(),
                    ),
                    Ok(NotificationSetting::DisabledForUser) => (
                        false,
                        "notifications are turned off for this user in Windows Settings".to_string(),
                    ),
                    Ok(NotificationSetting::DisabledByGroupPolicy) => (
                        false,
                        "notifications are disabled by group policy".to_string(),
                    ),
                    Ok(_) => (true, String::new()),
                    Err(err) => {
                        // ERROR_NOT_FOUND: the shell only learns about an
                        // AppUserModelID when it first shows a toast for it, so
                        // this is expected on the very first run.
                        if err.code().0 as u32 != 0x8007_0490 {
                            log_warn(format!("cannot read the notification setting: {err}"));
                        }
                        (true, String::new())
                    }
                };
                if !available {
                    log_warn(format!("toasts unavailable: {reason}"));
                } else {
                    log_info("toast notifier ready");
                }
                if let Ok(mut guard) = status.lock() {
                    *guard = ToastStatus {
                        available,
                        reason: reason.clone(),
                    };
                }
                return Some(notifier);
            }
            Err(err) => {
                last_error = err.message();
                if attempt < 4 {
                    thread::sleep(Duration::from_millis(120));
                }
            }
        }
    }
    log_error(format!(
        "cannot create the toast notifier: {last_error}; falling back to tray balloons"
    ));
    if let Ok(mut guard) = status.lock() {
        *guard = ToastStatus {
            available: false,
            reason: format!("the notification system is unavailable ({last_error})"),
        };
    }
    None
}

fn show_toast(notifier: &ToastNotifier, request: &ToastRequest) -> Option<ToastNotification> {
    let xml_text = build_toast_xml(request);
    let document = match XmlDocument::new().and_then(|document| {
        document.LoadXml(&HSTRING::from(xml_text.as_str()))?;
        Ok(document)
    }) {
        Ok(document) => document,
        Err(err) => {
            log_error(format!("cannot build the toast XML: {err}"));
            return None;
        }
    };

    let toast = match ToastNotification::CreateToastNotification(&document) {
        Ok(toast) => toast,
        Err(err) => {
            log_error(format!("cannot create the toast: {err}"));
            return None;
        }
    };

    let _ = toast.SetTag(&HSTRING::from(request.port.as_str()));
    let _ = toast.SetGroup(&HSTRING::from(TOAST_GROUP));

    match notifier.Show(&toast) {
        Ok(()) => {
            log_info(format!("toast shown: {}", toast_title(request)));
            Some(toast)
        }
        Err(err) => {
            log_error(format!("cannot show the toast: {err}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrived() -> ToastRequest {
        ToastRequest {
            arrived: true,
            port: "COM11".into(),
            label: "Bench scope".into(),
            friendly_name: "CP210x USB to UART Bridge (COM11)".into(),
            vid_pid: "VID_10C4&PID_EA60".into(),
            launcher: Some("Windows Terminal".into()),
            play_sound: true,
            duration: ToastDuration::Short,
        }
    }

    #[test]
    fn title_uses_label_when_present() {
        assert_eq!(toast_title(&arrived()), "Bench scope · COM11 connected");
        let mut plain = arrived();
        plain.label = String::new();
        assert_eq!(toast_title(&plain), "COM11 connected");
    }

    #[test]
    fn xml_escapes_hostile_text() {
        assert_eq!(xml_escape("a&b<c>d\"e'f"), "a&amp;b&lt;c&gt;d&quot;e&apos;f");
    }

    #[test]
    fn xml_contains_title_details_and_action() {
        let xml = build_toast_xml(&arrived());
        assert!(xml.contains("<text>Bench scope · COM11 connected</text>"));
        assert!(xml.contains("CP210x USB to UART Bridge (COM11)"));
        assert!(xml.contains("VID_10C4&amp;PID_EA60"));
        assert!(xml.contains("Open in Windows Terminal"));
        assert!(xml.contains("activationType=\"protocol\""));
        assert!(xml.contains("launch=\"winserialnotifier://open?port=COM11\""));
        assert!(!xml.contains("audio"));
        assert!(xml.starts_with("<toast"));
        assert!(xml.ends_with("</toast>"));
    }

    #[test]
    fn long_duration_is_requested_when_configured() {
        let mut request = arrived();
        request.duration = ToastDuration::Long;
        let xml = build_toast_xml(&request);
        assert!(xml.contains("duration=\"long\""), "{xml}");
        assert!(!build_toast_xml(&arrived()).contains("duration="));
    }

    #[test]
    fn silent_toggle_is_respected() {
        let mut request = arrived();
        request.play_sound = false;
        assert!(build_toast_xml(&request).contains("<audio silent=\"true\"/>"));
    }

    #[test]
    fn removal_toast_opens_settings() {
        let mut request = arrived();
        request.arrived = false;
        let xml = build_toast_xml(&request);
        assert!(xml.contains("COM11 disconnected"));
        assert!(!xml.contains("<actions>"));
        assert!(xml.contains("winserialnotifier://settings?port=COM11"));
    }

    #[test]
    fn parses_uri_activation() {
        let activation = parse_activation("winserialnotifier://open?port=COM11");
        assert_eq!(activation.action, "open");
        assert_eq!(activation.port, "COM11");

        let settings = parse_activation("winserialnotifier://settings");
        assert_eq!(settings.action, "settings");
        assert!(settings.port.is_empty());
    }

    #[test]
    fn parses_legacy_argument_form() {
        let activation = parse_activation("action=open&port=COM11");
        assert_eq!(activation.action, "open");
        assert_eq!(activation.port, "COM11");
        assert_eq!(parse_activation(""), Activation::default());
    }

    #[test]
    fn decodes_escapes_in_uri() {
        let activation = parse_activation("winserialnotifier://open?port=COM%2011");
        assert_eq!(activation.port, "COM 11");
    }

    #[test]
    fn recognises_our_scheme() {
        assert!(is_activation_uri("winserialnotifier://open?port=COM3"));
        assert!(is_activation_uri("WinSerialNotifier://open"));
        assert!(!is_activation_uri("--tray"));
        assert!(!is_activation_uri(r"C:\path\app.exe"));
    }

    #[test]
    fn activation_uris_round_trip() {
        assert_eq!(activation_uri("open", "COM11"), "winserialnotifier://open?port=COM11");
        assert_eq!(activation_uri("settings", ""), "winserialnotifier://settings");
    }
}
