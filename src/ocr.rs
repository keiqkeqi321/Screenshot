use windows::{
    core::{h, Error, Interface, Result as WinResult},
    Globalization::Language,
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap,
    },
    Media::Ocr::OcrEngine,
    Win32::{
        Foundation::E_BOUNDS,
        System::WinRT::{
            IMemoryBufferByteAccess, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
        },
    },
};

const NO_TEXT: &str = "未识别到文字，请重新框选清晰的文字区域";

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

// Run on a worker because this waits for a Windows Runtime async operation.
pub(crate) fn recognize(size: (i32, i32), pixels: Vec<u8>) -> Result<String, String> {
    let failed = |e: Error| format!("Windows 文字识别失败（{}）", e.code());
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(failed)?;
    let _apartment = Apartment;
    let max = OcrEngine::MaxImageDimension().map_err(failed)?;
    validate(size, pixels.len(), max)?;

    let engine = Language::CreateLanguage(h!("zh-Hans-CN"))
        .and_then(|zh| OcrEngine::TryCreateFromLanguage(&zh))
        .or_else(|_| OcrEngine::TryCreateFromUserProfileLanguages())
        .map_err(|_| "没有可用的文字识别引擎，请在 Windows「设置 → 时间和语言」中添加简体中文等首选语言并安装对应的 OCR 组件")?;
    let bitmap = bitmap(size, &pixels).map_err(failed)?;
    drop(pixels);
    let text = read_lines(&engine, &bitmap).map_err(failed)?;
    if text.trim().is_empty() {
        return Err(NO_TEXT.into());
    }
    Ok(text)
}

fn validate((w, h): (i32, i32), len: usize, max: u32) -> Result<(), String> {
    if w <= 0 || h <= 0 || w as u64 * h as u64 * 4 != len as u64 {
        return Err("文字识别选区尺寸或像素数据无效".into());
    }
    if w.max(h) as u32 > max {
        return Err(format!("选区过大，请将宽和高缩小到 {max} 像素以内"));
    }
    Ok(())
}

fn bitmap((w, h): (i32, i32), pixels: &[u8]) -> WinResult<SoftwareBitmap> {
    let image =
        SoftwareBitmap::CreateWithAlpha(BitmapPixelFormat::Bgra8, w, h, BitmapAlphaMode::Ignore)?;
    let lock = image.LockBuffer(BitmapBufferAccessMode::Write)?;
    let plane = lock.GetPlaneDescription(0)?;
    let reference = lock.CreateReference()?;
    let access: IMemoryBufferByteAccess = reference.cast()?;
    let mut data = std::ptr::null_mut();
    let mut capacity = 0;
    unsafe { access.GetBuffer(&mut data, &mut capacity)? };

    // The DIB is tightly packed top-down BGRA, but Windows' bitmap can use a different stride.
    let row_bytes = w as usize * 4;
    for (y, row) in pixels.chunks_exact(row_bytes).enumerate() {
        let offset = plane.StartIndex as i64 + y as i64 * plane.Stride as i64;
        if data.is_null() || offset < 0 || offset + row_bytes as i64 > capacity as i64 {
            return Err(E_BOUNDS.into());
        }
        unsafe {
            data.add(offset as usize)
                .copy_from_nonoverlapping(row.as_ptr(), row_bytes)
        };
    }
    reference.Close()?;
    lock.Close()?;
    Ok(image)
}

fn read_lines(engine: &OcrEngine, bitmap: &SoftwareBitmap) -> WinResult<String> {
    let lines = engine.RecognizeAsync(bitmap)?.join()?.Lines()?;
    let mut text = String::new();
    for i in 0..lines.Size()? {
        append_line(&mut text, &lines.GetAt(i)?.Text()?.to_string_lossy());
    }
    Ok(text)
}

fn append_line(text: &mut String, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    let mut previous_han = false;
    for c in line.chars() {
        if !c.is_whitespace() {
            let han = matches!(c, '〇' | '\u{3400}'..='\u{4dbf}' | '一'..='\u{9fff}'
                | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2fa1f}' | '\u{30000}'..='\u{3347f}');
            if previous_han && han {
                text.truncate(text.trim_end().len());
            }
            previous_han = han;
        }
        text.push(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimensions_and_exact_bgra_length() {
        assert!(validate((2, 3), 24, 3).is_ok());
        for (size, len) in [
            ((0, 1), 0),
            ((1, -1), 0),
            ((2, 3), 23),
            ((2, 3), 25),
            ((4, 1), 16),
            ((1, 4), 16),
            ((i32::MAX, i32::MAX), 0),
        ] {
            assert!(validate(size, len, 3).is_err());
        }
    }

    #[test]
    fn only_remove_spaces_between_han_characters() {
        let mut text = String::new();
        append_line(&mut text, "   ");
        assert!(text.is_empty());
        append_line(&mut text, " 截 图  文 字　识 别 Prism 2026 ");
        append_line(&mut text, "第 𠀀 行 Hello  World 123 456");
        assert_eq!(text, "截图文字识别 Prism 2026\n第𠀀行 Hello  World 123 456");
    }

    #[test]
    #[ignore = "requires Windows Simplified Chinese OCR and Microsoft YaHei; in-memory images only"]
    fn native_ocr_text_and_blank() {
        use crate::edit::{bounds, Dib};
        use windows_sys::{core::w, Win32::Graphics::Gdi::*};

        let size = (800, 140);
        let len = (size.0 * size.1 * 4) as usize;
        let pixels = unsafe {
            let image = Dib::new(size.0, size.1).unwrap();
            assert_ne!(PatBlt(image.dc, 0, 0, size.0, size.1, WHITENESS), 0);
            let font = CreateFontW(
                -48,
                0,
                0,
                0,
                FW_NORMAL as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                ANTIALIASED_QUALITY as u32,
                0,
                w!("Microsoft YaHei"),
            );
            assert!(!font.is_null());
            let old = SelectObject(image.dc, font);
            let drawn = DrawTextW(
                image.dc,
                w!("截图提取文字 Prism 2026"),
                -1,
                &mut bounds(size),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(image.dc, old);
            DeleteObject(font);
            assert_ne!(drawn, 0);
            assert_ne!(GdiFlush(), 0);
            std::slice::from_raw_parts(image.bits, len).to_vec()
        };
        assert_eq!(recognize(size, pixels).unwrap(), "截图提取文字 Prism 2026");
        assert_eq!(recognize(size, vec![255; len]), Err(NO_TEXT.into()));
    }
}
