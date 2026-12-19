use crate::{
    edit::{self, Marks, Pos},
    toolbar as bar,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    mem::size_of,
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{
            GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
        },
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

// Win32 can dispatch again during SetWindowPos, a popup menu, or destruction.
// Only hold a cloned Rc, never a map borrow, across these calls.
thread_local! {
    static PINS: RefCell<HashMap<HWND, Rc<Pin>>> = RefCell::new(HashMap::new());
}

// Destroy owned popups before the thread-local window registries are torn down.
pub fn shutdown() {
    let windows = PINS.with(|pins| pins.borrow().keys().copied().collect::<Vec<_>>());
    for hwnd in windows {
        unsafe {
            DestroyWindow(hwnd);
        }
    }
}

struct Pin {
    size: (i32, i32),
    pixels: Vec<u8>,
    scale: Cell<f64>,
    alpha: Cell<f64>,
    drag: Cell<Option<POINT>>,
    marks: RefCell<Marks>,
    toolbar: std::cell::OnceCell<bar::Toolbar>,
    editing: Cell<bool>,
}

fn zoom_step(fine: bool) -> f64 {
    if fine {
        1.05
    } else {
        1.12
    }
}

fn scaled((w, h): (i32, i32), scale: f64) -> (i32, i32) {
    let side = |n: i32| ((n as f64 * scale).round() as i32).max(1);
    (side(w), side(h))
}

// Bound the backing surface of a layered window, not the source bitmap.
fn limit_scale((w, h): (i32, i32), scale: f64) -> f64 {
    let max_side = 16384.0 / w.max(h) as f64;
    let max_area = (64.0 * 1024.0 * 1024.0 / (w as f64 * h as f64)).sqrt();
    scale.clamp(0.05, 8.0).min(max_side).min(max_area)
}

fn initial(size: (i32, i32), work: RECT, cursor: POINT) -> (f64, POINT) {
    let fit_x = (work.right - work.left) as f64 / size.0 as f64;
    let fit_y = (work.bottom - work.top) as f64 / size.1 as f64;
    let scale = limit_scale(size, 1.0).min(0.9 * fit_x.min(fit_y));
    let (w, h) = scaled(size, scale);
    let origin = POINT {
        x: (cursor.x - w / 2).clamp(work.left, work.right - w),
        y: (cursor.y - h / 2).clamp(work.top, work.bottom - h),
    };
    (scale, origin)
}

// Use actual rounded window dimensions so the image point under the cursor stays put.
fn anchored(rect: RECT, anchor: POINT, (w, h): (i32, i32)) -> POINT {
    let axis = |start: i32, end: i32, at: i32, new_len: i32| {
        let fraction = (at - start) as f64 / (end - start).max(1) as f64;
        at - (fraction * new_len as f64).round() as i32
    };
    POINT {
        x: axis(rect.left, rect.right, anchor.x, w),
        y: axis(rect.top, rect.bottom, anchor.y, h),
    }
}

fn point(lp: LPARAM) -> POINT {
    POINT {
        x: lp as i16 as i32,
        y: (lp >> 16) as i16 as i32,
    }
}

fn last_error(action: &str) -> String {
    format!("{action}：{}", std::io::Error::last_os_error())
}

/// Creates one pin on the calling thread. The caller continues pumping messages.
pub fn open(width: u32, height: u32, bgra: Vec<u8>) -> Result<(), String> {
    let bytes = width.checked_mul(height).and_then(|n| n.checked_mul(4));
    if bgra.is_empty() || bytes.map(|n| n as usize) != Some(bgra.len()) {
        return Err("贴图尺寸无效或 BGRA 数据长度不匹配".into());
    }
    unsafe {
        // Keep 100% in physical pixels without changing the host's DPI policy.
        let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let result = create((width as i32, height as i32), bgra, None, Marks::default());
        if !previous.is_null() {
            SetThreadDpiAwarenessContext(previous);
        }
        result
    }
}

pub fn from_capture(screen: RECT, pixels: Vec<u8>, marks: Marks) -> Result<(), String> {
    let size = (screen.right - screen.left, screen.bottom - screen.top);
    if size.0 <= 0
        || size.1 <= 0
        || (size.0 as usize)
            .checked_mul(size.1 as usize)
            .and_then(|n| n.checked_mul(4))
            != Some(pixels.len())
    {
        return Err("无效的截图数据".into());
    }
    unsafe {
        create(
            size,
            pixels,
            Some(POINT {
                x: screen.left,
                y: screen.top,
            }),
            marks,
        )
    }
}

unsafe fn create(
    size: Pos,
    pixels: Vec<u8>,
    at: Option<POINT>,
    marks: Marks,
) -> Result<(), String> {
    let class = WNDCLASSW {
        style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
        lpfnWndProc: Some(window_proc),
        hInstance: GetModuleHandleW(null()),
        hCursor: LoadCursorW(null_mut(), IDC_SIZEALL),
        lpszClassName: w!("Prism.Pin"),
        ..Default::default()
    };
    if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(last_error("注册贴图窗口失败"));
    }
    let mut cursor = POINT::default();
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetCursorPos(&mut cursor) == 0
        || GetMonitorInfoW(
            MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        ) == 0
    {
        return Err(last_error("获取贴图工作区失败"));
    }
    let work = monitor.rcWork;
    if work.right <= work.left || work.bottom <= work.top {
        return Err("显示器工作区无效".into());
    }
    let (scale, origin) = if let Some(p) = at {
        (limit_scale(size, 1.), p)
    } else {
        initial(size, work, cursor)
    };
    let (w, h) = scaled(size, scale);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        class.lpszClassName,
        w!("贴图"),
        WS_POPUP,
        origin.x,
        origin.y,
        w,
        h,
        null_mut(),
        null_mut(),
        class.hInstance,
        null(),
    );
    if hwnd.is_null() {
        return Err(last_error("创建贴图窗口失败"));
    }
    if SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == 0 {
        let error = last_error("初始化贴图透明度失败");
        DestroyWindow(hwnd);
        return Err(error);
    }
    let pin = Rc::new(Pin {
        size,
        pixels,
        scale: Cell::new(scale),
        alpha: Cell::new(255.0),
        drag: Cell::new(None),
        marks: RefCell::new(marks),
        toolbar: std::cell::OnceCell::new(),
        editing: Cell::new(false),
    });
    PINS.with(|pins| pins.borrow_mut().insert(hwnd, pin));
    ShowWindow(hwnd, SW_SHOW);
    Ok(())
}

impl Pin {
    unsafe fn refresh(&self, hwnd: HWND) {
        if !self.editing.get() {
            return;
        }
        let Some(bar) = self.toolbar.get() else {
            return;
        };
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r) != 0 {
            let (tool, undo) = {
                let m = self.marks.borrow();
                (m.tool, m.can_undo())
            };
            bar.show(r, tool, undo);
        }
    }
    unsafe fn toggle(&self, hwnd: HWND) {
        if self.editing.replace(false) {
            {
                let mut marks = self.marks.borrow_mut();
                marks.tool = 0;
                marks.cancel();
            }
            if let Some(toolbar) = self.toolbar.get() {
                toolbar.hide();
            }
            InvalidateRect(hwnd, null(), 0);
        } else {
            if self.toolbar.get().is_none() {
                match bar::Toolbar::new(hwnd, true) {
                    Ok(t) => {
                        let _ = self.toolbar.set(t);
                    }
                    Err(e) => {
                        edit::error(hwnd, e);
                        return;
                    }
                }
            }
            self.editing.set(true);
            self.refresh(hwnd);
        }
    }
    fn image_point(&self, lp: LPARAM) -> Pos {
        let p = point(lp);
        let scale = self.scale.get();
        let axis = |v: i32, n: i32| ((v as f64 / scale).floor() as i32).clamp(0, n - 1);
        (axis(p.x, self.size.0), axis(p.y, self.size.1))
    }
    unsafe fn command(&self, hwnd: HWND, id: usize) {
        if self.marks.borrow().drawing() || self.drag.get().is_some() {
            return;
        }
        if self.editing.get() && self.marks.borrow_mut().command(id) {
            InvalidateRect(hwnd, null(), 0);
            self.refresh(hwnd);
            return;
        }
        match id {
            TOOLS => self.toggle(hwnd),
            bar::CLOSE if self.editing.get() => self.toggle(hwnd),
            bar::COPY | bar::SAVE => {
                let marks = self.marks.borrow().clone();
                if let Some(t) = self.toolbar.get() {
                    t.hide();
                }
                if let Err(e) = edit::output(hwnd, id, self.size, self.pixels.clone(), &marks) {
                    edit::error(hwnd, e);
                }
                self.refresh(hwnd);
            }
            COPY => {
                if let Err(e) =
                    crate::native::copy(self.size.0 as u32, self.size.1 as u32, &self.pixels)
                {
                    edit::error(hwnd, e);
                }
            }
            RESET => self.zoom(hwnd, 1., None),
            RESET_ALPHA => self.opacity(hwnd, 255.),
            CLOSE => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }

    unsafe fn paint(&self, hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        if dc.is_null() {
            return;
        }
        let mut rect = RECT::default();
        let (w, h) = self.size;
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // Top-down BI_RGB ignores the fourth byte.
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let mut failed = GetClientRect(hwnd, &mut rect) == 0;
        if rect.right > 0 && rect.bottom > 0 && ps.rcPaint.right > ps.rcPaint.left {
            if rect.right < w || rect.bottom < h {
                SetStretchBltMode(dc, HALFTONE);
                SetBrushOrgEx(dc, 0, 0, null_mut());
            } else {
                SetStretchBltMode(dc, COLORONCOLOR);
            }
            failed = StretchDIBits(
                dc,
                0,
                0,
                rect.right,
                rect.bottom,
                0,
                0,
                w,
                h,
                self.pixels.as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            ) <= 0;
            if !failed {
                failed = !self.marks.borrow().draw(dc, rect, self.scale.get());
            }
        }
        EndPaint(hwnd, &ps);
        if failed {
            crate::native::report("绘制贴图失败".into());
        }
    }

    unsafe fn zoom(&self, hwnd: HWND, requested: f64, anchor: Option<POINT>) {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return;
        }
        let scale = limit_scale(self.size, requested);
        if anchor.is_none() && scale < 1.0 {
            crate::native::report("原图超过贴图窗口的安全尺寸，无法恢复 100%".into());
            return;
        }
        let (w, h) = scaled(self.size, scale);
        let pos = match anchor {
            Some(at) => anchored(rect, at, (w, h)),
            None => POINT {
                x: rect.left + (rect.right - rect.left - w) / 2,
                y: rect.top + (rect.bottom - rect.top - h) / 2,
            },
        };
        if SetWindowPos(
            hwnd,
            null_mut(),
            pos.x,
            pos.y,
            w,
            h,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS,
        ) != 0
        {
            self.scale.set(scale);
            if let Some(offset) = self.drag.get() {
                self.drag.set(Some(POINT {
                    x: offset.x + rect.left - pos.x,
                    y: offset.y + rect.top - pos.y,
                }));
            }
        } else {
            crate::native::report(last_error("缩放贴图失败"));
        }
    }

    unsafe fn opacity(&self, hwnd: HWND, alpha: f64) {
        let alpha = alpha.clamp(40.0, 255.0);
        if SetLayeredWindowAttributes(hwnd, 0, alpha.round() as u8, LWA_ALPHA) != 0 {
            self.alpha.set(alpha);
        } else {
            crate::native::report(last_error("调整贴图透明度失败"));
        }
    }
}

const COPY: usize = 1;
const RESET: usize = 2;
const RESET_ALPHA: usize = 3;
const CLOSE: usize = 4;
const TOOLS: usize = 5;

unsafe fn menu(hwnd: HWND, lp: LPARAM, editing: bool) {
    let mut at = point(lp);
    if lp == -1 {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return;
        }
        at.x = rect.left + (rect.right - rect.left) / 2;
        at.y = rect.top + (rect.bottom - rect.top) / 2;
    }
    let popup = CreatePopupMenu();
    if popup.is_null() {
        crate::native::report(last_error("创建贴图菜单失败"));
        return;
    }
    let ok = AppendMenuW(
        popup,
        MF_STRING,
        TOOLS,
        if editing {
            w!("收起工具条(&T)	Space")
        } else {
            w!("显示工具条(&T)	Space")
        },
    ) != 0
        && AppendMenuW(popup, MF_STRING, bar::COPY, w!("复制当前图片(&P)	Ctrl+C")) != 0
        && AppendMenuW(popup, MF_STRING, bar::SAVE, w!("另存为 PNG(&S)	Ctrl+S")) != 0
        && AppendMenuW(popup, MF_STRING, COPY, w!("复制原图(&C)")) != 0
        && AppendMenuW(popup, MF_STRING, RESET, w!("恢复 100%(&R)")) != 0
        && AppendMenuW(popup, MF_STRING, RESET_ALPHA, w!("恢复不透明(&O)")) != 0
        && AppendMenuW(popup, MF_SEPARATOR, 0, null()) != 0
        && AppendMenuW(popup, MF_STRING, CLOSE, w!("关闭(&X)\tEsc")) != 0;
    if ok {
        // Let Windows send WM_COMMAND to the owner, even with nested dispatch.
        TrackPopupMenu(popup, TPM_RIGHTBUTTON, at.x, at.y, 0, hwnd, null());
    }
    DestroyMenu(popup);
    if !ok {
        crate::native::report("初始化贴图菜单失败".into());
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCDESTROY {
        PINS.with(|pins| pins.borrow_mut().remove(&hwnd));
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let Some(pin) = PINS.with(|pins| pins.borrow().get(&hwnd).cloned()) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    match msg {
        WM_PAINT => pin.paint(hwnd),
        WM_ERASEBKGND => return 1,
        WM_MOVE | WM_SIZE => {
            pin.refresh(hwnd);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_SETCURSOR if pin.marks.borrow().tool != 0 => {
            SetCursor(LoadCursorW(null_mut(), IDC_CROSS));
            return 1;
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if msg == WM_LBUTTONDOWN || pin.editing.get() => {
            if pin.marks.borrow().tool != 0 {
                pin.marks.borrow_mut().begin(pin.image_point(lp));
            } else {
                pin.drag.set(Some(point(lp)));
            }
            SetCapture(hwnd);
        }
        WM_MOUSEMOVE if GetCapture() == hwnd && pin.marks.borrow().drawing() => {
            pin.marks
                .borrow_mut()
                .update(pin.image_point(lp), edit::bounds(pin.size));
            InvalidateRect(hwnd, null(), 0);
        }
        WM_MOUSEMOVE if GetCapture() == hwnd => {
            let mut cursor = POINT::default();
            if let Some(offset) = pin.drag.get() {
                if GetCursorPos(&mut cursor) != 0 {
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        cursor.x - offset.x,
                        cursor.y - offset.y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
        WM_LBUTTONUP | WM_CANCELMODE => {
            if pin.marks.borrow().drawing() {
                {
                    let mut marks = pin.marks.borrow_mut();
                    if msg == WM_LBUTTONUP {
                        marks.update(pin.image_point(lp), edit::bounds(pin.size));
                        marks.finish();
                    } else {
                        marks.cancel();
                    }
                }
                InvalidateRect(hwnd, null(), 0);
                pin.refresh(hwnd);
            }
            pin.drag.set(None);
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
        }
        WM_CAPTURECHANGED => {
            pin.drag.set(None);
            if pin.marks.borrow().drawing() {
                pin.marks.borrow_mut().cancel();
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_MOUSEWHEEL if pin.marks.borrow().drawing() => return 0,
        WM_MOUSEWHEEL => {
            const MK_CONTROL: usize = 0x0008;
            let steps = (wp >> 16) as i16 as f64 / WHEEL_DELTA as f64;
            if wp & MK_CONTROL != 0 {
                pin.opacity(hwnd, pin.alpha.get() + steps * 16.0);
            } else {
                pin.zoom(
                    hwnd,
                    pin.scale.get()
                        * zoom_step(crate::settings::get(crate::settings::Flag::FineZoom))
                            .powf(steps),
                    Some(point(lp)),
                );
            }
        }
        WM_CONTEXTMENU => menu(hwnd, lp, pin.editing.get()),
        WM_COMMAND => pin.command(hwnd, wp),
        WM_LBUTTONDBLCLK | WM_CLOSE => {
            DestroyWindow(hwnd);
        }
        WM_KEYDOWN if wp == VK_ESCAPE as usize => {
            if pin.editing.get() {
                pin.toggle(hwnd);
            } else {
                DestroyWindow(hwnd);
            }
        }
        WM_KEYDOWN if wp == VK_SPACE as usize && lp & (1 << 30) == 0 => pin.command(hwnd, TOOLS),
        WM_KEYDOWN => {
            if let Some(id) = edit::shortcut(wp) {
                pin.command(hwnd, id);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

#[cfg(test)]
pub unsafe fn verify_pinned_edit(origin: Pos) {
    let (hwnd, pin) = PINS.with(|map| {
        let pins = map.borrow();
        let (&h, p) = pins.iter().next().unwrap();
        (h, p.clone())
    });
    let mut r = RECT::default();
    GetWindowRect(hwnd, &mut r);
    assert_eq!(
        (r.left, r.top, r.right - r.left, r.bottom - r.top),
        (origin.0, origin.1, 320, 200)
    );
    assert!(pin.marks.borrow().can_undo());
    SendMessageW(hwnd, WM_COMMAND, TOOLS, 0);
    let toolbar = pin.toolbar.get().unwrap().hwnd();
    assert_ne!(IsWindowVisible(toolbar), 0);
    SendMessageW(hwnd, WM_COMMAND, bar::UNDO, 0);
    assert!(!pin.marks.borrow().can_undo());
    SendMessageW(hwnd, WM_MOUSEWHEEL, 120 << 16, 0);
    SendMessageW(hwnd, WM_COMMAND, bar::ARROW, 0);
    SendMessageW(hwnd, WM_LBUTTONDOWN, 1, (20 << 16) | 15);
    SendMessageW(hwnd, WM_MOUSEMOVE, 1, (60 << 16) | 90);
    SendMessageW(hwnd, WM_LBUTTONUP, 0, (60 << 16) | 90);
    UpdateWindow(hwnd);
    SendMessageW(hwnd, WM_COMMAND, bar::CLOSE, 0);
    assert_eq!(IsWindowVisible(toolbar), 0);
    assert_ne!(IsWindowVisible(hwnd), 0);
    SendMessageW(hwnd, WM_KEYDOWN, VK_SPACE as usize, 0);
    assert_ne!(IsWindowVisible(toolbar), 0);
    assert!(pin.marks.borrow().can_undo());
    SendMessageW(hwnd, WM_CLOSE, 0, 0);
    assert_eq!(IsWindow(toolbar), 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "creates native test windows on the interactive desktop"]
    fn native_pin_lifecycle() {
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            for _ in 0..2 {
                open(120, 80, [198, 225, 118, 255].repeat(120 * 80)).unwrap();
            }
            let windows = PINS.with(|pins| pins.borrow().keys().copied().collect::<Vec<_>>());
            assert_eq!(windows.len(), 2);
            for hwnd in windows {
                assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST, 0);
                UpdateWindow(hwnd);
                let mut r = RECT::default();
                assert_ne!(GetWindowRect(hwnd, &mut r), 0);
                let anchor = (r.left as u16 as isize) | ((r.top as u16 as isize) << 16);
                SendMessageW(hwnd, WM_MOUSEWHEEL, 120 << 16, anchor);
                assert_ne!(GetWindowRect(hwnd, &mut r), 0);
                assert_eq!((r.right - r.left, r.bottom - r.top), (134, 90));
                SendMessageW(
                    hwnd,
                    WM_MOUSEWHEEL,
                    ((-120_i16 as u16 as usize) << 16) | 8,
                    anchor,
                );
                let mut opacity = 0;
                assert_ne!(
                    GetLayeredWindowAttributes(hwnd, null_mut(), &mut opacity, null_mut()),
                    0
                );
                assert_eq!(opacity, 239);
                SendMessageW(hwnd, WM_COMMAND, RESET, 0);
                assert_ne!(GetWindowRect(hwnd, &mut r), 0);
                assert_eq!((r.right - r.left, r.bottom - r.top), (120, 80));
                SendMessageW(hwnd, WM_KEYDOWN, VK_ESCAPE as usize, 0);
                assert_eq!(IsWindow(hwnd), 0);
            }
            PINS.with(|pins| assert!(pins.borrow().is_empty()));
        }
    }

    #[test]
    fn fits_work_area_on_negative_monitor() {
        let work = RECT {
            left: -1920,
            top: -100,
            right: 0,
            bottom: 900,
        };
        let (scale, pos) = initial((4000, 2000), work, POINT { x: -1, y: -99 });
        assert_eq!(scaled((4000, 2000), scale), (1728, 864));
        assert_eq!((pos.x, pos.y), (-1728, -100));
        let (scale, pos) = initial((200, 100), work, POINT { x: -1000, y: 500 });
        assert_eq!(scale, 1.0);
        assert_eq!((pos.x, pos.y), (-1100, 450));
    }

    #[test]
    fn zoom_preserves_anchor_across_screen_origin() {
        let rect = RECT {
            left: -120,
            top: -80,
            right: 80,
            bottom: 20,
        };
        let cursor = point(((-5_i16 as u16 as isize) << 16) | (-70_i16 as u16 as isize));
        let pos = anchored(rect, cursor, (400, 200));
        assert_eq!((pos.x, pos.y), (-170, -155));
        let pos = anchored(rect, cursor, (101, 51));
        assert_eq!((pos.x, pos.y), (-95, -43));
    }

    #[test]
    fn scale_limits_keep_thin_images_visible() {
        assert_eq!(scaled((100, 100), zoom_step(true)), (105, 105));
        assert_eq!(scaled((100, 100), zoom_step(false)), (112, 112));
        assert_eq!(scaled((1, 300), limit_scale((1, 300), 0.0)), (1, 15));
        assert_eq!(limit_scale((100, 100), 100.0), 8.0);
        assert_eq!(limit_scale((8192, 8192), 2.0), 1.0);
    }

    #[test]
    fn rejects_invalid_input_before_creating_windows() {
        assert!(open(0, 1, vec![]).is_err());
        assert!(open(u32::MAX, u32::MAX, vec![0; 4]).is_err());
        assert!(open(1, 1, vec![0; 5]).is_err());
    }
}
