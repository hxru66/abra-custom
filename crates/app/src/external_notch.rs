//! External provider: graceful close on switch away, controlled restart on explicit reactivation.
use nacre_core::dock::items::key_of;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

#[derive(Default)]
struct State {
    path: Option<String>,
    last: Option<(bool, bool, Option<String>)>,
    status: String,
    closing: Option<(String, Instant)>,
    closed_path: Option<String>,
    restarting: Option<(String, Instant, bool)>,
}
static STATE: OnceLock<Mutex<State>> = OnceLock::new();
fn config_path() -> PathBuf { crate::paths::config_dir().join("external_notch_path.txt") }
fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        let path = std::fs::read_to_string(config_path()).ok().filter(|p| !p.is_empty());
        Mutex::new(State { path, ..Default::default() })
    })
}
fn path() -> Option<String> { state().lock().unwrap().path.clone() }
pub fn native_enabled() -> bool {
    let s = crate::prefs::get();
    s.notch_enabled && !s.external_notch && state().lock().unwrap().closing.is_none()
}
pub fn hidden_key() -> Option<String> {
    let s = crate::prefs::get();
    if s.external_notch && s.external_notch_hide_deck { path().map(|p| key_of(&p)) } else { None }
}
fn set_status(s: &str) {
    state().lock().unwrap().status = s.to_string();
    nacre_platform::log::line("external_notch", s);
}
pub fn status() -> String {
    let g = state().lock().unwrap();
    if g.status.is_empty() { "Launch".into() } else { g.status.clone() }
}
pub fn configured() -> bool { path().is_some() }
pub fn display_path() -> String {
    path().and_then(|p| Path::new(&p).file_name().map(|n| n.to_string_lossy().chars().take(30).collect()))
        .unwrap_or_else(|| "Browse...".into())
}
fn valid_exe(p: &str) -> bool {
    let p = Path::new(p);
    p.is_absolute() && p.is_file() && p.extension().is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("exe"))
        && std::env::current_exe().ok().is_none_or(|mine| key_of(&mine.to_string_lossy()) != key_of(&p.to_string_lossy()))
}
pub fn set_path(p: &str) {
    if !valid_exe(p) {
        set_status("Invalid executable");
        crate::prefs::broadcast();
        return;
    }
    let saved = std::fs::create_dir_all(crate::paths::config_dir()).and_then(|_| std::fs::write(config_path(), p));
    if saved.is_err() {
        set_status("Save failed");
    } else {
        let mut g = state().lock().unwrap();
        g.path = Some(p.to_string());
        g.status = "Configured".into();
    }
    crate::prefs::broadcast();
}
fn processes() -> Option<Vec<(u32, String)>> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut out = Vec::new();
        if Process32FirstW(snap, &mut entry).is_err() {
            let _ = CloseHandle(snap);
            return None;
        }
        loop {
            let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            out.push((entry.th32ProcessID, String::from_utf16_lossy(&entry.szExeFile[..end])));
            if Process32NextW(snap, &mut entry).is_err() { break; }
        }
        let _ = CloseHandle(snap);
        Some(out)
    }
}
// Exact executable identity for shutdown; never stop processes solely by name,
// or use the Deck's version-normalized app key for this operation.
fn same_exe(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) { return true; }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    }
}

// Compare exact configured executable for the Rail z-order integration.
pub(crate) fn matches_provider_pid(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() { return false; }
    let Some(p) = path() else { return false; };
    nacre_platform::wins::enumerate::exe_path_of_pid(pid)
        .is_some_and(|actual| same_exe(&actual, &p))
}

fn matching_pids(p: &str) -> Option<Vec<u32>> {
    let name = Path::new(p).file_name()?.to_string_lossy();
    Some(processes()?.into_iter()
        .filter(|(pid, exe)| *pid != std::process::id() && exe.eq_ignore_ascii_case(&name))
        .filter_map(|(pid, _)| nacre_platform::wins::enumerate::exe_path_of_pid(pid)
            .filter(|actual| same_exe(actual, p)).map(|_| pid))
        .collect())
}

fn visible_windows(p: &str, pids: &[u32], close: bool) -> usize {
    struct Scan<'a> { path: &'a str, pids: &'a [u32], close: bool, visible: usize }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let scan = &mut *(lp.0 as *mut Scan<'_>);
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if scan.pids.contains(&pid) && nacre_platform::wins::enumerate::exe_path_of_pid(pid)
            .is_some_and(|actual| same_exe(&actual, scan.path)) {
            if IsWindowVisible(hwnd).as_bool() {
                scan.visible += 1;
            }
            if scan.close {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        BOOL(1)
    }
    let mut scan = Scan { path: p, pids, close, visible: 0 };
    unsafe { let _ = EnumWindows(Some(each), LPARAM(&mut scan as *mut _ as isize)); }
    scan.visible
}

pub fn request_close() {
    if let Some(p) = path() {
        match matching_pids(&p) {
            Some(pids) if !pids.is_empty() => {
                {
                    let mut g = state().lock().unwrap();
                    g.closing = Some((p.clone(), Instant::now()));
                    g.closed_path = Some(p.clone());
                }
                visible_windows(&p, &pids, true);
                set_status("Closing...");
            }
            Some(_) => {
                state().lock().unwrap().closing = None;
                set_status("Stopped");
            }
            None => set_status("Process check failed"),
        }
    } else {
        set_status("Select executable first");
    }
    crate::prefs::broadcast();
}

// Timer-driven, no UI-thread sleep. Keep the native notch hidden while
// Layzee still has a visible window, including when normal close is ignored.
pub fn tick() {
    // Newly created external windows can appear after the foreground hook.
    // Repair only a real z-order inversion, without activating the window.
    crate::topmost::keep_external_above_rail();
    let restarting = state().lock().unwrap().restarting.clone();
    if let Some((p, start, forced)) = restarting {
        if !crate::prefs::get().external_notch || !path().is_some_and(|now| same_exe(&now, &p)) {
            state().lock().unwrap().restarting = None;
            return;
        }
        let elapsed = start.elapsed();
        let Some(pids) = matching_pids(&p) else {
            if elapsed >= Duration::from_secs(8) {
                state().lock().unwrap().restarting = None;
                set_status("Process check failed - retry");
                crate::prefs::broadcast();
            }
            return;
        };
        if pids.is_empty() {
            {
                let mut g = state().lock().unwrap();
                g.restarting = None;
                g.closed_path = None;
            }
            launch(Some(p));
            crate::prefs::broadcast();
        } else if !forced && elapsed >= Duration::from_secs(2) {
            // The prior close left Layzee resident (or it ignored WM_CLOSE).
            // Restart only on an explicit user request to activate Layzee.
            let failed = terminate_exact(&p, pids);
            state().lock().unwrap().restarting = Some((p, start, true));
            set_status(if failed { "Restart blocked / access denied" } else { "Restarting..." });
            crate::prefs::broadcast();
        } else if elapsed >= Duration::from_secs(8) {
            state().lock().unwrap().restarting = None;
            set_status("Restart failed - retry");
            crate::prefs::broadcast();
        }
        return;
    }
    let pending = state().lock().unwrap().closing.clone();
    let Some((p, start)) = pending else { return; };
    if crate::prefs::get().external_notch {
        state().lock().unwrap().closing = None;
        return;
    }
    let Some(pids) = matching_pids(&p) else { return; };
    if pids.is_empty() {
        state().lock().unwrap().closing = None;
        set_status("Stopped");
        crate::prefs::broadcast();
    } else if start.elapsed() >= Duration::from_secs(2) {
        if visible_windows(&p, &pids, false) == 0 {
            state().lock().unwrap().closing = None;
            set_status("Still running in tray");
            crate::prefs::broadcast();
        } else if status() != "Still visible - Force stop" {
            set_status("Still visible - Force stop");
            crate::prefs::broadcast();
        }
    }
}

// Recheck the image path using the same process handle that will be
// terminated. Never kill by filename alone or use a broad process-tree kill.
fn terminate_exact(p: &str, pids: Vec<u32>) -> bool {
    let mut failed = false;
    for pid in pids {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, false, pid) else { failed = true; continue; };
            let mut buf = [0u16; 32768];
            let mut len = buf.len() as u32;
            let matches = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok()
                && same_exe(&String::from_utf16_lossy(&buf[..len as usize]), &p);
            if !matches || TerminateProcess(h, 0).is_err() { failed = true; }
            let _ = CloseHandle(h);
        }
    }
    failed
}

pub fn force_stop() {
    if crate::prefs::get().external_notch { return; }
    let Some(p) = path() else { return; };
    let Some(pids) = matching_pids(&p) else { set_status("Process check failed"); crate::prefs::broadcast(); return; };
    let failed = terminate_exact(&p, pids);
    {
        let mut g = state().lock().unwrap();
        g.closing = Some((p.clone(), Instant::now()));
        g.closed_path = Some(p);
    }
    set_status(if failed { "Stop failed / access denied" } else { "Stopping..." });
    crate::prefs::broadcast();
}

pub fn select_provider(mode: u8) {
    if mode == 1 {
        state().lock().unwrap().closing = None;
    } else {
        state().lock().unwrap().restarting = None;
        if configured() { request_close(); }
    }
    crate::prefs::update(|s| {
        s.external_notch = mode == 1;
        s.notch_enabled = mode == 0;
    });
    // Record this explicit selection before queued preference notifications;
    // do not let sync() race the restart or create a second launch.
    let s = crate::prefs::get();
    let p = path();
    state().lock().unwrap().last = Some((s.external_notch, s.external_notch_autostart, p));
    if mode == 1 { launch_now(); }
    crate::prefs::broadcast();
}

pub fn detect_running() {
    let candidates = processes().unwrap_or_default();
    let mut found: Vec<String> = candidates.into_iter()
        .filter(|(_, name)| name.to_ascii_lowercase().contains("layzee"))
        .filter_map(|(pid, _)| nacre_platform::wins::enumerate::exe_path_of_pid(pid))
        .filter(|p| valid_exe(p)).collect();
    found.sort_by_key(|p| key_of(p));
    found.dedup_by(|a,b| key_of(a) == key_of(b));
    if found.len() == 1 { set_path(&found[0]); }
    else {
        set_status(if found.is_empty() { "Not detected" } else { "Browse: multiple apps" });
        crate::prefs::broadcast();
    }
}
fn launch(p: Option<String>) {
    let Some(p) = p else { set_status("Select executable"); return };
    if !valid_exe(&p) { set_status("File missing / invalid"); return; }
    let Some(procs) = processes() else { set_status("Process check failed"); return; };
    let expected = key_of(&p);
    let name = Path::new(&p).file_name().unwrap_or_default().to_string_lossy();
    for (pid, exe) in procs {
        if !exe.eq_ignore_ascii_case(&name) { continue; }
        // If access to a same-named process is denied, prefer no duplicate.
        if nacre_platform::wins::enumerate::exe_path_of_pid(pid).is_none_or(|actual| key_of(&actual) == expected) {
            set_status("Already running");
            return;
        }
    }
    let mut cmd = Command::new(&p);
    if let Some(dir) = Path::new(&p).parent() { cmd.current_dir(dir); }
    match cmd.spawn() {
        Ok(_) => set_status("Started"),
        Err(e) => {
            nacre_platform::log::line("external_notch", &format!("launch failed: {e}"));
            set_status("Launch failed");
        }
    }
}
pub fn launch_now() {
    if !crate::prefs::get().external_notch { return; }
    if state().lock().unwrap().restarting.is_some() { return; }
    let p = path();
    if let Some(ref exe) = p {
        if valid_exe(exe) {
            if let Some(pids) = matching_pids(exe) {
                let was_closed = state().lock().unwrap().closed_path.as_ref().is_some_and(|old| same_exe(old, exe));
                if !pids.is_empty() && (was_closed || visible_windows(exe, &pids, false) == 0) {
                    visible_windows(exe, &pids, true);
                    state().lock().unwrap().restarting = Some((exe.clone(), Instant::now(), false));
                    set_status("Reopening Layzee...");
                    crate::prefs::broadcast();
                    return;
                }
            }
        }
    }
    state().lock().unwrap().closed_path = None;
    launch(p);
    crate::prefs::broadcast();
}
// Only act on a changed provider/path/autostart tuple; unrelated prefs
// updates must never re-launch a program the user deliberately closed.
pub fn sync() {
    let s = crate::prefs::get();
    let p = path();
    let next = (s.external_notch, s.external_notch_autostart, p.clone());
    {
        let mut g = state().lock().unwrap();
        if g.last.as_ref() == Some(&next) { return; }
        g.last = Some(next);
    }
    if s.external_notch && s.external_notch_autostart && state().lock().unwrap().restarting.is_none() {
        launch(p);
        crate::prefs::broadcast();
    }
}
