//! Start Menu application discovery and launch logic for the App tool's
//! `launch` mode (docs/SPEC.md §1).

use std::collections::HashMap;
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows::Win32::System::Threading::{
    CreateProcessW, GetProcessId, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::{powershell, win};

/// Maps lowercase Start Menu app name -> AppID (for `shell:AppsFolder\<AppID>`)
/// or a filesystem path to a `.lnk`/executable.
pub fn get_apps_from_start_menu() -> HashMap<String, String> {
    let (output, status) =
        powershell::execute_command("Get-StartApps | ConvertTo-Csv -NoTypeInformation", 10, None);
    if status == 0 && !output.trim().is_empty() {
        let apps = parse_start_apps_csv(&output);
        if !apps.is_empty() {
            return apps;
        }
    }
    apps_from_shortcuts()
}

fn parse_start_apps_csv(csv_text: &str) -> HashMap<String, String> {
    let mut apps = HashMap::new();
    let mut reader = csv::Reader::from_reader(csv_text.as_bytes());
    let Ok(headers) = reader.headers() else {
        return apps;
    };
    let Some(name_idx) = headers.iter().position(|h| h == "Name") else {
        return apps;
    };
    let Some(appid_idx) = headers.iter().position(|h| h == "AppID") else {
        return apps;
    };
    for record in reader.records().flatten() {
        let name = record.get(name_idx).unwrap_or("").trim();
        let appid = record.get(appid_idx).unwrap_or("").trim();
        if !name.is_empty() && !appid.is_empty() {
            apps.entry(name.to_lowercase())
                .or_insert_with(|| appid.to_string());
        }
    }
    apps
}

/// Scans Start Menu shortcut folders for `.lnk` files as a fallback for `Get-StartApps`.
fn apps_from_shortcuts() -> HashMap<String, String> {
    let mut apps = HashMap::new();
    let program_data =
        std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".to_string());
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let bases = [
        format!(r"{program_data}\Microsoft\Windows\Start Menu\Programs"),
        format!(r"{appdata}\Microsoft\Windows\Start Menu\Programs"),
    ];
    for base in bases {
        let base_path = Path::new(&base);
        if !base_path.is_dir() {
            continue;
        }
        for lnk in find_lnk_files(base_path) {
            if let Some(stem) = lnk.file_stem().and_then(|s| s.to_str()) {
                apps.entry(stem.to_lowercase())
                    .or_insert_with(|| lnk.to_string_lossy().into_owned());
            }
        }
    }
    apps
}

fn find_lnk_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(find_lnk_files(&path));
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            out.push(path);
        }
    }
    out
}

/// Title-cases each whitespace-separated word, mirroring Python's `str.title()`
/// as used for the App tool's response messages.
pub fn title_case(s: &str) -> String {
    s.split(' ')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Start Menu listing from the last lookup. `Get-StartApps` is a
/// PowerShell run of its own — most of a launch's time — and the listing only
/// changes when software is installed, so it is fetched again only when a name
/// is not found in it.
static START_APPS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Fills the Start Menu listing in the background, so the first `App` launch
/// does not wait on `Get-StartApps` (~1.3s, most of it PowerShell start-up).
/// A launch that arrives first blocks on the same lock rather than fetching
/// the listing a second time.
pub fn prefetch_start_apps() {
    std::thread::spawn(|| {
        let mut cached = START_APPS.lock().unwrap_or_else(PoisonError::into_inner);
        if cached.is_none() {
            *cached = Some(get_apps_from_start_menu());
        }
    });
}

/// Finds the Start Menu entry best matching `name`, as `(key, AppID or path)`.
fn find_start_app(name: &str) -> Option<(String, String)> {
    let mut cached = START_APPS.lock().unwrap_or_else(PoisonError::into_inner);
    for refresh in [false, true] {
        if refresh || cached.is_none() {
            *cached = Some(get_apps_from_start_menu());
        }
        let apps = cached.as_ref().expect("filled above");
        let keys: Vec<&str> = apps.keys().map(String::as_str).collect();
        if let Some((key, _)) = crate::fuzzy::extract_one(name, keys, 70.0) {
            let key = key.to_string();
            let target = apps[&key].clone();
            return Some((key, target));
        }
        if refresh {
            break;
        }
    }
    None
}

/// Opens `target` (a file, a shortcut, or a `shell:` item) through the shell,
/// in-process: going through `Start-Process` cost a PowerShell run. Returns the
/// new process id when the shell reports one, which it does not for a packaged
/// app or a launch handed to a running instance.
///
/// In background mode the window is asked to show without activating. Programs
/// are free to ignore that, which is what [`crate::foreground`] is for.
fn shell_open(target: &str) -> Result<Option<u32>, String> {
    let _ = crate::uia::ensure_com_initialized();
    let target = HSTRING::from(target);
    let show = if crate::background::reason().is_some() {
        SW_SHOWNOACTIVATE
    } else {
        SW_SHOWNORMAL
    };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(target.as_ptr()),
        nShow: show.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|error| error.message())?;
        if info.hProcess.is_invalid() {
            return Ok(None);
        }
        let pid = GetProcessId(info.hProcess);
        let _ = CloseHandle(info.hProcess);
        Ok((pid != 0).then_some(pid))
    }
}

/// Starts a program that shows its first window without activating it.
///
/// The process is otherwise what `std::process::Command` starts with its
/// standard streams set to null. That type cannot set the initial show state,
/// without which a browser is in front before anything can be done about it.
pub fn spawn_unactivated(
    executable: &str,
    args: &[String],
    cwd: Option<&str>,
) -> Result<u32, String> {
    let mut command_line = quote_argument(executable, true);
    for arg in args {
        if arg.contains('\0') {
            return Err("an argument contains a NUL character".to_string());
        }
        command_line.push(' ');
        command_line += &quote_argument(arg, false);
    }
    let mut command_line: Vec<u16> = command_line.encode_utf16().chain(Some(0)).collect();
    let executable = HSTRING::from(executable);
    let cwd = cwd.map(HSTRING::from);
    // The server's own streams carry the MCP connection.
    let null_device = File::options()
        .read(true)
        .write(true)
        .open("NUL")
        .map_err(|error| error.to_string())?;
    let stream = HANDLE(null_device.as_raw_handle());
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW | STARTF_USESTDHANDLES,
        wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
        hStdInput: stream,
        hStdOutput: stream,
        hStdError: stream,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    unsafe {
        SetHandleInformation(stream, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
            .map_err(|error| error.message())?;
        CreateProcessW(
            &executable,
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            PROCESS_CREATION_FLAGS(0),
            None,
            cwd.as_ref()
                .map_or(PCWSTR::null(), |cwd| PCWSTR(cwd.as_ptr())),
            &startup,
            &mut process,
        )
        .map_err(|error| error.message())?;
        let _ = CloseHandle(process.hThread);
        let _ = CloseHandle(process.hProcess);
    }
    Ok(process.dwProcessId)
}

/// Quotes one argument the way the C runtime takes a command line apart.
fn quote_argument(arg: &str, always: bool) -> String {
    if !always && !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for character in arg.chars() {
        if character == '\\' {
            backslashes += 1;
        } else {
            // Backslashes mean themselves unless a quote follows them.
            if character == '"' {
                quoted.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = 0;
        }
        quoted.push(character);
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

/// Launches a Start Menu app matching `name` (fuzzy, score_cutoff 70).
/// Returns `(response, status_code, pid, matched_name)`; `pid` is `None` when
/// unknown.
pub fn launch_app(name: &str) -> (String, i32, Option<u32>, String) {
    let Some((matched_key, appid)) = find_start_app(name) else {
        return (
            format!("{} not found in start menu.", title_case(name)),
            1,
            None,
            name.to_string(),
        );
    };
    let target = if Path::new(&appid).exists() || appid.contains('\\') {
        win::resolve_known_folder_guid_path(&appid)
    } else {
        format!("shell:AppsFolder\\{appid}")
    };
    match shell_open(&target) {
        Ok(pid) => (String::new(), 0, pid, matched_key),
        Err(error) => (
            format!("Could not launch {}: {error}", title_case(&matched_key)),
            1,
            None,
            matched_key,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::CommandLineToArgvW;

    #[test]
    fn quoted_arguments_are_taken_apart_the_same() {
        let args = [
            r"C:\Program Files\a.exe",
            "plain",
            "",
            "two words",
            r#"say "hi""#,
            r"ends with \",
            r#"a\\"b"#,
            r"--user-data-dir=C:\some dir\",
        ];
        let line: Vec<String> = args
            .iter()
            .enumerate()
            .map(|(index, arg)| quote_argument(arg, index == 0))
            .collect();
        let line = HSTRING::from(line.join(" "));
        let mut count = 0;
        let parsed: Vec<String> = unsafe {
            let parsed = CommandLineToArgvW(&line, &mut count);
            (0..count as usize)
                .map(|index| (*parsed.add(index)).to_string().unwrap())
                .collect()
        };
        assert_eq!(parsed, args);
    }
}
