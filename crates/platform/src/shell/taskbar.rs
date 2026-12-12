use nacre_core::marker::{Marker, Rect};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use windows::core::{w, BOOL};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABM_GETSTATE, ABM_GETTASKBARPOS, ABM_SETSTATE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    SetWindowPos, ShowWindow, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOW, WINEVENT_OUTOFCONTEXT,
};

const PRIMARY_CLASS: &str = "Shell_TrayWnd";
const SECONDARY_CLASS: &str = "Shell_SecondaryTrayWnd";
const PARK_X: i32 = -10000;
const ABS_AUTOHIDE: i32 = 1;
const ABS_ALWAYSONTOP: i32 = 2;

static HIDDEN: AtomicBool = AtomicBool::new(false);

struct Active {
    marker: Marker,
    path: PathBuf,
    guard_ready: bool,
}
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);
static HOOKS: Mutex<Vec<isize>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_hidden() -> bool {
    HIDDEN.load(Ordering::Relaxed)
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn primary() -> Option<HWND> {
    unsafe { FindWindowW(w!("Shell_TrayWnd"), None).ok() }
}

fn secondaries() -> Vec<HWND> {
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<HWND>);
        if class_of(hwnd) == SECONDARY_CLASS {
            out.push(hwnd);
        }
        BOOL(1)
    }
    let mut out: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut Vec<HWND> as isize));
    }
    out
}

fn rect_of(h: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(h, &mut r).ok()? };
    Some(Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
}

fn abm_data(h: HWND) -> APPBARDATA {
    APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: h, ..Default::default() }
}

fn abm_get_state(h: HWND) -> i32 {
    let mut d = abm_data(h);
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut d) as i32 }
}

fn abm_set_state(h: HWND, state: i32) {
    let mut d = abm_data(h);
    d.lParam = LPARAM(state as isize);
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut d);
    }
}

fn abm_taskbar_pos(h: HWND) -> Option<Rect> {
    let mut d = abm_data(h);
    if unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut d) } == 0 {
        return None;
    }
    Some(Rect { left: d.rc.left, top: d.rc.top, right: d.rc.right, bottom: d.rc.bottom })
}

fn is_parked(h: HWND) -> bool {
    unsafe { !IsWindowVisible(h).as_bool() }
}

fn park(h: HWND) {
    unsafe {
        let _ = ShowWindow(h, SW_HIDE);
        let _ = SetWindowPos(h, None, PARK_X, PARK_X, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn place_and_show(h: HWND, rect: Option<Rect>) {
    unsafe {
        if let Some(r) = rect {
            let _ = SetWindowPos(h, None, r.left, r.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        let _ = ShowWindow(h, SW_SHOW);
    }
}

pub fn read_marker(path: &Path) -> Option<Marker> {
    Marker::parse(&std::fs::read_to_string(path).ok()?)
}

fn write_marker(path: &Path, m: &Marker) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(m.serialize().as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

pub fn marker_exists(path: &Path) -> bool {
    path.exists()
}

// Only undo the bit ABRA added, and only on the same Explorer window.
// Used both by the running app and the out-of-process recovery guard.
fn restore_tray_layer(layer: Option<(isize, u32)>) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW, GWL_EXSTYLE, WS_EX_LAYERED, SetLayeredWindowAttributes, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOMOVE};
    let Some((raw, expected_pid)) = layer else { return true; };
    let Some(h) = primary() else { return true; };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
    if h.0 as isize != raw || pid != expected_pid || pid == 0 { return true; }
    unsafe {
        let style = GetWindowLongW(h, GWL_EXSTYLE);
        if style as u32 & WS_EX_LAYERED.0 == 0 { return true; }
        // Restore opacity even if removing the style fails.
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
        SetWindowLongW(h, GWL_EXSTYLE, style & !(WS_EX_LAYERED.0 as i32));
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 == 0
    }
}

pub fn restore_marker(m: &Marker) -> bool {
    let Some(p) = primary() else { return false };
    HIDDEN.store(false, Ordering::Relaxed);
    let layer_ok = restore_tray_layer(m.tray_layer);
    abm_set_state(p, if m.abstate >= 0 { m.abstate } else { ABS_ALWAYSONTOP });
    place_and_show(p, m.primary);
    let mut ok = layer_ok && unsafe { IsWindowVisible(p).as_bool() } && rect_of(p).is_some_and(|r| r.is_placed());
    let mons = crate::monitors::list();
    let mut taken: Vec<nacre_core::display::Area> = Vec::new();
    for s in secondaries() {
        let size = rect_of(s).map(|r| (r.right - r.left, r.bottom - r.top)).unwrap_or((0, 0));
        let home = secondary_home(m.secondary_rect(s.0 as isize), size, &mons, &taken);
        if let Some((x, y)) = home {
            if let Some(mon) = nacre_core::display::at_point(&mons, x + size.0 / 2, y + size.1 / 2) {
                taken.push(mon.area);
            }
        }
        place_and_show(s, home.map(|(x, y)| Rect { left: x, top: y, right: x + size.0, bottom: y + size.1 }));
        ok &= unsafe { IsWindowVisible(s).as_bool() } && rect_of(s).is_some_and(|r| r.is_placed());
    }
    ok
}

fn secondary_home(saved: Option<Rect>, size: (i32, i32), mons: &[nacre_core::display::Monitor], taken: &[nacre_core::display::Area]) -> Option<(i32, i32)> {
    let others = || mons.iter().filter(|m| !m.primary && !taken.contains(&m.area));
    if let Some(r) = saved.filter(|r| r.is_placed()) {
        let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        if others().any(|m| m.area.contains(cx, cy)) {
            return Some((r.left, r.top));
        }
    }
    others().next().map(|m| (m.area.x, m.area.bottom() - size.1.max(0)))
}

#[cfg(test)]
mod home_tests {
    use super::*;
    use nacre_core::display::{Area, Monitor};

    fn mon(x: i32, w: i32, primary: bool) -> Monitor {
        Monitor { area: Area::new(x, 0, w, 1080), work: Area::new(x, 0, w, 1080), dpi: 96, primary }
    }

    #[test]
    fn saved_position_on_a_live_screen_is_kept() {
        let mons = [mon(0, 1920, true), mon(1920, 1920, false)];
        let saved = Rect { left: 1920, top: 1032, right: 3840, bottom: 1080 };
        assert_eq!(secondary_home(Some(saved), (1920, 48), &mons, &[]), Some((1920, 1032)));
    }

    #[test]
    fn bar_without_saved_position_goes_to_bottom_of_a_free_screen() {
        let mons = [mon(0, 1920, true), mon(1920, 1280, false), mon(-1280, 1280, false)];
        assert_eq!(secondary_home(None, (1280, 48), &mons, &[]), Some((1920, 1032)));
        assert_eq!(secondary_home(None, (1280, 48), &mons, &[Area::new(1920, 0, 1280, 1080)]), Some((-1280, 1032)));
    }

    #[test]
    fn stale_position_from_an_unplugged_screen_is_moved() {
        let mons = [mon(0, 1920, true), mon(1920, 1920, false)];
        let saved = Rect { left: -1920, top: 1032, right: 0, bottom: 1080 };
        assert_eq!(secondary_home(Some(saved), (1920, 48), &mons, &[]), Some((1920, 1032)));
        assert_eq!(secondary_home(Some(saved), (1920, 48), &[mon(0, 1920, true)], &[]), None);
    }
}

pub fn recover_leftover(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    let m = read_marker(path).unwrap_or_else(|| Marker::new(-1, 0));
    if m.pid != 0 && m.pid != std::process::id() && crate::process::is_same_program(m.pid) {
        crate::log::line("taskbar", "marker dimiliki proses Nacre lain yang masih hidup; tidak disentuh");
        return false;
    }
    let ok = restore_marker(&m);
    if ok {
        let _ = std::fs::remove_file(path);
    }
    crate::log::line("taskbar", &format!("recover_leftover ok={ok}"));
    ok
}

pub fn hide(marker_path: &Path, guard_exe: &Path) -> Result<(), String> {
    if is_hidden() {
        reassert();
        return Ok(());
    }
    if marker_path.exists() && !recover_leftover(marker_path) {
        let owner = read_marker(marker_path).map(|m| m.pid).unwrap_or(0);
        if owner != 0 && owner != std::process::id() && crate::process::is_same_program(owner) {
            return Err("taskbar sedang dipegang ABRA lain".into());
        }
        crate::log::line("taskbar", "sisa sesi lama tidak bisa dipulihkan; diganti sesi baru");
        let _ = std::fs::remove_file(marker_path);
    }
    let p = primary().ok_or("taskbar tidak ditemukan")?;
    let pid = std::process::id();

    let mut m = Marker::new(abm_get_state(p), pid);
    m.primary = rect_of(p).filter(|r| r.is_placed()).or_else(|| abm_taskbar_pos(p).filter(|r| r.is_placed()));
    for s in secondaries() {
        if let Some(r) = rect_of(s).filter(|r| r.is_placed()) {
            m.secondaries.push((s.0 as isize, r));
        }
    }

    write_marker(marker_path, &m).map_err(|e| format!("marker: {e}"))?;
    let guard_ready = match super::guard_spawn::spawn_once(guard_exe, pid, marker_path) {
        Ok(()) => true,
        Err(e) => {
            crate::log::line("taskbar", &format!("guard tidak bisa dijalankan, taskbar tetap disembunyikan: {e}"));
            false
        }
    };

    *lock(&ACTIVE) = Some(Active { marker: m, path: marker_path.to_path_buf(), guard_ready });
    abm_set_state(p, ABS_AUTOHIDE);
    park(p);
    for s in secondaries() {
        park(s);
    }
    HIDDEN.store(true, Ordering::Relaxed);
    install_enforcer();
    crate::log::line("taskbar", "hidden");
    Ok(())
}

pub fn restore() -> bool {
    let active = lock(&ACTIVE).take();
    remove_enforcer();
    let Some(a) = active else {
        HIDDEN.store(false, Ordering::Relaxed);
        return true;
    };
    let ok = restore_marker(&a.marker);
    if ok {
        let _ = std::fs::remove_file(&a.path);
    } else {
        *lock(&ACTIVE) = Some(a);
    }
    crate::log::line("taskbar", &format!("restore ok={ok}"));
    ok
}

pub fn reassert() {
    if !is_hidden() {
        return;
    }
    if let Some(p) = primary() {
        if !tray_reveal_active() {
            abm_set_state(p, ABS_AUTOHIDE);
            park(p);
        }
    }
    for s in secondaries() {
        park(s);
    }
    install_enforcer();
}

unsafe extern "system" fn enforcer(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if !is_hidden() || id_object != 0 || hwnd.0.is_null() {
        return;
    }
    let c = class_of(hwnd);
    if c == PRIMARY_CLASS && tray_reveal_active() { return; }
    if (c == PRIMARY_CLASS || c == SECONDARY_CLASS) && !is_parked(hwnd) {
        park(hwnd);
    }
}

fn install_enforcer() {
    remove_enforcer();
    let Some(p) = primary() else { return };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(p, Some(&mut pid)) };
    if pid == 0 {
        return;
    }
    let mut hooks = lock(&HOOKS);
    for ev in [EVENT_OBJECT_SHOW, EVENT_OBJECT_LOCATIONCHANGE] {
        let h = unsafe { SetWinEventHook(ev, ev, None, Some(enforcer), pid, 0, WINEVENT_OUTOFCONTEXT) };
        if !h.is_invalid() {
            hooks.push(h.0 as isize);
        }
    }
}

fn remove_enforcer() {
    for h in lock(&HOOKS).drain(..) {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(h as *mut _));
        }
    }
}


// Experimental bridge to the real Explorer overflow flyout. Never replaces
// Shell_TrayWnd, registers fake icons, or injects into Explorer.
use std::time::{Duration, Instant};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTreeWalker, UIA_InvokePatternId,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_OK, MB_ICONINFORMATION, SW_SHOWNOACTIVATE};

static TRAY_BUSY: AtomicBool = AtomicBool::new(false);
static TRAY_CANCEL: AtomicBool = AtomicBool::new(false);
// Fallback flags are scoped to a single flyout opening, not the process.
static TRAY_CONCEAL_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
static TRAY_ALPHA_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
static TRAY_REVEAL: Mutex<Option<Instant>> = Mutex::new(None);

fn tray_reveal_active() -> bool {
    lock(&TRAY_REVEAL).as_ref().is_some_and(|t| *t > Instant::now())
}

fn renew_tray_reveal() {
    *lock(&TRAY_REVEAL) = Some(Instant::now() + Duration::from_secs(6));
}

fn renew_tray_reveal_if_needed() {
    if is_hidden() && tray_reveal_active() { renew_tray_reveal(); }
}

// Record recovery state on disk BEFORE changing the cross-process HWND.
// Skip already-layered taskbars so existing transparency tools are untouched.
fn prepare_tray_alpha(a: &mut Active, h: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW, GWL_EXSTYLE, WS_EX_LAYERED, SetLayeredWindowAttributes, LWA_ALPHA};
    if !a.guard_ready || TRAY_ALPHA_UNSUPPORTED.load(Ordering::Acquire) {
        crate::log::line("tray", "alpha skipped: guard unavailable or opening fallback");
        return false;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
    if pid == 0 { return false; }
    let identity = (h.0 as isize, pid);
    // A restarted Explorer has a new HWND/PID. Never inherit ownership.
    if a.marker.tray_layer.is_some() && a.marker.tray_layer != Some(identity) {
        clear_tray_alpha(a);
        if a.marker.tray_layer.is_some() { return false; }
    }
    let owned = a.marker.tray_layer == Some(identity);
    let style = unsafe { GetWindowLongW(h, GWL_EXSTYLE) };
    if !owned {
        if unsafe { IsWindowVisible(h).as_bool() } {
            crate::log::line("tray", "alpha skipped: taskbar already visible");
            return false;
        }
        if style as u32 & WS_EX_LAYERED.0 != 0 {
            crate::log::line("tray", "alpha skipped: existing layer not owned by ABRA");
            return false;
        }
        a.marker.tray_layer = Some(identity);
        if write_marker(&a.path, &a.marker).is_err() {
            a.marker.tray_layer = None;
            crate::log::line("tray", "alpha skipped: recovery marker write failed");
            return false;
        }
    }
    // Keep our layer while takeover hides the bar. Reapply alpha before each
    // reveal, including repeated discovery, rather than assuming it survived.
    let ok = unsafe {
        if style as u32 & WS_EX_LAYERED.0 == 0 {
            SetWindowLongW(h, GWL_EXSTYLE, style | WS_EX_LAYERED.0 as i32);
        }
        GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0
            && SetLayeredWindowAttributes(h, COLORREF(0), 0, LWA_ALPHA).is_ok()
    };
    if !ok {
        TRAY_ALPHA_UNSUPPORTED.store(true, Ordering::Release);
        clear_tray_alpha(a);
    }
    crate::log::line("tray", &format!("temporary zero-alpha taskbar={ok} reused={owned}"));
    ok
}

fn clear_tray_alpha(a: &mut Active) {
    if a.marker.tray_layer.is_none() { return; }
    if restore_tray_layer(a.marker.tray_layer) {
        let old = a.marker.tray_layer.take();
        if write_marker(&a.path, &a.marker).is_err() { a.marker.tray_layer = old; }
    } else {
        TRAY_ALPHA_UNSUPPORTED.store(true, Ordering::Release);
        crate::log::line("tray", "layer cleanup deferred to recovery");
    }
}

fn finish_tray_reveal() {
    // Keep the crash-recovery marker and original appbar state unchanged.
    // If takeover was turned off in the meantime, do not hide Explorer.
    let mut active = lock(&ACTIVE);
    let had = lock(&TRAY_REVEAL).take().is_some();
    if had && active.is_some() && is_hidden() {
        if let Some(h) = primary() {
            abm_set_state(h, ABS_AUTOHIDE);
            park(h);
        }
        crate::log::line("tray", "temporary taskbar reveal restored");
    }
    // Keep our recovery-recorded layer across successful hidden sessions.
    // On fallback, remove it so the native visible taskbar remains usable.
    if let Some(a) = active.as_mut() {
        if !is_hidden() || TRAY_ALPHA_UNSUPPORTED.load(Ordering::Acquire)
            || TRAY_CONCEAL_UNSUPPORTED.load(Ordering::Acquire)
            || primary().is_none_or(|h| unsafe { IsWindowVisible(h).as_bool() })
        {
            clear_tray_alpha(a);
        } else if a.marker.tray_layer.is_some() {
            crate::log::line("tray", "owned alpha retained for next opening");
        }
    }
}

pub fn tray_tick() {
    if lock(&TRAY_REVEAL).as_ref().is_some_and(|t| *t <= Instant::now()) {
        finish_tray_reveal();
    }
}

pub fn tray_busy() -> bool { TRAY_BUSY.load(Ordering::Acquire) }

fn temporarily_reveal_primary() -> bool {
    let mut active = lock(&ACTIVE);
    if !is_hidden() { return true; }
    let Some(a) = active.as_mut() else { return false };
    let Some(h) = primary() else { return false };
    let Some(r) = a.marker.primary.filter(|r| r.is_placed()) else { return false };
    renew_tray_reveal();
    if !TRAY_CONCEAL_UNSUPPORTED.load(Ordering::Acquire) && !TRAY_ALPHA_UNSUPPORTED.load(Ordering::Acquire) {
        prepare_tray_alpha(a, h);
    } else {
        clear_tray_alpha(a);
    }
    // Re-enable the taskbar layout during UIA discovery. A merely visible
    // taskbar with auto-hide still enabled can leave its XAML controls stale.
    abm_set_state(h, ABS_ALWAYSONTOP);
    unsafe {
        let _ = SetWindowPos(h, None, r.left, r.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
    }
    // Appbar state changes can recreate/reset composition attributes.
    // Reapply only the layer whose ownership was recorded before showing.
    if a.marker.tray_layer == Some((h.0 as isize, {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
        pid
    })) && !TRAY_ALPHA_UNSUPPORTED.load(Ordering::Acquire)
        && !TRAY_CONCEAL_UNSUPPORTED.load(Ordering::Acquire)
    {
        prepare_tray_alpha(a, h);
    }
    crate::log::line("tray", "primary taskbar temporarily restored");
    true
}

fn overflow_window() -> Option<HWND> {
    unsafe extern "system" fn visit(h: HWND, lp: LPARAM) -> BOOL {
        if !IsWindowVisible(h).as_bool() { return BOOL(1); }
        let mut cloaked = 0u32;
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
        if DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut std::ffi::c_void, 4).is_ok() && cloaked != 0 {
            return BOOL(1);
        }
        let mut pid = 0u32;
        let mut shell_pid = 0u32;
        if let Some(p) = primary() {
            GetWindowThreadProcessId(p, Some(&mut shell_pid));
        }
        GetWindowThreadProcessId(h, Some(&mut pid));
        if shell_pid == 0 || pid != shell_pid { return BOOL(1); }
        let c = class_of(h);
        if matches!(c.as_str(), "NotifyIconOverflowWindow" | "TopLevelWindowForOverflowXamlIsland") {
            if let Some(r) = rect_of(h) {
                if r.right - r.left > 10 && r.bottom - r.top > 10 {
                    *(lp.0 as *mut HWND) = h;
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
    let mut found = HWND::default();
    unsafe { let _ = EnumWindows(Some(visit), LPARAM(&mut found as *mut HWND as isize)); }
    if found.0.is_null() { None } else { Some(found) }
}

fn chevron_label(id: &str, name: &str) -> bool {
    let id = id.to_ascii_lowercase();
    let name = name.to_lowercase();
    matches!(id.as_str(), "notificationchevron" | "overflowbutton" | "notificationoverflowbutton")
        || ["hidden icons", "ikon tersembunyi", "icone nascoste", "iconos ocultos", "icônes masquées", "ausgeblendete symbole", "gizli simge", "隐藏的图标", "隠れているインジケーター"].iter().any(|s| name.contains(*s))
}

unsafe fn has_chevron_glyph(walk: &IUIAutomationTreeWalker, e: &IUIAutomationElement, depth: u8) -> bool {
    if depth == 0 { return false; }
    let mut child = walk.GetFirstChildElement(e).ok();
    for _ in 0..12 {
        let Some(c) = child else { break };
        let name = c.CurrentName().map(|v| v.to_string()).unwrap_or_default();
        if name.contains('\u{e971}') || has_chevron_glyph(walk, &c, depth - 1) { return true; }
        child = walk.GetNextSiblingElement(&c).ok();
    }
    false
}

unsafe fn invoke_chevron(ui: &IUIAutomation, taskbar: HWND) -> bool {
    let Ok(root) = ui.ElementFromHandle(taskbar) else { return false };
    let Ok(walk) = ui.RawViewWalker() else { return false };
    let mut nodes = std::collections::VecDeque::from([root]);
    let started = Instant::now();
    for _ in 0..450 {
        if TRAY_CANCEL.load(Ordering::Relaxed) || started.elapsed() > Duration::from_millis(2200) { break; }
        let Some(e) = nodes.pop_front() else { break };
        let id = e.CurrentAutomationId().map(|v| v.to_string()).unwrap_or_default();
        let name = e.CurrentName().map(|v| v.to_string()).unwrap_or_default();
        if chevron_label(&id, &name) || (id == "SystemTrayIcon" && has_chevron_glyph(&walk, &e, 3)) {
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                if p.Invoke().is_ok() {
                    crate::log::line("tray", &format!("invoked chevron: id={id}, name={name}"));
                    return true;
                }
            }
        }
        let mut child = walk.GetFirstChildElement(&e).ok();
        for _ in 0..120 {
            let Some(c) = child else { break };
            child = walk.GetNextSiblingElement(&c).ok();
            nodes.push_back(c);
        }
    }
    false
}

fn wait_overflow(ms: u64) -> Option<HWND> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(ms) && !TRAY_CANCEL.load(Ordering::Relaxed) {
        if let Some(h) = overflow_window() { return Some(h); }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn anchor_overflow(h: HWND, area: nacre_core::display::Area, x: i32, top: i32) {
    let Some(r) = rect_of(h) else { return };
    let (w, height) = (r.right - r.left, r.bottom - r.top);
    let px = area.clamp_x(x - w / 2, w, 6);
    let py = area.clamp_y(top + 6, height, 6);
    unsafe {
        let moved = SetWindowPos(h, None, px, py, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        if moved.is_err() { crate::log::line("tray", "Explorer refused flyout positioning"); }
    }
}

struct TraySession;
impl Drop for TraySession {
    fn drop(&mut self) {
        finish_tray_reveal();
        TRAY_BUSY.store(false, Ordering::Release);
    }
}

fn discover_overflow() -> Option<HWND> {
    let mut flyout = overflow_window();
    if flyout.is_none() {
        if is_hidden() {
            if !temporarily_reveal_primary() { return None; }
            std::thread::sleep(Duration::from_millis(400));
        }
        unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            if !initialized { return None; }
            // Reacquire Explorer and UIA each attempt. Retry discovery only;
            // once Invoke succeeds it may asynchronously open OR toggle the
            // flyout, so do not immediately invoke again.
            for attempt in 0..3 {
                if TRAY_CANCEL.load(Ordering::Relaxed) { break; }
                if is_hidden() && !temporarily_reveal_primary() { break; }
                let Some(taskbar) = primary() else { break };
                let ui: windows_core::Result<IUIAutomation> = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
                let invoked = ui.as_ref().ok().is_some_and(|ui| invoke_chevron(ui, taskbar));
                drop(ui);
                crate::log::line("tray", &format!("open attempt {} invoked={invoked}", attempt + 1));
                if invoked {
                    renew_tray_reveal_if_needed();
                    flyout = wait_overflow(3000);
                    break;
                }
                flyout = wait_overflow(300);
                if flyout.is_some() { break; }
            }
            CoUninitialize();
        }
    }
    flyout
}

fn settle_overflow(h: HWND, area: nacre_core::display::Area, x: i32, top: i32) {
    std::thread::sleep(Duration::from_millis(120));
    anchor_overflow(h, area, x, top);
    std::thread::sleep(Duration::from_millis(140));
    anchor_overflow(h, area, x, top);
}

// Hide only the visible taskbar after the native overflow exists. Leave the
// appbar layout and its on-screen coordinates untouched until session cleanup.
// Retain the reveal lease so the enforcer does not park or relocate Explorer.
fn conceal_primary_after_open() -> bool {
    let active = lock(&ACTIVE);
    if active.is_none() || !is_hidden() || !tray_reveal_active() { return false; }
    let Some(h) = primary() else { return false; };
    renew_tray_reveal();
    unsafe { let _ = ShowWindow(h, SW_HIDE); }
    // Do not strip the owned layer here: Explorer may retain its own
    // transitional layered style, which prevented the next zero-alpha reveal.
    true
}

fn run_tray_bridge(area: nacre_core::display::Area, x: i32, top: i32) -> bool {
    // Let the Rail click finish before opening the native flyout.
    std::thread::sleep(Duration::from_millis(120));
    if TRAY_CANCEL.load(Ordering::Relaxed) { return false; }
    let first = discover_overflow();
    let alpha_applied = lock(&ACTIVE).as_ref().is_some_and(|a| a.marker.tray_layer.is_some());
    let h = if let Some(h) = first {
        h
    } else if alpha_applied && !TRAY_CANCEL.load(Ordering::Relaxed) {
        // Some Explorer builds do not expose UIA while alpha is zero.
        // Restore the known working 8.5 path once per opening.
        TRAY_ALPHA_UNSUPPORTED.store(true, Ordering::Release);
        finish_tray_reveal();
        crate::log::line("tray", "zero-alpha discovery failed; retrying 8.5 bridge");
        let Some(h) = discover_overflow() else { return false; };
        h
    } else { return false; };
    settle_overflow(h, area, x, top);
    if TRAY_CANCEL.load(Ordering::Relaxed) || overflow_window().is_none() { return true; }

    if is_hidden() && !TRAY_CONCEAL_UNSUPPORTED.load(Ordering::Acquire)
        && conceal_primary_after_open()
    {
        // Explorer may close the overflow when its taskbar is hidden.
        // Check the actual visible popup, not the old HWND alone.
        std::thread::sleep(Duration::from_millis(250));
        if TRAY_CANCEL.load(Ordering::Relaxed) { return true; }
        if let Some(current) = overflow_window() {
            anchor_overflow(current, area, x, top);
            if primary().is_some_and(|p| unsafe { IsWindowVisible(p).as_bool() }) {
                TRAY_CONCEAL_UNSUPPORTED.store(true, Ordering::Release);
                if let Some(a) = lock(&ACTIVE).as_mut() { clear_tray_alpha(a); }
                crate::log::line("tray", "Explorer reshown taskbar; keeping native fallback");
            } else {
                crate::log::line("tray", "native overflow retained with taskbar hidden");
            }
        } else {
            // Retry with the original working method just once. Do not
            // repeatedly hide/show Explorer or toggle an existing flyout.
            TRAY_CONCEAL_UNSUPPORTED.store(true, Ordering::Release);
            crate::log::line("tray", "overflow dismissed during concealment; restoring native fallback");
            if is_hidden() && !temporarily_reveal_primary() { return false; }
            let Some(restored) = discover_overflow() else { return false; };
            settle_overflow(restored, area, x, top);
        }
    }

    // The native UI remains responsible for icons and left/right click behavior.
    // Restore hidden taskbar as soon as the flyout is dismissed. The temporary
    // reveal lease is renewed only while the actual flyout remains open.
    let mut absent = 0;
    while !TRAY_CANCEL.load(Ordering::Relaxed) {
        if overflow_window().is_some() { absent = 0; } else { absent += 1; }
        if absent >= 3 { break; }
        renew_tray_reveal_if_needed();
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::log::line("tray", "native flyout session closed");
    true
}

pub fn open_tray(area: nacre_core::display::Area, x: i32, top: i32) {
    if TRAY_BUSY.swap(true, Ordering::AcqRel) {
        TRAY_CANCEL.store(true, Ordering::Relaxed);
        return;
    }
    TRAY_CANCEL.store(false, Ordering::Relaxed);
    TRAY_ALPHA_UNSUPPORTED.store(false, Ordering::Release);
    TRAY_CONCEAL_UNSUPPORTED.store(false, Ordering::Release);
    if std::thread::Builder::new().name("abra-tray-bridge".into()).spawn(move || {
        let session = TraySession;
        let ok = run_tray_bridge(area, x, top);
        let canceled = TRAY_CANCEL.load(Ordering::Relaxed);
        drop(session);
        if !ok && !canceled {
            crate::log::line("tray", "native overflow unavailable after restoring taskbar and rediscovering UIA");
            unsafe {
                let _ = MessageBoxW(None, w!("Windows could not open the hidden-icons menu. Enable Hidden icon menu in Windows taskbar settings, or use Show Windows taskbar / tray in ABRA."), w!("ABRA - System Tray"), MB_OK | MB_ICONINFORMATION);
            }
        }
    }).is_err() {
        TRAY_BUSY.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tray_bridge_tests {
    use super::*;
    #[test]
    fn recognizes_only_overflow_button_labels() {
        assert!(chevron_label("NotificationChevron", ""));
        assert!(chevron_label("SystemTrayIcon", "Show hidden icons"));
        assert!(chevron_label("SystemTrayIcon", "Tampilkan ikon tersembunyi"));
        assert!(!chevron_label("SystemTrayIcon", "Volume"));
        assert!(!chevron_label("SystemTrayIcon", "Discord"));
    }
}
