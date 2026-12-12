use nacre_platform::wins::tracker;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_core::BOOL;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_RAISE: u32 = WM_APP + 150;
const T_RAISE: usize = 1;
const T_RAISE2: usize = 2;

static CTL: AtomicIsize = AtomicIsize::new(0);

fn noop() {}

fn hook(ev: u32, _hwnd: isize) {
    if ev == tracker::EV_FOREGROUND || ev == tracker::EV_MOVESIZE_END || ev == tracker::EV_MINIMIZE_END {
        let h = CTL.load(Ordering::Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_RAISE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn request_raise() {
    let h = CTL.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_RAISE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn is_own_window(hwnd: isize) -> bool {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid));
    }
    pid == std::process::id()
}

pub fn init() -> windows_core::Result<()> {
    unsafe {
        let hi: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("AbraTopmostCtl");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(ctl_proc), hInstance: hi, lpszClassName: class, ..Default::default() });
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("abra-topmost"), WS_POPUP, 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(hi), None)?;
        CTL.store(hwnd.0 as isize, Ordering::Relaxed);
        tracker::install(noop);
        tracker::install_fx(hook);
    }
    Ok(())
}

unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> BOOL {
    let v = &mut *(lp.0 as *mut Vec<isize>);
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if pid == std::process::id() && IsWindowVisible(h).as_bool() && GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 {
        v.push(h.0 as isize);
    }
    BOOL(1)
}

const BASE_LAYERS: [&str; 5] = ["NacreEdgeStrip", "NacreDock", "AbraMenuBar", "AbraNotchShadow", "AbraNotch"];

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn raise(h: isize) {
    unsafe {
        let _ = SetWindowPos(HWND(h as *mut _), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

// EnumWindows traverses top-level windows in z-order. Keep the existing
// external topmost notch above our Rail, rather than raising every external
// window or forcing another application's windows into the topmost band.
pub fn keep_external_above_rail() {
    let prefs = crate::prefs::get();
    if !prefs.external_notch || !prefs.menubar || !crate::external_notch::configured() { return; }
    unsafe extern "system" fn collect_top(h: HWND, lp: LPARAM) -> BOOL {
        if IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool()
            && GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0
        {
            (&mut *(lp.0 as *mut Vec<isize>)).push(h.0 as isize);
        }
        BOOL(1)
    }
    let mut order = Vec::<isize>::new();
    unsafe { let _ = EnumWindows(Some(collect_top), LPARAM(&mut order as *mut _ as isize)); }
    for (i, &raw) in order.iter().enumerate() {
        if !is_own_window(raw) { continue; }
        let rail = HWND(raw as *mut _);
        if class_of(rail) != "AbraMenuBar" { continue; }
        let mut rr = RECT::default();
        if unsafe { GetWindowRect(rail, &mut rr) }.is_err() { continue; }
        let rw = rr.right - rr.left;
        let rh = rr.bottom - rr.top;
        if rw <= 0 || rh <= 0 { continue; }
        let mut below = None;
        for &candidate in &order[i + 1..] {
            let h = HWND(candidate as *mut _);
            let mut r = RECT::default();
            if unsafe { GetWindowRect(h, &mut r) }.is_err() { continue; }
            let w = r.right - r.left;
            // Small, upper-edge, horizontally overlapping windows only.
            // Exclude full-width windows and other monitors' windows.
            if w <= 0 || w > rw * 3 / 4 || r.bottom <= rr.top
                || r.top >= rr.bottom || r.right <= rr.left || r.left >= rr.right
                || r.top < rr.top - rh * 2 { continue; }
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
            if !crate::external_notch::matches_provider_pid(pid) { continue; }
            if nacre_platform::wins::enumerate::cloaked(candidate) { continue; }
            below = Some(h);
        }
        if let Some(h) = below {
            // Both HWNDs are already topmost. Move only our Rail, directly
            // below Layzee, and leave other applications' flags untouched.
            unsafe {
                let _ = SetWindowPos(rail, Some(h), 0, 0, 0, 0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS);
            }
        }
    }
}

pub fn raise_all() {
    let mut v: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut v as *mut _ as isize));
    }
    let classes: Vec<String> = v.iter().map(|h| class_of(HWND(*h as *mut _))).collect();
    for layer in BASE_LAYERS {
        for (h, c) in v.iter().zip(&classes) {
            if c == layer {
                raise(*h);
            }
        }
    }
    keep_external_above_rail();
    for (h, c) in v.iter().zip(&classes).rev() {
        if !BASE_LAYERS.contains(&c.as_str()) {
            raise(*h);
        }
    }
}

unsafe extern "system" fn ctl_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_RAISE => {
            SetTimer(Some(hwnd), T_RAISE, 50, None);
            SetTimer(Some(hwnd), T_RAISE2, 600, None);
            LRESULT(0)
        }
        WM_TIMER => {
            let _ = KillTimer(Some(hwnd), wp.0);
            raise_all();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
