//! Launching external programs for a port, template expansion, the Windows
//! clipboard and shell helpers.
//!
//! Argument templates are expanded **per token**: the template is split with
//! Windows command line quoting rules first, each token's variables are
//! substituted, and every token is then handed to `Command::arg`, which applies
//! the correct `CreateProcess` quoting. A device label containing spaces, quotes
//! or `&` can therefore never break out of its argument.

use std::process::Command;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::config::{log_error, log_info, Launcher};
use crate::device_monitor::ComPortInfo;

/// The `CF_UNICODETEXT` clipboard format.
const CF_UNICODETEXT: u32 = 13;

/// Everything a launcher template can refer to.
#[derive(Debug, Clone)]
pub struct PortContext {
    pub port: String,
    pub port_num: u32,
    pub label: String,
    pub friendly_name: String,
    pub vid_pid: String,
    pub device_key: String,
    /// Baud rate for this port, from its per-device settings or the default.
    pub baud: u32,
    /// `label — COM11`, or just `COM11` when no label is set. Avoids the
    /// "leading space" that `{label} {port}` produces for unlabelled ports.
    pub title: String,
}

impl PortContext {
    pub fn new(info: &ComPortInfo, label: &str, baud: u32) -> Self {
        let label = label.trim().to_string();
        let title = if label.is_empty() {
            info.port.clone()
        } else {
            format!("{label} — {}", info.port)
        };
        Self {
            port: info.port.clone(),
            port_num: info.port_num,
            label,
            friendly_name: info.friendly_name.clone(),
            vid_pid: info.vid_pid.clone(),
            device_key: info.device_key.clone(),
            baud: if baud == 0 { 115_200 } else { baud },
            title,
        }
    }
}

/// Split an argument template the way Windows splits a command line.
///
/// * whitespace separates arguments,
/// * `"..."` groups whitespace (and keeps the quoted text as one argument),
/// * `\"` inserts a literal quote,
/// * a quote that is never closed is treated as if it were closed at the end.
pub fn tokenize(template: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_content = false;
    let mut chars = template.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_content = true;
            }
            '\\' if in_quotes && chars.peek() == Some(&'"') => {
                chars.next();
                current.push('"');
                has_content = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_content {
                    tokens.push(std::mem::take(&mut current));
                    has_content = false;
                }
            }
            c => {
                current.push(c);
                has_content = true;
            }
        }
    }
    if has_content {
        tokens.push(current);
    }
    tokens
}

/// Replace `{variables}` in one token. Unknown placeholders are left alone so a
/// PowerShell script block in a template survives untouched.
pub fn expand(template: &str, ctx: &PortContext) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find('}') else {
            out.push_str(after);
            return out;
        };
        let name = &after[1..end];
        match name {
            "port" => out.push_str(&ctx.port),
            "port_num" => out.push_str(&ctx.port_num.to_string()),
            "label" => out.push_str(&ctx.label),
            "friendly_name" => out.push_str(&ctx.friendly_name),
            "vid_pid" => out.push_str(&ctx.vid_pid),
            "device_key" => out.push_str(&ctx.device_key),
            "title" => out.push_str(&ctx.title),
            "baud" => out.push_str(&ctx.baud.to_string()),
            _ => out.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Expand a full argument template into a vector of ready-to-use arguments.
pub fn expand_arguments(template: &str, ctx: &PortContext) -> Vec<String> {
    if template.trim().is_empty() {
        return Vec::new();
    }
    tokenize(template)
        .into_iter()
        .map(|token| expand(&token, ctx))
        .collect()
}

/// Resolve a configured executable to a path we can hand to `CreateProcess`.
///
/// A bare command name (`wt.exe`, `putty`) is looked up in `PATH` and in the
/// per-user `WindowsApps` folder, which is where App Execution Aliases such as
/// Windows Terminal live. Missing programs are reported here, before spawning,
/// so the error names the file that could not be found.
pub fn resolve_program(program: &str) -> Result<std::path::PathBuf, String> {
    use std::path::Path as StdPath;

    let program = program.trim().trim_matches('"');
    if program.is_empty() {
        return Err("no executable configured".to_string());
    }

    let direct = StdPath::new(program);
    if program.contains('\\') || program.contains('/') {
        return if direct.is_file() {
            Ok(direct.to_path_buf())
        } else {
            Err(format!("“{program}” does not exist"))
        };
    }

    let mut directories: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        directories.push(std::path::Path::new(&local).join("Microsoft").join("WindowsApps"));
    }

    let mut names = vec![program.to_string()];
    if !program.contains('.') {
        for extension in ["exe", "cmd", "bat", "com"] {
            names.push(format!("{program}.{extension}"));
        }
    }

    for directory in &directories {
        for name in &names {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    // Not found anywhere: let Windows have the final word (it may still resolve
    // the name), but say so in the log.
    crate::config::log_warn(format!(
        "“{program}” was not found in PATH or WindowsApps; letting Windows try"
    ));
    Ok(direct.to_path_buf())
}

/// Start a launcher for a port. Returns the child process id.
pub fn launch(launcher: &Launcher, ctx: &PortContext) -> Result<u32, String> {
    let program = launcher.path.trim().trim_matches('"');
    if program.is_empty() {
        return Err(format!(
            "“{}” has no executable configured",
            launcher.name.trim()
        ));
    }
    let resolved = resolve_program(program).map_err(|err| {
        let message = format!("cannot start “{}”: {err}", launcher.name.trim());
        log_error(&message);
        message
    })?;
    let args = expand_arguments(&launcher.args, ctx);
    let env_port = ctx.port.clone();

    let mut command = Command::new(&resolved);
    // The child's standard handles are deliberately *not* redirected: a console
    // program started from this GUI process must get a real console (Windows
    // allocates one), otherwise `pwsh -NoExit` sees a NUL stdin, treats itself
    // as non-interactive and closes its window immediately.
    command
        .args(&args)
        .env("WSN_PORT", &env_port)
        .env("WSN_PORT_NUM", ctx.port_num.to_string())
        .env("WSN_LABEL", &ctx.label)
        .env("WSN_FRIENDLY_NAME", &ctx.friendly_name);

    if !launcher.workdir.trim().is_empty() {
        command.current_dir(launcher.workdir.trim());
    }

    log_info(format!(
        "launching “{}”: {} {:?}",
        launcher.name.trim(),
        resolved.display(),
        args
    ));

    match command.spawn() {
        Ok(child) => {
            let pid = child.id();
            log_info(format!("launched pid {pid}"));
            Ok(pid)
        }
        Err(err) => {
            let message = format!(
                "cannot start “{}” ({}): {err}",
                launcher.name.trim(),
                resolved.display()
            );
            log_error(&message);
            Err(message)
        }
    }
}

/// Put `text` on the clipboard. The clipboard is a shared resource, so opening
/// it is retried a few times before giving up.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;

    let mut opened = false;
    for _ in 0..10 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !opened {
        return Err("the clipboard is busy, try again".to_string());
    }

    let result = (|| -> Result<(), String> {
        unsafe { EmptyClipboard() }.map_err(|err| err.message())?;
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }
            .map_err(|err| format!("cannot allocate clipboard memory: {}", err.message()))?;
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err("cannot lock clipboard memory".to_string());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(units.as_ptr() as *const u8, pointer as *mut u8, bytes);
        }
        let _ = unsafe { GlobalUnlock(handle) };
        // Ownership transfers to the clipboard on success.
        unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0))) }
            .map_err(|err| format!("cannot set clipboard data: {}", err.message()))?;
        Ok(())
    })();

    let _ = unsafe { CloseClipboard() };
    result
}

/// Open a file, folder or URL with the user's default handler.
pub fn open_with_shell(target: &str) -> Result<(), String> {
    let operation = wide("open");
    let file = wide(target);
    let result = unsafe {
        ShellExecuteW(
            Some(HWND::default()),
            PCWSTR(operation.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value <= 32 on failure.
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!(
            "cannot open “{target}” (shell error {})",
            result.0 as isize
        ))
    }
}

/// Read the clipboard back (test only), so the copy path can be verified.
#[cfg(test)]
fn read_clipboard_for_test() -> Option<String> {
    use windows::Win32::System::DataExchange::{GetClipboardData, IsClipboardFormatAvailable};

    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return None;
        }
        if OpenClipboard(None).is_err() {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let pointer = GlobalLock(windows::Win32::Foundation::HGLOBAL(handle.0));
        if pointer.is_null() {
            let _ = CloseClipboard();
            return None;
        }
        let mut units: Vec<u16> = Vec::new();
        let mut index = 0;
        loop {
            let unit = *(pointer as *const u16).add(index);
            if unit == 0 {
                break;
            }
            units.push(unit);
            index += 1;
        }
        let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(handle.0));
        let _ = CloseClipboard();
        Some(String::from_utf16_lossy(&units))
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> PortContext {
        PortContext {
            port: "COM11".into(),
            port_num: 11,
            label: "Bench scope".into(),
            friendly_name: "CP210x USB to UART Bridge (COM11)".into(),
            vid_pid: "VID_10C4&PID_EA60".into(),
            device_key: "VID_10C4&PID_EA60|SN:0001".into(),
            title: "Bench scope — COM11".into(),
            baud: 115_200,
        }
    }

    #[test]
    fn tokenizes_plain_arguments() {
        assert_eq!(tokenize("-serial COM3 -sercfg 115200"), vec!["-serial", "COM3", "-sercfg", "115200"]);
    }

    #[test]
    fn tokenizes_quoted_arguments() {
        assert_eq!(
            tokenize(r#"new-tab --title "My Port" pwsh -Command "$p = 1""#),
            vec!["new-tab", "--title", "My Port", "pwsh", "-Command", "$p = 1"]
        );
    }

    #[test]
    fn tokenizer_is_forgiving_with_unbalanced_quotes() {
        assert_eq!(tokenize("a \"b c"), vec!["a", "b c"]);
        assert_eq!(tokenize("   "), Vec::<String>::new());
    }

    #[test]
    fn escapes_quotes_inside_quotes() {
        assert_eq!(tokenize(r#"-d "say \"hi\"""#), vec!["-d", "say \"hi\""]);
    }

    #[test]
    fn expands_every_variable() {
        let c = ctx();
        assert_eq!(expand("{port}", &c), "COM11");
        assert_eq!(expand("#{port_num}", &c), "#11");
        assert_eq!(expand("[{label}]", &c), "[Bench scope]");
        assert_eq!(expand("{friendly_name}", &c), "CP210x USB to UART Bridge (COM11)");
        assert_eq!(expand("{vid_pid}", &c), "VID_10C4&PID_EA60");
        assert_eq!(expand("{title}", &c), "Bench scope — COM11");
        assert_eq!(expand("{baud}", &c), "115200");
    }

    #[test]
    fn leaves_unknown_placeholders_alone() {
        let c = ctx();
        assert_eq!(expand("$x = @{a=1}; {port}", &c), "$x = @{a=1}; COM11");
        assert_eq!(expand("trailing {", &c), "trailing {");
    }

    #[test]
    fn substituted_spaces_stay_in_one_argument() {
        let c = ctx();
        let args = expand_arguments("--label {label} {port}", &c);
        assert_eq!(args, vec!["--label", "Bench scope", "COM11"]);
    }

    #[test]
    fn expansion_happens_per_token_not_per_string() {
        let c = ctx();
        // A quoted variable keeps the whole quoted text together.
        let args = expand_arguments(r#"-Command "select {port}""#, &c);
        assert_eq!(args, vec!["-Command", "select COM11"]);
    }

    #[test]
    fn empty_template_has_no_arguments() {
        assert!(expand_arguments("   ", &ctx()).is_empty());
    }

    #[test]
    fn starts_a_real_process() {
        let launcher = Launcher {
            id: "test".into(),
            name: "Exit".into(),
            path: "cmd.exe".into(),
            args: "/c exit 0".into(),
            workdir: String::new(),
            default_on_toast: false,
            enabled: true,
        };
        let pid = launch(&launcher, &ctx()).expect("cmd.exe should start");
        assert!(pid > 0);
    }

    #[test]
    fn missing_executable_is_reported() {
        let launcher = Launcher {
            id: "test".into(),
            name: "Nope".into(),
            path: r"C:\definitely\not\here\nope.exe".into(),
            args: String::new(),
            workdir: String::new(),
            default_on_toast: false,
            enabled: true,
        };
        let error = launch(&launcher, &ctx()).expect_err("the launch must fail");
        assert!(error.contains("Nope"), "{error}");
        assert!(error.contains("nope.exe"), "{error}");
    }

    #[test]
    fn empty_program_is_rejected_before_spawning() {
        let launcher = Launcher {
            id: "test".into(),
            name: "Empty".into(),
            path: "   ".into(),
            ..Default::default()
        };
        assert!(launch(&launcher, &ctx()).is_err());
    }

    #[test]
    fn resolves_commands_through_path_and_windows_apps() {
        // cmd.exe is always on PATH.
        let resolved = resolve_program("cmd.exe").expect("cmd.exe must resolve");
        assert!(resolved.is_file(), "{}", resolved.display());

        // An explicit path that does not exist is reported by name.
        let missing = resolve_program(r"C:\definitely\not\here\nope.exe").unwrap_err();
        assert!(missing.contains("nope.exe"), "{missing}");
    }

    #[test]
    fn clipboard_round_trip() {
        match copy_to_clipboard("COM13 WinSerialNotifier") {
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(80));
                match read_clipboard_for_test() {
                    Some(text) => assert_eq!(text, "COM13 WinSerialNotifier"),
                    None => eprintln!("clipboard unreadable in this session; skipped"),
                }
            }
            // Locked or denied clipboard (headless/restricted session): the
            // error path is what matters here.
            Err(message) => eprintln!("clipboard unavailable ({message}); skipped"),
        }
    }
}
