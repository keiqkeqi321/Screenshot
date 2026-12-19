use crate::edit::Pos;
use windows_sys::{
    core::w,
    Win32::{Foundation::RECT, Graphics::Gdi::*},
};

/// Read the unmodified top-down BGRA snapshot, including the last desktop pixel.
pub(crate) fn sample(pixels: &[u8], size: Pos, p: Pos) -> Option<[u8; 3]> {
    if size.0 <= 0 || size.1 <= 0 || p.0 < 0 || p.1 < 0 || p.0 >= size.0 || p.1 >= size.1 {
        return None;
    }
    let offset = (p.1 as usize)
        .checked_mul(size.0 as usize)?
        .checked_add(p.0 as usize)?
        .checked_mul(4)?;
    let bgr = pixels.get(offset..offset.checked_add(4)?)?;
    Some([bgr[2], bgr[1], bgr[0]])
}

pub(crate) fn format_color([r, g, b]: [u8; 3], rgb: bool) -> String {
    if rgb {
        format!("rgb({r}, {g}, {b})")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}")
    }
}

pub(crate) fn copy_with(
    color: [u8; 3],
    rgb: bool,
    shift: bool,
    write: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    let text = format_color(color, rgb ^ shift);
    write(&text)?;
    Ok(format!("已复制 {text}"))
}

pub(crate) const WIDTH: i32 = 300;
pub(crate) const HEIGHT: i32 = 196;

pub(crate) fn placement(p: Pos, monitor: RECT) -> RECT {
    let place = |v: i32, len: i32, lo: i32, hi: i32| {
        let preferred = if v + 22 + len <= hi {
            v + 22
        } else {
            v - 22 - len
        };
        preferred.clamp(lo, (hi - len).max(lo))
    };
    let left = place(p.0, WIDTH, monitor.left, monitor.right);
    let top = place(p.1, HEIGHT, monitor.top, monitor.bottom);
    RECT {
        left,
        top,
        right: (left + WIDTH).min(monitor.right),
        bottom: (top + HEIGHT).min(monitor.bottom),
    }
}

/// Every source pixel is an integer-sized square. Never sample the painted overlay.
pub(crate) unsafe fn draw(
    dc: HDC,
    pixels: &[u8],
    size: Pos,
    p: Pos,
    origin: Pos,
    rect: RECT,
    status: &str,
    active: bool,
    rgb: bool,
) {
    let saved = SaveDC(dc);
    if saved == 0 {
        return;
    }
    IntersectClipRect(dc, rect.left, rect.top, rect.right, rect.bottom);
    let brush = GetStockObject(DC_BRUSH);
    SetDCBrushColor(dc, 0x00211d1c);
    FillRect(dc, &rect, brush);
    SetDCBrushColor(dc, 0x00574b46);
    FrameRect(dc, &rect, brush);
    let (gx, gy) = (rect.left + 8, rect.top + 8);
    for row in -5..=5 {
        for col in -5..=5 {
            let color = sample(pixels, size, (p.0 + col, p.1 + row))
                .map(|[r, g, b]| r as u32 | ((g as u32) << 8) | ((b as u32) << 16))
                .unwrap_or(0x00505050);
            SetDCBrushColor(dc, color);
            let x = gx + (col + 5) * 9;
            let y = gy + (row + 5) * 9;
            FillRect(
                dc,
                &RECT {
                    left: x,
                    top: y,
                    right: x + 8,
                    bottom: y + 8,
                },
                brush,
            );
        }
    }
    let center = RECT {
        left: gx + 45,
        top: gy + 45,
        right: gx + 54,
        bottom: gy + 54,
    };
    SetDCBrushColor(dc, 0x00000000);
    FrameRect(dc, &center, brush);
    let mut inner = center;
    InflateRect(&mut inner, -1, -1);
    SetDCBrushColor(dc, 0x00ffffff);
    FrameRect(dc, &inner, brush);
    let color = sample(pixels, size, p).unwrap_or([0; 3]);
    SetDCBrushColor(
        dc,
        color[0] as u32 | ((color[1] as u32) << 8) | ((color[2] as u32) << 16),
    );
    FillRect(
        dc,
        &RECT {
            left: gx + 112,
            top: gy,
            right: gx + 156,
            bottom: gy + 32,
        },
        brush,
    );
    SetBkMode(dc, TRANSPARENT as i32);
    let font = CreateFontW(
        -14,
        0,
        0,
        0,
        FW_MEDIUM as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        CLEARTYPE_QUALITY as u32,
        0,
        w!("Microsoft YaHei UI"),
    );
    if !font.is_null() {
        SelectObject(dc, font);
    }
    let lines = [
        (120, 45, format_color(color, false), !rgb),
        (120, 71, format_color(color, true), rgb),
        (
            9,
            113,
            format!("X {}     Y {}", p.0 + origin.0, p.1 + origin.1),
            false,
        ),
        (
            9,
            139,
            if !status.is_empty() {
                status.into()
            } else if active {
                "单击 / C 复制    P / Esc 返回".into()
            } else {
                "P 取色    C 复制颜色".into()
            },
            true,
        ),
        (
            9,
            165,
            if active {
                "方向键微调    Shift 切换格式"
            } else {
                "拖动框选    Shift + C 切换格式"
            }
            .into(),
            false,
        ),
    ];
    for (x, y, line, accent) in lines {
        SetTextColor(dc, if accent { 0x00c3d568 } else { 0x00eae4df });
        let wide: Vec<u16> = line.encode_utf16().collect();
        TextOutW(
            dc,
            rect.left + x,
            rect.top + y,
            wide.as_ptr(),
            wide.len() as i32,
        );
    }
    RestoreDC(dc, saved);
    if !font.is_null() {
        DeleteObject(font);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_bgra_rows_edges_and_invalid_coordinates() {
        let pixels = [3, 2, 1, 0, 6, 5, 4, 255, 9, 8, 7, 0, 12, 11, 10, 0];
        assert_eq!(sample(&pixels, (2, 2), (0, 0)), Some([1, 2, 3]));
        assert_eq!(sample(&pixels, (2, 2), (1, 1)), Some([10, 11, 12]));
        for p in [(-1, 0), (0, -1), (2, 1), (1, 2)] {
            assert_eq!(sample(&pixels, (2, 2), p), None);
        }
        assert_eq!(sample(&pixels[..15], (2, 2), (1, 1)), None);
        assert_eq!(sample(&pixels, (0, 2), (0, 0)), None);
    }

    #[test]
    fn copy_formats_invert_and_errors_propagate_without_a_clipboard() {
        for rgb in [false, true] {
            for shift in [false, true] {
                let expected = if rgb ^ shift {
                    "rgb(1, 128, 255)"
                } else {
                    "#0180FF"
                };
                let result = copy_with([1, 128, 255], rgb, shift, |text| {
                    assert_eq!(text, expected);
                    Ok(())
                })
                .unwrap();
                assert!(result.contains(expected));
            }
        }
        assert_eq!(
            copy_with([0; 3], false, false, |_| Err("busy".into())),
            Err("busy".into())
        );
    }

    #[test]
    fn lens_stays_on_negative_and_small_monitors() {
        for monitor in [
            RECT {
                left: -1920,
                top: -200,
                right: 0,
                bottom: 880,
            },
            RECT {
                left: 0,
                top: 0,
                right: 100,
                bottom: 80,
            },
        ] {
            for p in [
                (monitor.left, monitor.top),
                (monitor.right - 1, monitor.bottom - 1),
            ] {
                let r = placement(p, monitor);
                assert!(r.left >= monitor.left && r.right <= monitor.right);
                assert!(r.top >= monitor.top && r.bottom <= monitor.bottom);
            }
        }
    }
}
