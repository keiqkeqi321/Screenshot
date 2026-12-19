#[path = "picker.rs"]
mod picker;
use crate::settings::{self, Flag};
use crate::{
    edit::{self, Dib, Marks, Pos},
    toolbar as bar,
};
use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    ptr::{null, null_mut},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{
            GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
            WPARAM,
        },
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

// Only the native message thread owns windows. Never borrow the slot across a Win32 call.
thread_local! {
    static ACTIVE: RefCell<Option<Rc<Overlay>>> = const { RefCell::new(None) };
}

// Cover creation and synchronous re-entry too, before ACTIVE has a window.
static BUSY: AtomicBool = AtomicBool::new(false);
struct Session;
impl Drop for Session {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum Drag {
    New(Pos, Option<RECT>),
    Move(RECT, Pos),
    Resize(RECT, Pos, Pos),
    Draw,
}

// Each axis is -1 on the near edge, +1 on the far edge and 0 in the middle.
fn hit(r: RECT, p: Pos) -> Option<Pos> {
    fn edge(a: i32, b: i32, v: i32) -> Option<i32> {
        if v < a - 5 || v > b + 5 {
            return None;
        }
        let d = (v - a).abs();
        let e = (v - b).abs();
        Some(if d.min(e) <= 5 && (b - a > 12 || v <= a || v >= b) {
            if d <= e {
                -1
            } else {
                1
            }
        } else {
            0
        })
    }
    Some((edge(r.left, r.right, p.0)?, edge(r.top, r.bottom, p.1)?))
}

fn adjust(drag: Drag, p: Pos, size: Pos) -> Option<RECT> {
    match drag {
        Drag::New(a, _) => Some(selection(a, p, size)),
        Drag::Move(mut r, a) => {
            let dx = (p.0 - a.0).clamp(-r.left, size.0 - r.right);
            let dy = (p.1 - a.1).clamp(-r.top, size.1 - r.bottom);
            r.left += dx;
            r.right += dx;
            r.top += dy;
            r.bottom += dy;
            Some(r)
        }
        Drag::Resize(mut r, a, (x, y)) => {
            let (dx, dy) = (p.0 - a.0, p.1 - a.1);
            if x < 0 {
                r.left = (r.left + dx).clamp(0, r.right - 1);
            }
            if x > 0 {
                r.right = (r.right + dx).clamp(r.left + 1, size.0);
            }
            if y < 0 {
                r.top = (r.top + dy).clamp(0, r.bottom - 1);
            }
            if y > 0 {
                r.bottom = (r.bottom + dy).clamp(r.top + 1, size.1);
            }
            Some(r)
        }
        Drag::Draw => None,
    }
}

struct Overlay {
    hwnd: HWND,
    origin: Pos,
    size: Pos,
    image: Dib,
    back: Dib,
    masked: Dib,
    mask_light: Cell<Option<bool>>,
    picking: Cell<bool>,
    pointer: Cell<Pos>,
    feedback: RefCell<String>,
    drag: Cell<Option<Drag>>,
    area: Cell<Option<RECT>>,
    marks: RefCell<Marks>,
    toolbar: bar::Toolbar,
    modal: Cell<bool>,
    ocr_result: RefCell<Option<mpsc::Receiver<Result<String, String>>>>,
    ocr_pending: Cell<bool>,
    _session: Session,
}

// F3 while editing acts on the visible selection, never on stale clipboard data.
pub fn pin_active() -> bool {
    let Some(s) = ACTIVE.with(|slot| slot.borrow().clone()) else {
        return false;
    };
    unsafe {
        s.command(bar::PIN);
    }
    true
}

pub fn shutdown() {
    if let Some(s) = ACTIVE.with(|slot| slot.borrow().clone()) {
        unsafe {
            s.close();
        }
    }
}

pub fn start() -> Result<(), String> {
    if BUSY.swap(true, Ordering::Acquire) {
        return Ok(());
    }
    let session = Session;
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(null()),
            hCursor: LoadCursorW(null_mut(), IDC_CROSS),
            lpszClassName: w!("Prism.CaptureOverlay"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!(
                "注册截图窗口失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > (i32::MAX / 4) as i64 {
            return Err("虚拟桌面尺寸无效或过大".into());
        }
        let image = Dib::new(w, h)?;
        let back = Dib::new(w, h)?;
        let masked = Dib::new(w, h)?;
        let screen = GetDC(null_mut());
        if screen.is_null() {
            return Err("无法获取桌面设备上下文".into());
        }
        let ok = BitBlt(image.dc, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT);
        ReleaseDC(null_mut(), screen);
        if ok == 0 || GdiFlush() == 0 {
            return Err("读取桌面快照失败".into());
        }

        // Keep the window hidden until its state is installed.
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.lpszClassName,
            null(),
            WS_POPUP,
            x,
            y,
            w,
            h,
            null_mut(),
            null_mut(),
            class.hInstance,
            null(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "创建截图窗口失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        let toolbar = match bar::Toolbar::new(hwnd, false) {
            Ok(toolbar) => toolbar,
            Err(e) => {
                DestroyWindow(hwnd);
                return Err(e);
            }
        };
        ACTIVE.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(Overlay {
                hwnd,
                origin: (x, y),
                size: (w, h),
                image,
                back,
                masked,
                mask_light: Cell::new(None),
                picking: Cell::new(false),
                pointer: Cell::new((0, 0)),
                feedback: RefCell::default(),
                drag: Cell::new(None),
                area: Cell::new(None),
                marks: RefCell::default(),
                toolbar,
                modal: Cell::new(false),
                ocr_result: RefCell::new(None),
                ocr_pending: Cell::new(false),
                _session: session,
            }));
        });
        if let Some(s) = ACTIVE.with(|slot| slot.borrow().clone()) {
            let mut p = POINT::default();
            if GetCursorPos(&mut p) != 0 {
                s.pointer.set(s.pixel((p.x - x, p.y - y)));
            }
        }
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        UpdateWindow(hwnd);
    }
    Ok(())
}

fn selection(a: Pos, b: Pos, (w, h): Pos) -> RECT {
    RECT {
        left: a.0.min(b.0).clamp(0, w),
        top: a.1.min(b.1).clamp(0, h),
        right: a.0.max(b.0).clamp(0, w),
        bottom: a.1.max(b.1).clamp(0, h),
    }
}

fn crop(pixels: &[u8], width: i32, r: RECT) -> Result<Vec<u8>, String> {
    let stride = width as usize * 4;
    let bytes = (r.right - r.left) as usize * 4;
    let mut out = Vec::new();
    out.try_reserve_exact(bytes * (r.bottom - r.top) as usize)
        .map_err(|_| "内存不足，无法裁剪截图")?;
    for y in r.top..r.bottom {
        let offset = y as usize * stride + r.left as usize * 4;
        out.extend_from_slice(&pixels[offset..offset + bytes]);
    }
    Ok(out)
}

impl Overlay {
    unsafe fn raw_mouse(&self, lp: LPARAM) -> Pos {
        // Mouse messages pack signed client coordinates into two 16-bit words.
        let mut p = POINT::default();
        let (x, y) = if (self.size.0 > 32767 || self.size.1 > 32767) && GetCursorPos(&mut p) != 0 {
            (p.x - self.origin.0, p.y - self.origin.1)
        } else {
            (lp as i16 as i32, (lp >> 16) as i16 as i32)
        };
        (x, y)
    }
    unsafe fn mouse(&self, lp: LPARAM) -> Pos {
        let (x, y) = self.raw_mouse(lp);
        // Allow a drag to reach the exclusive right/bottom desktop boundary.
        let edge = |v: i32, limit: i32| if v >= limit - 1 { limit } else { v.max(0) };
        (edge(x, self.size.0), edge(y, self.size.1))
    }

    fn screen(&self, mut r: RECT) -> RECT {
        r.left += self.origin.0;
        r.right += self.origin.0;
        r.top += self.origin.1;
        r.bottom += self.origin.1;
        r
    }
    fn refresh_bar(&self) {
        if let Some(r) = self.area.get() {
            let (tool, undo) = {
                let m = self.marks.borrow();
                (m.tool, m.can_undo())
            };
            self.toolbar.show(
                self.screen(r),
                if self.ocr_pending.get() {
                    bar::OCR
                } else if self.picking.get() {
                    bar::PICKER
                } else {
                    tool
                },
                undo,
            );
        }
    }
    fn mode(&self, p: Pos) -> Drag {
        if let Some(r) = self.area.get() {
            if self.marks.borrow().tool != 0 && edit::contains(r, p) {
                return Drag::Draw;
            }
            if let Some(side) = hit(r, p) {
                return if side == (0, 0) {
                    Drag::Move(r, p)
                } else {
                    Drag::Resize(r, p, side)
                };
            }
        }
        Drag::New(p, self.area.get())
    }
    unsafe fn cursor(&self, p: Pos) {
        if self.picking.get() {
            SetCursor(LoadCursorW(null_mut(), IDC_CROSS));
            return;
        }
        let id = match self.drag.get().unwrap_or_else(|| self.mode(p)) {
            Drag::Move(..) => IDC_SIZEALL,
            Drag::Resize(_, _, (0, _)) => IDC_SIZENS,
            Drag::Resize(_, _, (_, 0)) => IDC_SIZEWE,
            Drag::Resize(_, _, (x, y)) if x == y => IDC_SIZENWSE,
            Drag::Resize(..) => IDC_SIZENESW,
            _ => IDC_CROSS,
        };
        SetCursor(LoadCursorW(null_mut(), id));
    }
    unsafe fn dirty(&self) {
        if let Some(mut r) = self.area.get() {
            InflateRect(&mut r, 180, 60);
            InvalidateRect(self.hwnd, &r, 0);
        }
    }
    unsafe fn change(&self, drag: Drag, p: Pos) {
        self.dirty_lens();
        if let Some(r) = adjust(drag, p, self.size) {
            self.dirty();
            if r.right > r.left && r.bottom > r.top {
                self.area.set(Some(r));
            } else if let Drag::New(_, previous) = drag {
                self.area.set(previous);
            }
        } else if let Some(r) = self.area.get() {
            self.marks.borrow_mut().update(p, r);
        }
        self.dirty();
    }
    fn pixel(&self, p: Pos) -> Pos {
        (p.0.clamp(0, self.size.0 - 1), p.1.clamp(0, self.size.1 - 1))
    }
    fn lens_visible(&self) -> bool {
        self.picking.get()
            || !self.feedback.borrow().is_empty()
            || (self.area.get().is_none() && settings::get(Flag::Lens))
    }
    unsafe fn lens_rect(&self) -> RECT {
        let p = self.pointer.get();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let point = POINT {
            x: p.0 + self.origin.0,
            y: p.1 + self.origin.1,
        };
        let mut monitor = edit::bounds(self.size);
        if GetMonitorInfoW(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST), &mut info) != 0 {
            monitor = info.rcMonitor;
            monitor.left -= self.origin.0;
            monitor.right -= self.origin.0;
            monitor.top -= self.origin.1;
            monitor.bottom -= self.origin.1;
        }
        picker::placement(p, monitor)
    }
    unsafe fn dirty_lens(&self) {
        if self.lens_visible() {
            InvalidateRect(self.hwnd, &self.lens_rect(), 0);
        }
    }
    unsafe fn point(&self, p: Pos) {
        let p = self.pixel(p);
        if p == self.pointer.get() {
            return;
        }
        let screen = POINT {
            x: p.0 + self.origin.0,
            y: p.1 + self.origin.1,
        };
        if MonitorFromPoint(screen, MONITOR_DEFAULTTONULL).is_null() {
            return;
        }
        self.dirty_lens();
        self.pointer.set(p);
        self.dirty_lens();
    }
    unsafe fn toggle_picker(&self) {
        if self.modal.get() || self.ocr_pending.get() || self.drag.get().is_some() {
            return;
        }
        self.dirty_lens();
        self.picking.set(!self.picking.get());
        self.feedback.borrow_mut().clear();
        self.dirty_lens();
        self.dirty();
        self.refresh_bar();
    }
    unsafe fn copy_color(&self) {
        if self.modal.get() || self.ocr_pending.get() || self.drag.get().is_some() {
            return;
        }
        let pixels =
            std::slice::from_raw_parts(self.image.bits, (self.size.0 * self.size.1 * 4) as usize);
        let Some(color) = picker::sample(pixels, self.size, self.pointer.get()) else {
            return;
        };
        let result = picker::copy_with(
            color,
            settings::get(Flag::Rgb),
            GetKeyState(VK_SHIFT.into()) < 0,
            |text| {
                arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(text))
                    .map_err(|e| format!("复制颜色失败：{e}"))
            },
        );
        self.dirty_lens();
        let message = result.unwrap_or_else(|e| e);
        crate::native::report(message.clone());
        *self.feedback.borrow_mut() = message;
        self.dirty_lens();
        SetTimer(self.hwnd, 73, 1800, None);
    }

    unsafe fn recognize(&self) {
        if self.modal.get()
            || self.ocr_pending.get()
            || self.picking.get()
            || self.drag.get().is_some()
        {
            return;
        }
        let Some(r) = self.area.get() else {
            return;
        };
        let (width, height) = (r.right - r.left, r.bottom - r.top);
        if width <= 0 || height <= 0 {
            self.status("请先框选要识别的文字区域".into());
            return;
        }
        let pixels = unsafe {
            let pixels = std::slice::from_raw_parts(
                self.image.bits,
                self.size.0 as usize * self.size.1 as usize * 4,
            );
            match crop(pixels, self.size.0, r) {
                Ok(pixels) => pixels,
                Err(e) => {
                    self.status(e);
                    return;
                }
            }
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        *self.ocr_result.borrow_mut() = Some(receiver);
        self.ocr_pending.set(true);
        self.refresh_bar();
        self.status("正在识别截图文字…".into());
        if SetTimer(self.hwnd, 74, 100, None) == 0 {
            self.ocr_result.borrow_mut().take();
            self.ocr_pending.set(false);
            self.refresh_bar();
            self.status("无法启动文字识别，请重新截图".into());
            return;
        }
        if let Err(e) = thread::Builder::new()
            .name("Prism OCR".into())
            .spawn(move || {
                let _ = sender.send(crate::ocr::recognize((width, height), pixels));
            })
        {
            KillTimer(self.hwnd, 74);
            self.ocr_result.borrow_mut().take();
            self.ocr_pending.set(false);
            self.refresh_bar();
            self.status(format!("无法启动文字识别：{e}"));
        }
    }

    fn status(&self, message: String) {
        crate::native::report(message.clone());
        unsafe {
            self.dirty_lens();
            *self.feedback.borrow_mut() = message;
            self.dirty_lens();
            SetTimer(self.hwnd, 73, 3000, None);
        }
    }

    unsafe fn ocr_ready(&self) {
        self.ocr_ready_with(|text| {
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(text))
                .map_err(|e| format!("复制识别文字失败：{e}"))
        });
    }

    unsafe fn ocr_ready_with(&self, write: impl FnOnce(String) -> Result<(), String>) {
        let result = {
            let receiver = self.ocr_result.borrow();
            let Some(receiver) = receiver.as_ref() else {
                return;
            };
            match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("文字识别意外中断，请重试".into()),
            }
        };
        KillTimer(self.hwnd, 74);
        self.ocr_result.borrow_mut().take();
        if !self.ocr_pending.replace(false) {
            return;
        }
        self.refresh_bar();
        if !ACTIVE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|s| std::ptr::eq(self, s.as_ref()))
        }) {
            return;
        }
        match result {
            Ok(text) if text.trim().is_empty() => self.status("未识别到文字，请重新框选".into()),
            Ok(text) => self.status(
                write(text)
                    .err()
                    .unwrap_or_else(|| "文字已识别并复制".into()),
            ),
            Err(e) => self.status(e),
        }
    }

    unsafe fn export(&self, id: usize, r: RECT) -> Result<bool, String> {
        let pixels =
            std::slice::from_raw_parts(self.image.bits, (self.size.0 * self.size.1 * 4) as usize);
        let raw = crop(pixels, self.size.0, r)?;
        let size = (r.right - r.left, r.bottom - r.top);
        let marks = self.marks.borrow().for_pin(r);
        if id == bar::PIN {
            crate::pin::from_capture(self.screen(r), raw, marks)?;
            crate::native::report(format!("已钉住  {} × {} px", size.0, size.1));
            return Ok(true);
        }
        edit::output(self.hwnd, id, size, raw, &marks)
    }
    unsafe fn command(&self, id: usize) {
        if self.modal.get() || self.drag.get().is_some() {
            return;
        }
        if self.ocr_pending.get() && id != bar::CLOSE {
            return;
        }
        if id == bar::PICKER {
            self.toggle_picker();
            return;
        }
        if self.picking.get() {
            if id == bar::CLOSE {
                self.toggle_picker();
            }
            return;
        }
        let Some(r) = self.area.get() else {
            return;
        };
        if self.marks.borrow_mut().command(id) {
            self.dirty();
            self.refresh_bar();
            return;
        }
        match id {
            bar::OCR => self.recognize(),
            bar::CLOSE => self.close(),
            bar::PIN | bar::COPY | bar::SAVE => {
                self.modal.set(true);
                self.toolbar.hide();
                let result = self.export(id, r);
                if let Err(e) = &result {
                    edit::error(self.hwnd, e.clone());
                }
                self.modal.set(false);
                if IsWindow(self.hwnd) != 0 {
                    if matches!(result, Ok(true)) {
                        self.close();
                    } else {
                        self.refresh_bar();
                    }
                }
            }
            _ => {}
        }
    }

    unsafe fn paint(&self, target: HDC, dirty: RECT) -> bool {
        let dc = self.back.dc;
        let (x, y) = (dirty.left, dirty.top);
        let (w, h) = (dirty.right - x, dirty.bottom - y);
        if w <= 0 || h <= 0 {
            return true;
        }
        let light = settings::get(Flag::LightMask);
        if self.mask_light.get() != Some(light) {
            let blend = BLENDFUNCTION {
                SourceConstantAlpha: if light { 220 } else { 155 },
                ..Default::default()
            };
            if PatBlt(self.masked.dc, 0, 0, self.size.0, self.size.1, BLACKNESS) == 0
                || AlphaBlend(
                    self.masked.dc,
                    0,
                    0,
                    self.size.0,
                    self.size.1,
                    self.image.dc,
                    0,
                    0,
                    self.size.0,
                    self.size.1,
                    blend,
                ) == 0
            {
                return false;
            }
            self.mask_light.set(Some(light));
        }
        let saved = SaveDC(dc);
        if saved == 0 {
            return false;
        }
        let ok = self.paint_region(dirty);
        RestoreDC(dc, saved);
        ok && BitBlt(target, x, y, w, h, dc, x, y, SRCCOPY) != 0
    }

    unsafe fn paint_region(&self, dirty: RECT) -> bool {
        let dc = self.back.dc;
        IntersectClipRect(dc, dirty.left, dirty.top, dirty.right, dirty.bottom);
        // Selection pixels come straight from the snapshot, skip the mask underneath.
        let clip = SaveDC(dc);
        if clip == 0 {
            return false;
        }
        if let Some(r) = self.area.get() {
            ExcludeClipRect(dc, r.left, r.top, r.right, r.bottom);
        }
        let ok = BitBlt(
            dc,
            dirty.left,
            dirty.top,
            dirty.right - dirty.left,
            dirty.bottom - dirty.top,
            self.masked.dc,
            dirty.left,
            dirty.top,
            SRCCOPY,
        ) != 0;
        if RestoreDC(dc, clip) == 0 || !ok {
            return false;
        }
        if let Some(r) = self.area.get() {
            let (sw, sh) = (r.right - r.left, r.bottom - r.top);
            if sw > 0 && sh > 0 {
                let mut visible = RECT::default();
                let intersects = IntersectRect(&mut visible, &r, &dirty) != 0;
                if intersects
                    && BitBlt(
                        dc,
                        visible.left,
                        visible.top,
                        visible.right - visible.left,
                        visible.bottom - visible.top,
                        self.image.dc,
                        visible.left,
                        visible.top,
                        SRCCOPY,
                    ) == 0
                {
                    return false;
                }
                if !matches!(self.drag.get(), Some(Drag::New(..)))
                    && !self.marks.borrow().draw(dc, r, 1.)
                {
                    return false;
                }
                let brush = GetStockObject(DC_BRUSH);
                SetDCBrushColor(dc, 0x00c3d568);
                let mut frame = r;
                InflateRect(&mut frame, 1, 1);
                FrameRect(dc, &frame, brush);
                if self.drag.get().is_none() && self.marks.borrow().tool == 0 {
                    for x in [r.left, r.left + sw / 2, r.right] {
                        for y in [r.top, r.top + sh / 2, r.bottom] {
                            if x == r.left + sw / 2 && y == r.top + sh / 2 {
                                continue;
                            }
                            let handle = RECT {
                                left: x - 4,
                                top: y - 4,
                                right: x + 5,
                                bottom: y + 5,
                            };
                            SetDCBrushColor(dc, 0x00c3d568);
                            FillRect(dc, &handle, brush);
                            SetDCBrushColor(dc, 0x00232119);
                            FrameRect(dc, &handle, brush);
                        }
                    }
                }
                if settings::get(Flag::Dimensions) {
                    self.label((r.left, r.top), sw, sh);
                }
            }
        }
        if self.lens_visible() {
            let pixels = std::slice::from_raw_parts(
                self.image.bits,
                (self.size.0 * self.size.1 * 4) as usize,
            );
            picker::draw(
                dc,
                pixels,
                self.size,
                self.pointer.get(),
                self.origin,
                self.lens_rect(),
                &self.feedback.borrow(),
                self.picking.get(),
                settings::get(Flag::Rgb),
            );
        }
        true
    }

    unsafe fn label(&self, (x, y): Pos, w: i32, h: i32) {
        let dc = self.back.dc;
        let text: Vec<u16> = format!("{w} × {h}").encode_utf16().collect();
        let mut size = SIZE::default();
        GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
        let (tw, th) = (size.cx + 16, size.cy + 10);
        // Stay on the cursor's monitor even when the virtual desktop has gaps.
        let (ox, oy) = self.origin;
        let p = POINT {
            x: ox + x.min(self.size.0 - 1),
            y: oy + y.min(self.size.1 - 1),
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut info) == 0 {
            return;
        }
        let m = info.rcMonitor;
        let place = |v: i32, len: i32, lo: i32, hi: i32| {
            if v + 14 + len <= hi {
                v + 14
            } else {
                (v - 14 - len).max(lo)
            }
        };
        let left = place(p.x, tw, m.left, m.right) - ox;
        let top = if p.y - th - 12 >= m.top {
            p.y - th - 12
        } else {
            place(p.y, th, m.top, m.bottom)
        } - oy;
        let rect = RECT {
            left,
            top,
            right: left + tw,
            bottom: top + th,
        };
        SetBkColor(dc, 0x00302516);
        SetTextColor(dc, 0x00fff7cd);
        ExtTextOutW(
            dc,
            left + 8,
            top + 5,
            ETO_OPAQUE,
            &rect,
            text.as_ptr(),
            text.len() as u32,
            null(),
        );
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(s) = ACTIVE.with(|slot| slot.borrow().as_ref().filter(|s| s.hwnd == hwnd).cloned())
    else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let drag = s.drag.get();
    match msg {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let ok = !dc.is_null() && s.paint(dc, ps.rcPaint);
            EndPaint(hwnd, &ps);
            if !ok {
                s.close();
                crate::native::report("绘制截图浮层失败".into());
            }
        }
        WM_LBUTTONDOWN if !s.modal.get() && !s.ocr_pending.get() => {
            s.point(s.raw_mouse(lp));
            if s.picking.get() {
                s.copy_color();
                return 0;
            }
            s.dirty_lens();
            s.feedback.borrow_mut().clear();
            let p = s.mouse(lp);
            let mode = s.mode(p);
            if matches!(mode, Drag::Draw) {
                s.marks.borrow_mut().begin(p);
            }
            s.drag.set(Some(mode));
            s.toolbar.hide();
            s.dirty();
            SetCapture(hwnd);
            if GetCapture() != hwnd {
                s.close();
            }
        }
        WM_MOUSEMOVE => {
            s.point(s.raw_mouse(lp));
            let p = s.mouse(lp);
            s.cursor(p);
            if let Some(d) = drag {
                s.change(d, p);
            }
        }
        WM_LBUTTONUP => {
            let Some(d) = drag else { return 0 };
            let p = s.mouse(lp);
            s.change(d, p);
            if let Drag::New(a, _) = d {
                if a.0 != p.0 && a.1 != p.1 {
                    *s.marks.borrow_mut() = Marks::default();
                }
            }
            s.marks.borrow_mut().finish();
            // ReleaseCapture synchronously sends WM_CAPTURECHANGED. Commit first.
            s.drag.set(None);
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            s.dirty();
            s.refresh_bar();
        }
        WM_COMMAND => s.command(wp),
        WM_TIMER if wp == 74 => s.ocr_ready(),
        WM_KEYDOWN | WM_SYSKEYDOWN if wp == VK_ESCAPE as usize && !s.modal.get() => {
            if s.picking.get() {
                s.toggle_picker();
            } else {
                s.close();
            }
        }
        WM_KEYDOWN => {
            let plain = GetKeyState(VK_CONTROL.into()) >= 0 && GetKeyState(VK_MENU.into()) >= 0;
            if plain && wp == VK_P as usize {
                if lp & (1 << 30) == 0 {
                    s.toggle_picker();
                }
            } else if plain && wp == VK_C as usize {
                if lp & (1 << 30) == 0 {
                    s.copy_color();
                }
            } else if plain && wp == VK_O as usize && lp & (1 << 30) == 0 {
                s.recognize();
            } else if s.picking.get() && plain {
                let (x, y) = s.pointer.get();
                let next = match wp as u16 {
                    VK_LEFT => (x - 1, y),
                    VK_RIGHT => (x + 1, y),
                    VK_UP => (x, y - 1),
                    VK_DOWN => (x, y + 1),
                    _ => (x, y),
                };
                s.point(next);
            } else if let Some(id) = edit::shortcut(wp) {
                s.command(id);
            } else if wp == VK_RETURN as usize {
                s.command(bar::COPY);
            }
        }
        WM_CAPTURECHANGED if drag.is_some() => {
            s.drag.set(None);
            if let Some(Drag::New(_, previous)) = drag {
                s.dirty();
                s.area.set(previous);
            }
            s.marks.borrow_mut().cancel();
            s.dirty();
            s.refresh_bar();
        }
        WM_TIMER if wp == 73 => {
            KillTimer(hwnd, 73);
            s.dirty_lens();
            s.feedback.borrow_mut().clear();
            s.dirty_lens();
        }
        WM_RBUTTONDOWN if !s.modal.get() => {
            if s.picking.get() {
                s.toggle_picker();
            } else {
                s.close();
            }
        }
        WM_ACTIVATEAPP if wp == 0 && !s.modal.get() && s.area.get().is_none() => s.close(),
        WM_CANCELMODE if !s.modal.get() && drag.is_some() => {
            ReleaseCapture();
        }
        WM_DISPLAYCHANGE | WM_CLOSE => s.close(),
        WM_NCDESTROY => {
            s.ocr_result.borrow_mut().take();
            s.ocr_pending.set(false);
            ACTIVE.with(|slot| slot.borrow_mut().take());
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

impl Overlay {
    unsafe fn close(&self) {
        KillTimer(self.hwnd, 74);
        self.ocr_result.borrow_mut().take();
        self.ocr_pending.set(false);
        // ReleaseCapture and DestroyWindow can synchronously re-enter window_proc.
        ACTIVE.with(|slot| slot.borrow_mut().take());
        if GetCapture() == self.hwnd {
            ReleaseCapture();
        }
        DestroyWindow(self.hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(debug_assertions))]
    #[test]
    #[ignore = "Release benchmark on an interactive desktop; no files or clipboard writes"]
    fn release_timing() {
        use std::time::Instant;
        use windows_sys::Win32::{
            Graphics::Dwm::DwmFlush, System::Threading::GetCurrentThreadId, UI::HiDpi::*,
        };
        fn report(label: &str, mut us: Vec<u128>) {
            us.sort_unstable();
            let n = us.len();
            println!(
                "{label} n={n} p50={:.3} p95={:.3} ms",
                us[n.div_ceil(2) - 1] as f64 / 1000.,
                us[(95 * n).div_ceil(100) - 1] as f64 / 1000.
            );
        }
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut msg = MSG::default();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
            let (mut first, mut composed) = (Vec::new(), Vec::new());
            for i in 0..21 {
                assert_eq!(DwmFlush(), 0);
                let t = Instant::now();
                assert_ne!(
                    PostThreadMessageW(GetCurrentThreadId(), WM_HOTKEY, 1, (VK_F1 as isize) << 16),
                    0
                );
                assert!(GetMessageW(&mut msg, null_mut(), WM_HOTKEY, WM_HOTKEY) > 0);
                assert_eq!((msg.message, msg.wParam), (WM_HOTKEY, 1));
                start().unwrap();
                assert_ne!(GdiFlush(), 0);
                let dt = t.elapsed().as_micros();
                assert_eq!(DwmFlush(), 0);
                let total = t.elapsed().as_micros();
                let s = ACTIVE.with(|slot| slot.borrow().as_ref().unwrap().clone());
                assert!(s.mask_light.get().is_some());
                if i == 0 {
                    println!("desktop {:?} origin {:?}", s.size, s.origin);
                } else {
                    first.push(dt);
                    composed.push(total);
                }
                s.close();
            }
            report("WM_HOTKEY to GdiFlush", first);
            report("WM_HOTKEY through DwmFlush", composed);
            let size = (3840, 2160);
            let owner = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            let s = Overlay {
                hwnd: owner,
                origin: (0, 0),
                size,
                image: Dib::new(3840, 2160).unwrap(),
                back: Dib::new(3840, 2160).unwrap(),
                masked: Dib::new(3840, 2160).unwrap(),
                mask_light: Cell::new(None),
                picking: Cell::new(false),
                pointer: Cell::new((0, 0)),
                feedback: RefCell::default(),
                drag: Cell::new(Some(Drag::New((40, 40), None))),
                area: Cell::new(None),
                marks: RefCell::default(),
                toolbar: bar::Toolbar::new(owner, false).unwrap(),
                modal: Cell::new(false),
                ocr_result: RefCell::new(None),
                ocr_pending: Cell::new(false),
                _session: Session,
            };
            let out = Dib::new(3840, 2160).unwrap();
            assert_ne!(PatBlt(s.image.dc, 0, 0, 3840, 2160, WHITENESS), 0);
            let mut times = Vec::new();
            for i in 0..105 {
                let t = Instant::now();
                s.change(s.drag.get().unwrap(), (3780 + i % 40, 2110 + i % 35));
                assert!(s.paint(out.dc, edit::bounds(size)));
                assert_ne!(GdiFlush(), 0);
                if i >= 5 {
                    times.push(t.elapsed().as_micros());
                }
            }
            assert_eq!(GetPixel(out.dc, 50, 100), 0x00ffffff);
            assert_eq!(GetPixel(out.dc, 39, 100), 0x00c3d568);
            assert_eq!(GetPixel(out.dc, 20, 100), GetPixel(s.masked.dc, 20, 100));
            assert_ne!(GetPixel(out.dc, 20, 100), 0x00ffffff);
            report("4K offscreen drag", times);
            DestroyWindow(owner);
        }
    }

    #[test]
    #[ignore = "briefly displays a capture overlay; never saves pixels or touches the clipboard"]
    fn native_capture_cancel() {
        unsafe {
            for cancel in [WM_KEYDOWN, WM_RBUTTONDOWN] {
                start().unwrap();
                let hwnd = ACTIVE.with(|slot| slot.borrow().as_ref().unwrap().hwnd);
                start().unwrap();
                assert_ne!(IsWindowVisible(hwnd), 0);
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, (100 << 16) | 120);
                SendMessageW(hwnd, WM_MOUSEMOVE, 1, (40 << 16) | 20);
                UpdateWindow(hwnd);
                ACTIVE.with(|slot| {
                    let r = slot.borrow().as_ref().unwrap().area.get().unwrap();
                    assert_eq!((r.left, r.top, r.right, r.bottom), (20, 40, 120, 100));
                });
                SendMessageW(hwnd, cancel, VK_ESCAPE as usize, 0);
                assert_eq!(IsWindow(hwnd), 0);
                assert!(!BUSY.load(Ordering::Acquire));
            }
        }
    }

    #[test]
    #[ignore = "interactive desktop capture and mixed-DPI GetPixel comparison; no clipboard writes or image output"]
    fn native_picker_snapshot_matches_getpixel_across_monitors() {
        unsafe {
            use windows_sys::Win32::UI::HiDpi::*;
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let size = (
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            );
            let image = Dib::new(size.0, size.1).unwrap();
            let screen = GetDC(null_mut());
            assert!(!screen.is_null());
            assert_ne!(
                BitBlt(
                    image.dc,
                    0,
                    0,
                    size.0,
                    size.1,
                    screen,
                    x,
                    y,
                    SRCCOPY | CAPTUREBLT
                ),
                0
            );
            assert_ne!(GdiFlush(), 0);
            let pixels = || std::slice::from_raw_parts(image.bits, (size.0 * size.1 * 4) as usize);
            let mut checked = 0;
            for (sx, sy) in [
                (-1800, 300),
                (-960, 700),
                (-1, 800),
                (0, 0),
                (1280, 720),
                (2559, 1439),
            ] {
                let p = (sx - x, sy - y);
                if let Some([r, g, b]) = picker::sample(pixels(), size, p) {
                    let expected = r as u32 | ((g as u32) << 8) | ((b as u32) << 16);
                    assert_eq!(GetPixel(image.dc, p.0, p.1), expected);
                    // Refresh just this pixel before comparing a live desktop that may animate.
                    let live = GetPixel(screen, sx, sy);
                    if live != CLR_INVALID {
                        assert_ne!(
                            BitBlt(
                                image.dc,
                                p.0,
                                p.1,
                                1,
                                1,
                                screen,
                                sx,
                                sy,
                                SRCCOPY | CAPTUREBLT
                            ),
                            0
                        );
                        assert_ne!(GdiFlush(), 0);
                        let current = picker::sample(pixels(), size, p).unwrap();
                        assert_eq!(
                            current,
                            [
                                (live & 255) as u8,
                                ((live >> 8) & 255) as u8,
                                ((live >> 16) & 255) as u8
                            ],
                            "desktop changed at ({sx}, {sy})"
                        );
                    }
                    checked += 1;
                }
            }
            ReleaseDC(null_mut(), screen);
            if !previous.is_null() {
                SetThreadDpiAwarenessContext(previous);
            }
            assert!(checked > 0);
        }
    }

    #[test]
    #[ignore = "native overlay mode transitions only; no clipboard writes"]
    fn picker_preserves_selection_pen_and_blocks_edit_commands() {
        unsafe {
            start().unwrap();
            let s = ACTIVE.with(|slot| slot.borrow().as_ref().unwrap().clone());
            s.area.set(Some(selection((100, 100), (300, 250), s.size)));
            s.command(bar::INK);
            {
                let mut m = s.marks.borrow_mut();
                m.begin((120, 120));
                m.update((180, 180), s.area.get().unwrap());
                m.finish();
            }
            let toolbar = s.toolbar.hwnd();
            assert_eq!(
                SendMessageW(toolbar, WM_MOUSEACTIVATE, 0, 0),
                MA_NOACTIVATE as isize
            );
            let focus = GetFocus();
            SendMessageW(s.hwnd, WM_COMMAND, bar::PICKER, 0);
            assert_eq!(GetFocus(), focus);
            assert!(s.picking.get());
            let p = (30 - s.origin.0, 30 - s.origin.1);
            s.point(p);
            SendMessageW(s.hwnd, WM_KEYDOWN, VK_RIGHT as usize, 0);
            assert_eq!(s.pointer.get(), (p.0 + 1, p.1));
            assert_eq!(s.pixel(s.size), (s.size.0 - 1, s.size.1 - 1));
            assert_eq!(s.mouse(-1), (0, 0));
            assert_eq!(s.raw_mouse(-1), (-1, -1));
            for id in [bar::UNDO, bar::RECTANGLE, bar::COPY, bar::SAVE, bar::PIN] {
                s.command(id);
            }
            assert!(s.marks.borrow().can_undo());
            assert_eq!(s.marks.borrow().tool, bar::INK);
            SendMessageW(s.hwnd, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            let r = s.area.get().unwrap();
            assert_eq!((r.left, r.top, r.right, r.bottom), (100, 100, 300, 250));
            assert!(!s.picking.get());
            assert_eq!(s.marks.borrow().tool, bar::INK);
            assert!(s.marks.borrow().can_undo());
            s.drag.set(Some(Drag::Draw));
            s.toggle_picker();
            assert!(!s.picking.get());
            s.drag.set(None);
            s.close();
        }
    }

    #[test]
    #[ignore = "native overlay OCR states; generated blank pixels, never writes clipboard"]
    fn ocr_empty_result_cancel_and_input_guards() {
        unsafe {
            use std::time::{Duration, Instant};
            use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
            let before = GetClipboardSequenceNumber();
            start().unwrap();
            let s = ACTIVE.with(|slot| slot.borrow().as_ref().unwrap().clone());
            let r = selection((100, 100), (500, 300), s.size);
            let hwnd = s.hwnd;
            SendMessageW(hwnd, WM_KEYDOWN, VK_O as usize, 0);
            assert!(!s.ocr_pending.get());
            s.area.set(Some(r));
            s.command(bar::INK);
            s.toggle_picker();
            s.command(bar::OCR);
            assert!(!s.ocr_pending.get());
            s.toggle_picker();
            SendMessageW(hwnd, WM_KEYDOWN, VK_O as usize, 1 << 30);
            assert!(!s.ocr_pending.get());
            assert_ne!(PatBlt(s.image.dc, 0, 0, s.size.0, s.size.1, WHITENESS), 0);
            assert_ne!(GdiFlush(), 0);
            SendMessageW(hwnd, WM_COMMAND, bar::OCR, 0);
            assert!(s.ocr_pending.get());
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, (110 << 16) | 110);
            assert!(s.drag.get().is_none());
            s.command(bar::UNDO);
            s.command(bar::RECTANGLE);
            assert_eq!(s.marks.borrow().tool, bar::INK);
            let deadline = Instant::now() + Duration::from_secs(15);
            while s.ocr_pending.get() && Instant::now() < deadline {
                s.ocr_ready();
                thread::sleep(Duration::from_millis(10));
            }
            assert!(!s.ocr_pending.get(), "OCR did not finish in time");
            assert!(
                s.feedback.borrow().contains("未识别到文字"),
                "{}",
                s.feedback.borrow()
            );
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert_eq!(GetClipboardSequenceNumber(), before);
            let mut copied = String::new();
            for result in [
                Ok("文字 Prism 2026\n第二行".into()),
                Ok(" ".into()),
                Err("引擎错误".into()),
            ] {
                let (sender, receiver) = mpsc::sync_channel(1);
                *s.ocr_result.borrow_mut() = Some(receiver);
                s.ocr_pending.set(true);
                sender.send(result).unwrap();
                s.ocr_ready_with(|text| {
                    copied = text;
                    Ok(())
                });
                assert!(!s.ocr_pending.get());
            }
            assert_eq!(copied, "文字 Prism 2026\n第二行");
            let (sender, receiver) = mpsc::sync_channel(1);
            *s.ocr_result.borrow_mut() = Some(receiver);
            s.ocr_pending.set(true);
            sender.send(Ok("test".into())).unwrap();
            s.ocr_ready_with(|_| Err("剪贴板被占用".into()));
            assert_eq!(&*s.feedback.borrow(), "剪贴板被占用");
            assert_ne!(IsWindowVisible(hwnd), 0);
            let (sender, receiver) = mpsc::sync_channel(1);
            *s.ocr_result.borrow_mut() = Some(receiver);
            s.ocr_pending.set(true);
            s.command(bar::CLOSE);
            assert_eq!(IsWindow(hwnd), 0);
            assert!(sender.send(Ok("cancelled".into())).is_err());
            assert_eq!(GetClipboardSequenceNumber(), before);
        }
    }

    #[test]
    fn resize_all_edges_and_keep_movement_inside_desktop() {
        let r = selection((20, 10), (100, 70), (150, 120));
        for (x, dx) in [(20, -1), (60, 0), (100, 1)] {
            for (y, dy) in [(10, -1), (40, 0), (70, 1)] {
                assert_eq!(hit(r, (x, y)), Some((dx, dy)));
                if dx == 0 && dy == 0 {
                    continue;
                }
                let out = adjust(
                    Drag::Resize(r, (x, y), (dx, dy)),
                    (x + 5, y + 4),
                    (150, 120),
                )
                .unwrap();
                assert_eq!(out.right - out.left, 80 + dx * 5);
                assert_eq!(out.bottom - out.top, 60 + dy * 4);
            }
        }
        let moved = adjust(Drag::Move(r, (60, 40)), (-99, 300), (150, 120)).unwrap();
        assert_eq!(
            (moved.left, moved.top, moved.right, moved.bottom),
            (0, 60, 80, 120)
        );
        assert!(hit(r, (1, 1)).is_none());
    }

    #[test]
    #[ignore = "requires interactive Windows desktop; no clipboard writes"]
    fn release_edit_annotate_pin_and_reopen() {
        use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
        unsafe {
            let before = GetClipboardSequenceNumber();
            start().unwrap();
            let (hwnd, toolbar, origin) = ACTIVE.with(|slot| {
                let slot = slot.borrow();
                let s = slot.as_ref().unwrap();
                (s.hwnd, s.toolbar.hwnd(), s.origin)
            });
            let drag = |x: isize, y: isize, u: isize, v: isize| {
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, (y << 16) | x);
                SendMessageW(hwnd, WM_MOUSEMOVE, 1, (v << 16) | u);
                SendMessageW(hwnd, WM_LBUTTONUP, 0, (v << 16) | u);
            };
            drag(410, 270, 410, 270);
            assert_eq!(IsWindowVisible(toolbar), 0);
            drag(420, 280, 120, 100);
            drag(99, 80, 99, 80);
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert_ne!(IsWindowVisible(toolbar), 0);
            assert!(GetCapture().is_null());
            assert_eq!(GetClipboardSequenceNumber(), before);
            drag(200, 180, 210, 190);
            drag(430, 290, 450, 310);
            let mut b = RECT::default();
            GetWindowRect(toolbar, &mut b);
            assert!(b.bottom > b.top && b.right > b.left);
            let x = (b.right - b.left) / 14;
            let y = (b.bottom - b.top) / 2;
            let click = ((y << 16) | x) as isize;
            SendMessageW(toolbar, WM_LBUTTONDOWN, 1, click);
            SendMessageW(toolbar, WM_LBUTTONUP, 0, click);
            let mut msg = MSG::default();
            assert_ne!(
                PeekMessageW(&mut msg, hwnd, WM_COMMAND, WM_COMMAND, PM_REMOVE),
                0
            );
            assert_eq!(msg.wParam, bar::INK);
            DispatchMessageW(&msg);
            drag(180, 170, 230, 200);
            UpdateWindow(hwnd);
            ACTIVE.with(|slot| {
                let slot = slot.borrow();
                let s = slot.as_ref().unwrap();
                let r = s.area.get().unwrap();
                assert_eq!((r.left, r.top, r.right, r.bottom), (130, 110, 450, 310));
                assert!(s.marks.borrow().can_undo());
            });
            assert!(pin_active());
            assert!(!pin_active());
            assert_eq!(IsWindow(hwnd), 0);
            assert_eq!(IsWindow(toolbar), 0);
            crate::pin::verify_pinned_edit((origin.0 + 130, origin.1 + 110));
            assert_eq!(GetClipboardSequenceNumber(), before);
        }
    }

    #[test]
    #[ignore = "opens and cancels the application's own Save As dialog"]
    fn cancel_save_returns_to_same_selection() {
        unsafe extern "system" fn cancel(owner: HWND, _: u32, _: usize, _: u32) {
            let dialog = GetLastActivePopup(owner);
            if dialog != owner
                && GetWindow(dialog, GW_OWNER) == owner
                && IsWindowVisible(dialog) != 0
            {
                PostMessageW(dialog, WM_COMMAND, IDCANCEL as usize, 0);
            }
        }
        unsafe {
            start().unwrap();
            let hwnd = ACTIVE.with(|slot| slot.borrow().as_ref().unwrap().hwnd);
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, (90 << 16) | 100);
            SendMessageW(hwnd, WM_LBUTTONUP, 0, (160 << 16) | 180);
            assert_ne!(SetTimer(hwnd, 42, 150, Some(cancel)), 0);
            SendMessageW(hwnd, WM_COMMAND, bar::SAVE, 0);
            KillTimer(hwnd, 42);
            ACTIVE.with(|slot| {
                let state = slot.borrow();
                let s = state.as_ref().unwrap();
                let r = s.area.get().unwrap();
                assert_eq!((r.left, r.top, r.right, r.bottom), (100, 90, 180, 160));
                assert_ne!(IsWindowVisible(s.toolbar.hwnd()), 0);
                assert!(!s.modal.get());
            });
            SendMessageW(hwnd, WM_COMMAND, bar::CLOSE, 0);
            assert_eq!(IsWindow(hwnd), 0);
        }
    }

    #[test]
    fn all_drag_directions_use_the_same_half_open_bounds() {
        for (x, end_x) in [(10, 90), (90, 10)] {
            for (y, end_y) in [(5, 40), (40, 5)] {
                let r = selection((x, y), (end_x, end_y), (100, 50));
                assert_eq!((r.left, r.top, r.right, r.bottom), (10, 5, 90, 40));
            }
        }
    }

    #[test]
    fn clips_to_desktop_and_preserves_empty_drags() {
        let r = selection((4000, -12), (-30, 1081), (3840, 1080));
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 3840, 1080));
        let r = selection((7, 4), (7, 25), (40, 40));
        assert_eq!(r.left, r.right);
    }

    #[test]
    fn crop_skips_source_stride_without_flipping_rows() {
        let pixels: Vec<u8> = (0..48).collect();
        let r = selection((3, 3), (1, 1), (4, 3));
        let expected: Vec<u8> = (20..28).chain(36..44).collect();
        assert_eq!(crop(&pixels, 4, r).unwrap(), expected);
    }
}
