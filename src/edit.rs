use crate::toolbar as bar;
use image::{
    codecs::png::{CompressionType, FilterType, PngEncoder},
    ImageEncoder,
};
use std::{
    ffi::OsString,
    mem::size_of,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::*,
        UI::{Controls::Dialogs::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

pub type Pos = (i32, i32);
pub struct Dib {
    pub dc: HDC,
    bitmap: HBITMAP,
    pub bits: *mut u8,
}

impl Dib {
    pub unsafe fn new(w: i32, h: i32) -> Result<Self, String> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // Top-down, 32-bit BI_RGB: one tightly packed BGRA row per scanline.
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Err("创建截图设备上下文失败".into());
        }
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let dib = Self {
            dc,
            bitmap,
            bits: bits.cast(),
        };
        if bitmap.is_null() || bits.is_null() || SelectObject(dc, bitmap).is_null() {
            return Err("创建截图缓冲区失败".into());
        }
        Ok(dib)
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.dc); // Deselects the bitmap before deletion.
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}

#[derive(Clone)]
struct Stroke {
    tool: usize,
    color: u32,
    width: i32,
    points: Vec<Pos>,
}

// Coordinates refer to the original image, never to the scaled screen preview.
#[derive(Default, Clone)]
pub struct Marks {
    pub tool: usize,
    done: Vec<Stroke>,
    pending: Option<Stroke>,
}

pub fn contains(r: RECT, (x, y): Pos) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

pub fn bounds((w, h): Pos) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    }
}

impl Marks {
    pub fn can_undo(&self) -> bool {
        !self.done.is_empty()
    }
    pub fn drawing(&self) -> bool {
        self.pending.is_some()
    }
    pub fn cancel(&mut self) {
        self.pending = None;
    }
    pub fn command(&mut self, id: usize) -> bool {
        match id {
            bar::INK | bar::RECTANGLE | bar::ARROW => {
                self.tool = if self.tool == id { 0 } else { id }
            }
            bar::UNDO => {
                self.done.pop();
            }
            _ => return false,
        }
        true
    }
    pub fn begin(&mut self, p: Pos) {
        use crate::settings::{get, Flag};
        self.pending = Some(Stroke {
            tool: self.tool,
            color: if get(Flag::BlueInk) {
                0x00c3d568
            } else {
                0x00484aff
            },
            width: if get(Flag::WideInk) { 6 } else { 3 },
            points: vec![p],
        });
    }
    pub fn update(&mut self, p: Pos, r: RECT) {
        if let Some(line) = &mut self.pending {
            let p = (
                p.0.clamp(r.left, r.right - 1),
                p.1.clamp(r.top, r.bottom - 1),
            );
            if line.points.last() == Some(&p) {
                return;
            }
            if line.tool != bar::INK {
                line.points.truncate(1);
            }
            line.points.push(p);
        }
    }
    pub fn finish(&mut self) {
        if let Some(stroke) = self.pending.take() {
            if stroke.points.len() > 1 || stroke.tool == bar::INK {
                self.done.push(stroke);
            }
        }
    }
    pub fn for_pin(&self, r: RECT) -> Self {
        let mut marks = self.clone();
        marks.tool = 0;
        for line in &mut marks.done {
            for (x, y) in &mut line.points {
                *x -= r.left;
                *y -= r.top;
            }
        }
        marks
    }
    pub unsafe fn draw(&self, dc: HDC, clip: RECT, scale: f64) -> bool {
        if self.done.is_empty() && self.pending.is_none() {
            return true;
        }
        let saved = SaveDC(dc);
        if saved == 0 {
            return false;
        }
        let mut pen: HPEN = null_mut();
        let mut style = None;
        let mut ok = IntersectClipRect(dc, clip.left, clip.top, clip.right, clip.bottom) != 0;
        if ok {
            let map = |&(x, y): &Pos| POINT {
                x: (x as f64 * scale).round() as i32,
                y: (y as f64 * scale).round() as i32,
            };
            for stroke in self.done.iter().chain(&self.pending) {
                if style != Some((stroke.color, stroke.width)) {
                    let next = CreatePen(
                        PS_SOLID,
                        (stroke.width as f64 * scale).round().max(1.) as i32,
                        stroke.color,
                    );
                    if next.is_null() || SelectObject(dc, next).is_null() {
                        if !next.is_null() {
                            DeleteObject(next);
                        }
                        ok = false;
                        break;
                    }
                    if !pen.is_null() {
                        DeleteObject(pen);
                    }
                    pen = next;
                    style = Some((stroke.color, stroke.width));
                }
                let a = map(&stroke.points[0]);
                let b = map(stroke.points.last().unwrap());
                let path = match stroke.tool {
                    bar::RECTANGLE => {
                        vec![a, POINT { x: b.x, y: a.y }, b, POINT { x: a.x, y: b.y }, a]
                    }
                    bar::ARROW => {
                        let (x, y) = ((b.x - a.x) as f64, (b.y - a.y) as f64);
                        let len = x.hypot(y).max(1.);
                        let ratio = (15. * scale / len).min(0.55);
                        let wing = |sign: f64| POINT {
                            x: b.x - ((x + sign * y * 0.46) * ratio).round() as i32,
                            y: b.y - ((y - sign * x * 0.46) * ratio).round() as i32,
                        };
                        vec![a, b, wing(1.), b, wing(-1.)]
                    }
                    _ if stroke.points.len() == 1 => vec![a, POINT { x: a.x + 1, y: a.y }],
                    _ => stroke.points.iter().map(map).collect(),
                };
                ok &= Polyline(dc, path.as_ptr(), path.len() as i32) != 0;
            }
        }
        RestoreDC(dc, saved);
        if !pen.is_null() {
            DeleteObject(pen);
        }
        ok
    }

    pub fn composite(&self, size: Pos, pixels: &mut [u8]) -> Result<(), String> {
        if self.done.is_empty() {
            return Ok(());
        }
        let (w, h) = size;
        if w <= 0
            || h <= 0
            || (w as usize)
                .checked_mul(h as usize)
                .and_then(|n| n.checked_mul(4))
                != Some(pixels.len())
        {
            return Err("无效的图像尺寸".into());
        }
        unsafe {
            let buf = Dib::new(w, h)?;
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), buf.bits, pixels.len());
            if !self.draw(buf.dc, bounds(size), 1.) || GdiFlush() == 0 {
                return Err("合成标注失败".into());
            }
            std::ptr::copy_nonoverlapping(buf.bits, pixels.as_mut_ptr(), pixels.len());
        }
        Ok(())
    }
}

pub fn shortcut(key: usize) -> Option<usize> {
    if unsafe { GetKeyState(VK_CONTROL.into()) } >= 0 {
        return None;
    }
    match key as u16 {
        VK_C => Some(bar::COPY),
        VK_S => Some(bar::SAVE),
        VK_Z => Some(bar::UNDO),
        _ => None,
    }
}

pub fn error(owner: HWND, message: String) {
    let text: Vec<_> = message.encode_utf16().chain([0]).collect();
    crate::native::report(message);
    unsafe {
        MessageBoxW(owner, text.as_ptr(), w!("Prism"), MB_ICONERROR);
    }
}

fn save_png(path: &Path, (w, h): Pos, mut pixels: Vec<u8>, compress: bool) -> Result<(), String> {
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        return Err("请选择 .png 文件名".into());
    }
    if w <= 0
        || h <= 0
        || (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4))
            != Some(pixels.len())
    {
        return Err("无效的 PNG 尺寸".into());
    }
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
        p[3] = 255;
    }
    // Encode beside the destination first. An encoder or disk failure must not truncate an old image.
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().ok_or("无效保存目录")?)
        .map_err(|e| e.to_string())?;
    PngEncoder::new_with_quality(
        &mut tmp,
        if compress {
            CompressionType::Default
        } else {
            CompressionType::Fast
        },
        FilterType::Sub,
    )
    .write_image(&pixels, w as u32, h as u32, image::ExtendedColorType::Rgba8)
    .map_err(|e| e.to_string())?;
    tmp.persist(path)
        .map_err(|e| format!("无法保存图片：{}", e.error))?;
    Ok(())
}

// Return false for a cancelled dialog; never treat cancel as committing the edit.
pub fn output(
    owner: HWND,
    action: usize,
    size: Pos,
    mut pixels: Vec<u8>,
    marks: &Marks,
) -> Result<bool, String> {
    let (w, h) = size;
    if action == bar::COPY {
        marks.composite(size, &mut pixels)?;
        crate::native::copy(w as u32, h as u32, &pixels)?;
        return Ok(true);
    }
    let mut file = vec![0u16; 32768];
    let default: Vec<_> = format!("Prism-{w}x{h}.png").encode_utf16().collect();
    file[..default.len()].copy_from_slice(&default);
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: w!("PNG 图片 (*.png)\0*.png\0"),
        lpstrDefExt: w!("png"),
        nFilterIndex: 1,
        lpstrTitle: w!("保存截图"),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        Flags: OFN_EXPLORER
            | OFN_OVERWRITEPROMPT
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let code = unsafe { CommDlgExtendedError() };
        return if code == 0 {
            Ok(false)
        } else {
            Err(format!("无法打开保存窗口：{code}"))
        };
    }
    let end = file.iter().position(|&c| c == 0).ok_or("文件路径过长")?;
    let path = PathBuf::from(OsString::from_wide(&file[..end]));
    marks.composite(size, &mut pixels)?;
    save_png(
        &path,
        size,
        pixels,
        crate::settings::get(crate::settings::Flag::Compress),
    )?;
    crate::native::report(format!("已保存  {w} × {h} px"));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_styles_survive_pin_and_undo() {
        let mut marks = Marks::default();
        marks.command(bar::INK);
        let r = bounds((30, 30));
        for y in [5, 16] {
            marks.begin((3, y));
            marks.update((26, y), r);
            marks.finish();
        }
        marks.done[1].color = 0xc3d568;
        marks.done[1].width = 6;
        let mut local = marks.for_pin(r);
        let mut data = vec![0; 30 * 30 * 4];
        local.composite((30, 30), &mut data).unwrap();
        let at = |y: usize| (30 * y + 12) * 4;
        assert_eq!(&data[at(5)..at(5) + 3], &[72, 74, 255]);
        assert_eq!(&data[at(18)..at(18) + 3], &[195, 213, 104]);
        local.command(bar::UNDO);
        assert_eq!(local.done.len(), 1);
        assert_eq!(marks.done.len(), 2);
    }
    #[test]
    fn cropped_marks_are_editable_and_export_to_png() {
        let mut marks = Marks::default();
        let r = RECT {
            left: 30,
            top: 40,
            right: 70,
            bottom: 80,
        };
        for tool in [bar::INK, bar::RECTANGLE, bar::ARROW] {
            marks.command(tool);
            marks.begin((36, 46));
            marks.update((65, 75), r);
            marks.finish();
        }
        let mut local = marks.for_pin(r);
        assert_eq!(local.tool, 0);
        let original = [1, 2, 3, 0].repeat(40 * 40);
        let mut data = original.clone();
        local.composite((40, 40), &mut data).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("测试.png");
        save_png(&path, (40, 40), data.clone(), false).unwrap();
        let first = image::open(&path).unwrap().into_rgba8();
        assert!(save_png(&path, (40, 40), vec![0; 3], true).is_err());
        assert_eq!(image::open(&path).unwrap().into_rgba8(), first);
        save_png(&path, (40, 40), data, true).unwrap();
        let image = image::open(path).unwrap().into_rgba8();
        assert_eq!(first, image);
        assert_eq!(image.get_pixel(0, 0).0, [3, 2, 1, 255]);
        assert_eq!(image.get_pixel(20, 20).0, [255, 74, 72, 255]);
        for _ in 0..3 {
            local.command(bar::UNDO);
        }
        assert!(!local.can_undo() && marks.can_undo());
    }
}
