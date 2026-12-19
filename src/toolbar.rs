use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    mem::size_of,
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{
            GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
        },
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*,
        },
    },
};

pub const INK: usize = 101;
pub const UNDO: usize = 102;
pub const SAVE: usize = 103;
pub const PIN: usize = 104;
pub const COPY: usize = 105;
pub const CLOSE: usize = 106;
pub const RECTANGLE: usize = 107;
pub const ARROW: usize = 108;
pub const PICKER: usize = 109;

pub struct Toolbar(Rc<State>);

// Clone before entering Win32: even positioning or releasing capture can dispatch messages.
thread_local! {
    static BARS: RefCell<HashMap<HWND, Rc<State>>> = RefCell::new(HashMap::new());
}

struct State {
    hwnd: HWND,
    owner: HWND,
    alive: Cell<bool>,
    anchor: Cell<Option<RECT>>,
    layout: Cell<Layout>,
    tool: Cell<usize>,
    can_undo: Cell<bool>,
    hot: Cell<usize>,
    down: Cell<usize>,
}

impl Toolbar {
    pub fn new(owner: HWND, pinned: bool) -> Result<Self, String> {
        unsafe {
            if IsWindow(owner) == 0 {
                return Err("工具条所属窗口无效".into());
            }
            let class = WNDCLASSW {
                style: CS_DROPSHADOW | CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(window_proc),
                hInstance: GetModuleHandleW(null()),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: w!("Prism.Toolbar"),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(format!(
                    "注册工具条失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class.lpszClassName,
                w!("标注工具条"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                owner,
                null_mut(),
                class.hInstance,
                null(),
            );
            if hwnd.is_null() {
                return Err(format!(
                    "创建工具条失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            let state = Rc::new(State {
                hwnd,
                owner,
                alive: Cell::new(true),
                anchor: Cell::new(None),
                layout: Cell::new(Layout { pinned, dpi: 0 }),
                tool: Cell::new(0),
                can_undo: Cell::new(false),
                hot: Cell::new(0),
                down: Cell::new(0),
            });
            BARS.with(|bars| bars.borrow_mut().insert(hwnd, state.clone()));
            Ok(Self(state))
        }
    }

    pub fn show(&self, screen: RECT, tool: usize, can_undo: bool) {
        let state = &self.0;
        if state.alive.get() {
            state.tool.set(tool);
            state.can_undo.set(can_undo);
            state.anchor.set(Some(screen));
            unsafe { state.place(screen, None) };
        }
    }

    pub fn hide(&self) {
        let state = &self.0;
        state.anchor.set(None);
        unsafe {
            if state.alive.get() {
                state.cancel();
            }
            if state.alive.get() && state.anchor.get().is_none() {
                SetWindowPos(
                    state.hwnd,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                );
            }
        }
    }

    #[cfg(test)]
    pub fn hwnd(&self) -> HWND {
        self.0.hwnd
    }
}

impl Drop for Toolbar {
    fn drop(&mut self) {
        unsafe {
            // The owner may have destroyed this popup already and Windows may reuse its HWND.
            if self.0.alive.get() && IsWindow(self.0.hwnd) != 0 {
                DestroyWindow(self.0.hwnd);
            }
        }
    }
}

fn position(screen: RECT, work: RECT, (w, h): (i32, i32), gap: i32) -> (i32, i32) {
    let max_x = (work.right - w).max(work.left);
    let max_y = (work.bottom - h).max(work.top);
    let below = screen.bottom.saturating_add(gap);
    let above = screen.top.saturating_sub(gap + h);
    let y = if below <= max_y {
        below
    } else if above >= work.top {
        above
    } else {
        // A full-screen selection leaves neither side free. Inset from its visible bottom.
        screen.bottom.min(work.bottom).saturating_sub(gap + h)
    };
    (
        screen.right.saturating_sub(w).clamp(work.left, max_x),
        y.clamp(work.top, max_y),
    )
}

#[derive(Clone, Copy)]
struct Layout {
    pinned: bool,
    dpi: i32,
}

const PAD: i32 = 5;
const STEP: i32 = 52;
const DIVIDER: i32 = 10;
const HEIGHT: i32 = 44;

impl Layout {
    fn width(self) -> i32 {
        PAD * 2 + STEP * if self.pinned { 7 } else { 9 } + DIVIDER
    }

    fn px(self, dip: i32) -> i32 {
        (dip * self.dpi + 48) / 96
    }

    fn buttons(self) -> impl Iterator<Item = (usize, PCWSTR, RECT)> {
        [
            (INK, w!("画笔")),
            (RECTANGLE, w!("矩形")),
            (ARROW, w!("箭头")),
            (UNDO, w!("撤销")),
            (PICKER, w!("取色 P")),
            (SAVE, w!("保存")),
            (PIN, w!("钉住")),
            (COPY, w!("复制")),
            (
                CLOSE,
                if self.pinned {
                    w!("收起")
                } else {
                    w!("取消")
                },
            ),
        ]
        .into_iter()
        .filter(move |&(id, _)| !self.pinned || id != PIN && id != PICKER)
        .enumerate()
        .map(move |(i, (id, text))| {
            let x = PAD
                + i as i32 * STEP
                + if i >= if self.pinned { 4 } else { 5 } {
                    DIVIDER
                } else {
                    0
                };
            let rect = RECT {
                left: self.px(x + 1),
                top: self.px(6),
                right: self.px(x + STEP - 1),
                bottom: self.px(HEIGHT - 6),
            };
            (id, text, rect)
        })
    }

    fn hit(self, lp: LPARAM, can_undo: bool) -> usize {
        let (x, y) = (lp as i16 as i32, (lp >> 16) as i16 as i32);
        for (id, _, r) in self.buttons() {
            if (id != UNDO || can_undo) && x >= r.left && x < r.right && y >= r.top && y < r.bottom
            {
                return id;
            }
        }
        0
    }
}

impl State {
    unsafe fn place(&self, screen: RECT, new_dpi: Option<u32>) {
        // RECT's bottom-right is exclusive, possibly exactly on a monitor seam.
        let corner = POINT {
            x: screen.right.saturating_sub(1),
            y: screen.bottom.saturating_sub(1),
        };
        let monitor = MonitorFromPoint(corner, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let work = info.rcWork;
        let dpi = new_dpi.unwrap_or_else(|| {
            let (mut x, mut y) = (0, 0);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) == 0 && x != 0 {
                x
            } else {
                GetDpiForWindow(self.hwnd).max(96)
            }
        });
        let mut layout = self.layout.get();
        // Fit the entire row even on a narrow portrait display with large UI scaling.
        let fit_x = (work.right - work.left) * 96 / layout.width();
        let fit_y = (work.bottom - work.top) * 96 / HEIGHT;
        layout.dpi = (dpi as i32).min(fit_x).min(fit_y).max(1);
        let (w, h) = (layout.px(layout.width()), layout.px(HEIGHT));
        let (x, y) = position(screen, work, (w, h), layout.px(8));
        // A cross-monitor SetWindowPos can synchronously report the DPI we just applied.
        let resized = self.layout.replace(layout).dpi != layout.dpi;
        if new_dpi.is_some() && !resized {
            return;
        }
        if resized {
            let d = layout.px(22);
            let region = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
            // On success Windows owns the region, including when it is replaced.
            if !region.is_null() && SetWindowRgn(self.hwnd, region, 0) == 0 {
                DeleteObject(region);
            }
        }
        if self.alive.get() && self.anchor.get().is_some() {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            self.redraw();
        }
    }

    unsafe fn redraw(&self) {
        if self.alive.get() {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    unsafe fn cancel(&self) {
        self.hot.set(0);
        self.down.set(0);
        if GetCapture() == self.hwnd {
            ReleaseCapture();
        }
    }

    unsafe fn paint(&self) {
        let mut ps = PAINTSTRUCT::default();
        let target = BeginPaint(self.hwnd, &mut ps);
        if target.is_null() {
            return;
        }
        let layout = self.layout.get();
        let (w, h) = (layout.px(layout.width()), layout.px(HEIGHT));
        let dc = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, w, h);
        if !dc.is_null() && !bitmap.is_null() && !SelectObject(dc, bitmap).is_null() {
            self.draw(dc, layout, w, h);
            BitBlt(target, 0, 0, w, h, dc, 0, 0, SRCCOPY);
        } else {
            self.draw(target, layout, w, h);
        }
        if !dc.is_null() {
            DeleteDC(dc);
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        EndPaint(self.hwnd, &ps);
    }

    unsafe fn draw(&self, dc: HDC, layout: Layout, w: i32, h: i32) {
        // COLORREF is 0x00BBGGRR. Reserve the solid glacier fill for the active tool.
        const GRAPHITE: u32 = 0x00241d19;
        const GLACIER: u32 = 0x00c6e176;
        let px = |n| layout.px(n);
        let font = CreateFontW(
            -px(14),
            0,
            0,
            0,
            FW_MEDIUM as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            w!("Microsoft YaHei UI"),
        );
        let old_font = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        let brush = GetStockObject(DC_BRUSH);
        SelectObject(dc, brush);
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, GRAPHITE);
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            brush,
        );
        SetDCPenColor(dc, 0x00584b40);
        RoundRect(dc, 0, 0, w, h, px(22), px(22));
        let split = px(PAD + STEP * if layout.pinned { 4 } else { 5 } + DIVIDER / 2);
        MoveToEx(dc, split, px(12), null_mut());
        LineTo(dc, split, h - px(12));
        SelectObject(dc, GetStockObject(NULL_PEN));
        for (id, text, mut r) in layout.buttons() {
            let disabled = id == UNDO && !self.can_undo.get();
            let active = matches!(id, INK | RECTANGLE | ARROW | PICKER) && self.tool.get() == id;
            let hot = !disabled && self.hot.get() == id;
            let pressed = hot && self.down.get() == id;
            if active || hot {
                let fill = match (active, hot, pressed) {
                    (true, _, true) => 0x00d2bf44,
                    (true, true, _) => 0x00f9ed86,
                    (true, _, _) => GLACIER,
                    (_, _, true) => 0x00554832,
                    _ => 0x00433930,
                };
                SetDCBrushColor(dc, fill);
                RoundRect(dc, r.left, r.top, r.right, r.bottom, px(14), px(14));
            }
            let color = if disabled {
                0x00877b70
            } else if active {
                GRAPHITE
            } else if hot || id == COPY {
                GLACIER
            } else {
                0x00f5efea
            };
            SetTextColor(dc, color);
            DrawTextW(
                dc,
                text,
                -1,
                &mut r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        if !font.is_null() {
            SelectObject(dc, old_font);
            DeleteObject(font);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    if msg == WM_NCDESTROY {
        BARS.with(|bars| bars.borrow_mut().remove(&hwnd));
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let Some(state) = BARS.with(|bars| bars.borrow().get(&hwnd).cloned()) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let hit = || state.layout.get().hit(lp, state.can_undo.get());
    match msg {
        WM_DESTROY => {
            state.alive.set(false);
            state.anchor.set(None);
            state.cancel();
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => state.paint(),
        WM_DPICHANGED => {
            if let Some(screen) = state.anchor.get() {
                state.place(screen, Some((wp & 0xffff) as u32));
            }
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN if state.anchor.get().is_some() => {
            let id = hit();
            let old = state.hot.replace(id);
            if old == 0 && id != 0 {
                TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                });
            }
            if msg == WM_LBUTTONDOWN && id != 0 && state.alive.get() {
                state.down.set(id);
                SetCapture(hwnd);
            }
            if old != id || msg == WM_LBUTTONDOWN {
                state.redraw();
            }
        }
        WM_MOUSELEAVE => {
            state.hot.set(0);
            state.redraw();
        }
        WM_LBUTTONUP => {
            let action = state.down.replace(0);
            if action != 0 && action == hit() && state.alive.get() {
                PostMessageW(state.owner, WM_COMMAND, action, 0);
            }
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            state.redraw();
        }
        WM_CANCELMODE => {
            state.cancel();
            state.redraw();
        }
        WM_CAPTURECHANGED => {
            state.down.set(0);
            state.redraw();
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn button_order_and_hit_targets_at_fractional_scale() {
        for pinned in [false, true] {
            let layout = Layout { pinned, dpi: 120 };
            let ids: Vec<_> = layout.buttons().map(|(id, _, _)| id).collect();
            if pinned {
                assert_eq!(ids, [INK, RECTANGLE, ARROW, UNDO, SAVE, COPY, CLOSE]);
            } else {
                assert_eq!(
                    ids,
                    [INK, RECTANGLE, ARROW, UNDO, PICKER, SAVE, PIN, COPY, CLOSE]
                );
            }
            for (id, _, r) in layout.buttons() {
                let x = (r.left + r.right) / 2;
                let y = (r.top + r.bottom) / 2;
                let lp = ((y << 16) | x) as LPARAM;
                assert_eq!(layout.hit(lp, true), id);
                assert_eq!(layout.hit(lp, false), if id == UNDO { 0 } else { id });
            }
        }
    }

    #[test]
    fn right_aligned_below_including_exact_fit() {
        let work = rect(0, 0, 1200, 800);
        assert_eq!(
            position(rect(30, 50, 900, 400), work, (436, 44), 8),
            (464, 408)
        );
        assert_eq!(
            position(rect(30, 50, 900, 748), work, (436, 44), 8),
            (464, 756)
        );
    }

    #[test]
    fn flips_above_and_clamps_to_negative_monitor_work_area() {
        let work = rect(-1920, -200, 0, 840);
        assert_eq!(
            position(rect(-1890, 500, -1800, 830), work, (654, 66), 12),
            (-1920, 422)
        );
        assert_eq!(
            position(rect(-700, 10, 40, 300), work, (654, 66), 12),
            (-654, 312)
        );
    }

    #[test]
    fn full_screen_falls_inside_and_avoids_taskbar() {
        let work = rect(0, 0, 1920, 1040);
        assert_eq!(
            position(rect(0, 0, 1920, 1080), work, (436, 44), 8),
            (1484, 988)
        );
        let tiny = rect(30, 40, 230, 80);
        assert_eq!(position(tiny, tiny, (436, 44), 8), (30, 40));
    }
}
