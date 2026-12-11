use crate::popup::Popup;
use nacre_platform::text::{render, Style};
use nacre_platform::wins::thumbnail;
use nacre_ui::gfx::Gfx;
use nacre_ui::glass::GlassParams;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use windows::core::w;
use windows::UI::Color;
use windows::Foundation::TimeSpan;
use windows_core::{Interface, HSTRING};
use windows::UI::Composition::{CompositionDrawingSurface, CompositionStretch, Compositor, SpriteVisual};
use nacre_platform::hookthread::{HookThread, Kind};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::Result;
use windows_numerics::{Vector2, Vector3};

pub const PREVIEW_CLICK: u32 = WM_APP + 7;
pub const PREVIEW_ENTER: u32 = WM_APP + 8;
pub const PREVIEW_LEAVE: u32 = WM_APP + 9;
pub const PREVIEW_MOVE: u32 = WM_APP + 10;
pub const PREVIEW_OUTSIDE: u32 = WM_APP + 11;
const WM_MOUSELEAVE: u32 = 0x02A3;

static TARGET: AtomicIsize = AtomicIsize::new(0);
static INSIDE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn outside_click(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wp.0 as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
        let pt = (*(lp.0 as *const MSLLHOOKSTRUCT)).pt;
        let packed = ((pt.y as i16 as u16 as u32) << 16) | pt.x as i16 as u16 as u32;
        let target = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
        let _ = PostMessageW(Some(target), PREVIEW_OUTSIDE, WPARAM(0), LPARAM(packed as isize));
    }
    CallNextHookEx(None, code, wp, lp)
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let target = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
    match m {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            if !INSIDE.swap(true, Ordering::Relaxed) {
                let mut t = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: h,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut t);
                let _ = PostMessageW(Some(target), PREVIEW_ENTER, WPARAM(0), LPARAM(0));
            }
            let _ = PostMessageW(Some(target), PREVIEW_MOVE, WPARAM(0), l);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INSIDE.store(false, Ordering::Relaxed);
            let _ = PostMessageW(Some(target), PREVIEW_LEAVE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = PostMessageW(Some(target), PREVIEW_CLICK, WPARAM((l.0 as i16) as isize as usize), LPARAM((l.0 >> 16) as i16 as isize));
            LRESULT(0)
        }
        _ => DefWindowProcW(h, m, w, l),
    }
}

struct Cell {
    left: i32,
    right: i32,
    hwnd: isize,
    thumb: Option<isize>,
    close: (i32, i32, i32, i32),
    close_visual: SpriteVisual,
    highlight: windows::UI::Composition::ContainerVisual,
}

pub struct Preview {
    popup: Popup,
    cells: Vec<Cell>,
    dpi: f32,
    observer: Option<HookThread>,
    hovered: std::cell::Cell<Option<usize>>,
}

impl Preview {
    pub fn new(comp: &Compositor, dock_hwnd: HWND, dpi: f32) -> Result<Preview> {
        TARGET.store(dock_hwnd.0 as isize, Ordering::Relaxed);
        let popup = Popup::new(
            comp,
            w!("NacrePreview"),
            Some(proc),
            WINDOW_EX_STYLE(0),
            crate::prefs::glass((10.0, 10.0), 18.0 * dpi, crate::prefs::Role::Dark),
        )?;
        Ok(Preview { popup, cells: vec![], dpi, observer: None, hovered: std::cell::Cell::new(None) })
    }

    pub fn panel_mut(&mut self) -> &mut nacre_ui::glass::GlassPanel {
        &mut self.popup.panel
    }

    pub fn is_visible(&self) -> bool {
        self.popup.is_visible()
    }

    pub fn contains_cursor(&self) -> bool {
        if !self.is_visible() { return false; }
        let mut point = windows::Win32::Foundation::POINT::default();
        if unsafe { GetCursorPos(&mut point) }.is_err() { return false; }
        self.contains_point(point.x, point.y)
    }

    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        let (x, y, w, h) = self.popup.rect;
        self.is_visible() && px >= x && px < x + w && py >= y && py < y + h
    }

    pub fn set_locked(&mut self, locked: bool) {
        if locked && self.observer.is_none() { self.observer = HookThread::start(Kind::Mouse, Some(outside_click)); }
        if !locked { self.observer = None; }
    }

    pub fn hover_at(&self, comp: &Compositor, x: i32, y: i32) {
        let next = if y >= 0 && y < self.popup.rect.3 {
            self.cells.iter().position(|c| x >= c.left && x < c.right)
        } else { None };
        let old = self.hovered.replace(next);
        if old == next { return; }
        for (i, c) in self.cells.iter().enumerate() {
            let on = next == Some(i);
            let _ = c.close_visual.SetOpacity(if on { 1.0 } else { 0.0 });
            if old != Some(i) && !on { continue; }
            let to = if on { 1.0 } else { 0.0 };
            let prefs = crate::prefs::get();
            let fade = || -> Result<()> {
                if !prefs.anim || prefs.reduce_motion { return c.highlight.SetOpacity(to); }
                let a = comp.CreateScalarKeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(1.0, to, &crate::motion::ease(comp)?)?;
                a.SetDuration(TimeSpan { Duration: 150 * 10_000 })?;
                c.highlight.cast::<windows::UI::Composition::CompositionObject>()?.StartAnimation(&HSTRING::from("Opacity"), &a)
            };
            if fade().is_err() { let _ = c.highlight.SetOpacity(to); }
        }
    }

    pub fn close_hit(&self, x: i32, y: i32) -> Option<isize> {
        self.cells.iter().find(|c| { let (l,t,r,b) = c.close; x >= l && x < r && y >= t && y < b }).map(|c| c.hwnd)
    }

    pub fn show(
        &mut self,
        comp: &Compositor,
        gfx: &Gfx,
        windows: &[(isize, String, bool)],
        icon: Option<&CompositionDrawingSurface>,
        cx: i32,
        bottom: i32,
    ) -> Result<()> {
        self.clear();
        let d = self.dpi;
        let n = windows.len().min(6);
        if n == 0 {
            return Ok(());
        }
        let (tw, th) = ((200.0 * d) as i32, (125.0 * d) as i32);
        let (pad, gap, title_h) = ((12.0 * d) as i32, (6.0 * d) as i32, (20.0 * d) as i32);
        let w = pad + n as i32 * (tw + pad);
        let thumb_y = pad + (24.0 * d) as i32;
        let h = thumb_y + th + gap + title_h + pad;
        let x = nacre_platform::monitors::at(cx, bottom - 1).area.clamp_x(cx - w / 2, w, 4);
        self.popup.set_rect(x, bottom - h, w, h)?;
        self.popup.panel.set_radius(18.0 * d)?;
        self.popup.panel.set_params(super::menu::frosted_params(18.0 * d))?;
        self.popup.panel.set_fringe(false)?;
        self.popup.show();
        unsafe { let _ = SetWindowPos(self.popup.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE); }

        let style = Style { px: (12.0 * d).round() as i32, weight: 500 };
        for (i, (hwnd, title, minimized)) in windows.iter().take(n).enumerate() {
            let x0 = pad + i as i32 * (tw + pad);
            let highlight = preview_highlight(comp, x0 as f32 - pad as f32 * 0.42, pad as f32 * 0.45, tw as f32 + pad as f32 * 0.84, h as f32 - pad as f32 * 0.9, d)?;
            self.popup.content.Children()?.InsertAtTop(&highlight)?;
            let thumb = if *minimized { None } else { thumbnail::register(self.popup.hwnd.0 as isize, *hwnd) };
            // Prefer a last-known real preview for minimized windows (or failed DWM registration).
            let cached = if thumb.is_none() { crate::fx::preview_shot(*hwnd) } else { None };
            let mut has_cached = false;
            if let Some(bmp) = cached {
                if let Ok(surface) = gfx.surface_from_bgra(bmp.w, bmp.h, &bmp.bgra) {
                    let brush = comp.CreateSurfaceBrushWithSurface(&surface)?;
                    brush.SetStretch(CompositionStretch::Uniform)?;
                    let sprite = comp.CreateSpriteVisual()?;
                    sprite.SetBrush(&brush)?;
                    sprite.SetSize(Vector2 { X: tw as f32, Y: th as f32 })?;
                    sprite.SetOffset(Vector3 { X: x0 as f32, Y: thumb_y as f32, Z: 0.0 })?;
                    self.popup.content.Children()?.InsertAtTop(&sprite)?;
                    has_cached = true;
                }
            }
            if thumb.is_none() && !has_cached {
                if let Some(s) = icon {
                    let sz = (64.0 * d) as i32;
                    let brush = comp.CreateSurfaceBrushWithSurface(s)?;
                    brush.SetStretch(CompositionStretch::Uniform)?;
                    let sprite = comp.CreateSpriteVisual()?;
                    sprite.SetBrush(&brush)?;
                    sprite.SetSize(Vector2 { X: sz as f32, Y: sz as f32 })?;
                    sprite.SetOffset(Vector3 { X: (x0 + (tw - sz) / 2) as f32, Y: (thumb_y + (th - sz) / 2) as f32, Z: 0.0 })?;
                    sprite.SetOpacity(0.55)?;
                    self.popup.content.Children()?.InsertAtTop(&sprite)?;
                }
            }
            if let Some(t) = thumb {
                let (sw, sh) = thumbnail::source_size(t).filter(|s| s.0 > 0 && s.1 > 0).unwrap_or((tw, th));
                let k = (tw as f32 / sw as f32).min(th as f32 / sh as f32).min(1.0);
                let (dw, dh) = (((sw as f32 * k) as i32).max(1), ((sh as f32 * k) as i32).max(1));
                let (dx, dy) = (x0 + (tw - dw) / 2, thumb_y + (th - dh) / 2);
                thumbnail::place(t, (dx, dy, dx + dw, dy + dh), 255);
            }
            if let Some(bmp) = render(title, &style, tw, title_h) {
                let surface = gfx.surface_from_bgra(bmp.w, bmp.h, &bmp.bgra)?;
                let brush = comp.CreateSurfaceBrushWithSurface(&surface)?;
                brush.SetStretch(CompositionStretch::None)?;
                let sprite = comp.CreateSpriteVisual()?;
                sprite.SetBrush(&brush)?;
                sprite.SetSize(Vector2 { X: tw as f32, Y: title_h as f32 })?;
                sprite.SetOffset(Vector3 { X: x0 as f32, Y: (thumb_y + th + gap) as f32, Z: 0.0 })?;
                self.popup.content.Children()?.InsertAtTop(&sprite)?;
            }
            // Header above DWM thumbnail so the close control stays visible.
            let side = (22.0 * d).round() as i32;
            let cx = x0 + tw - side;
            let close_visual = comp.CreateSpriteVisual()?;
            if let Some(bmp) = render("×", &Style { px: (18.0 * d) as i32, weight: 600 }, side, side) {
                let surface = gfx.surface_from_bgra(bmp.w, bmp.h, &bmp.bgra)?;
                let brush = comp.CreateSurfaceBrushWithSurface(&surface)?;
                brush.SetStretch(CompositionStretch::Uniform)?;
                close_visual.SetBrush(&brush)?;
            }
            close_visual.SetSize(Vector2 { X: side as f32, Y: side as f32 })?;
            close_visual.SetOffset(Vector3 { X: cx as f32, Y: pad as f32, Z: 0.0 })?;
            close_visual.SetOpacity(0.0)?;
            self.popup.content.Children()?.InsertAtTop(&close_visual)?;
            self.cells.push(Cell { left: x0 - pad / 2, right: x0 + tw + pad / 2, hwnd: *hwnd, thumb, close: (cx, pad, cx + side, pad + side), close_visual, highlight });
        }
        Ok(())
    }

    pub fn hit(&self, x: i32) -> Option<isize> {
        self.cells.iter().find(|c| x >= c.left && x < c.right).map(|c| c.hwnd)
    }

    fn clear(&mut self) {
        self.hovered.set(None);
        for c in self.cells.drain(..) {
            if let Some(t) = c.thumb {
                thumbnail::unregister(t);
            }
        }
        if let Ok(kids) = self.popup.content.Children() {
            let _ = kids.RemoveAll();
        }
    }

    pub fn hide(&mut self) {
        INSIDE.store(false, Ordering::Relaxed);
        self.observer = None;
        if self.popup.is_visible() || !self.cells.is_empty() {
            self.clear();
            self.popup.hide();
        }
    }
}


// Draw the hover card behind the live DWM thumbnail, not over its pixels.
// A rounded outer layer and inset fill create a soft one-pixel border.
fn preview_highlight(comp: &Compositor, x: f32, y: f32, w: f32, h: f32, dpi: f32) -> Result<windows::UI::Composition::ContainerVisual> {
    let group = comp.CreateContainerVisual()?;
    group.SetOffset(Vector3 { X: x, Y: y, Z: 0.0 })?;
    group.SetSize(Vector2 { X: w, Y: h })?;
    group.SetOpacity(0.0)?;
    let radius = 9.0 * dpi;
    let inset = dpi.max(1.0);
    for (margin, r, color) in [
        (0.0, radius, Color { A: 55, R: 255, G: 255, B: 255 }),
        (inset, (radius - inset).max(1.0), Color { A: 235, R: 55, G: 57, B: 62 }),
    ] {
        let size = Vector2 { X: w - 2.0 * margin, Y: h - 2.0 * margin };
        let sprite = comp.CreateSpriteVisual()?;
        sprite.SetSize(size)?;
        sprite.SetOffset(Vector3 { X: margin, Y: margin, Z: 0.0 })?;
        sprite.SetBrush(&comp.CreateColorBrushWithColor(color)?)?;
        let geo = comp.CreateRoundedRectangleGeometry()?;
        geo.SetSize(size)?;
        geo.SetCornerRadius(Vector2 { X: r, Y: r })?;
        let clip = comp.CreateGeometricClip()?;
        clip.SetGeometry(&geo)?;
        sprite.SetClip(&clip)?;
        group.Children()?.InsertAtTop(&sprite)?;
    }
    Ok(group)
}
