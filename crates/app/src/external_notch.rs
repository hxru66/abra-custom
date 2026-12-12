//! External provider: no bundling, injection, or termination of third-party processes.
use nacre_core::dock::items::key_of;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

#[derive(Default)]
struct State {
    path: Option<String>,
    last: Option<(bool, bool, Option<String>)>,
    status: String,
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
    s.notch_enabled && !s.external_notch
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
    if crate::prefs::get().external_notch {
        launch(path());
        crate::prefs::broadcast();
    }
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
    if s.external_notch && s.external_notch_autostart {
        launch(p);
        crate::prefs::broadcast();
    }
}
