use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{
            CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        },
        UI::{Shell::*, WindowsAndMessaging::*},
    },
};

const CALLBACK: u32 = WM_APP + 0x51;
const OPEN: usize = 0x5101;
const EXIT: usize = 0x5102;

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

unsafe fn add(hwnd: HWND) -> bool {
    let Ok(image) = image::load_from_memory(include_bytes!("tray.png")) else {
        return false;
    };
    let image = image.into_rgba8();
    let (width, height) = image.dimensions();
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = GetDC(null_mut());
    if dc.is_null() {
        return false;
    }
    let mut bits = null_mut();
    let color = CreateDIBSection(dc, &bitmap_info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if !color.is_null() && !bits.is_null() {
        for (dst, src) in std::slice::from_raw_parts_mut(bits.cast::<u8>(), image.as_raw().len())
            .chunks_exact_mut(4)
            .zip(image.as_raw().chunks_exact(4))
        {
            dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
        }
    }
    let mask = CreateBitmap(width as i32, height as i32, 1, 1, null());
    let icon = if !color.is_null() && !mask.is_null() && !bits.is_null() {
        CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        })
    } else {
        null_mut()
    };
    if !mask.is_null() {
        DeleteObject(mask);
    }
    if !color.is_null() {
        DeleteObject(color);
    }
    ReleaseDC(null_mut(), dc);
    if icon.is_null() {
        return false;
    }
    let mut item = NOTIFYICONDATAW {
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: CALLBACK,
        hIcon: icon,
        ..data(hwnd)
    };
    for (dest, ch) in item
        .szTip
        .iter_mut()
        .zip("Prism · 单击打开设置，右键退出".encode_utf16())
    {
        *dest = ch;
    }
    let ok = Shell_NotifyIconW(NIM_ADD, &item) != 0 || Shell_NotifyIconW(NIM_MODIFY, &item) != 0;
    DestroyIcon(icon);
    ok
}

pub fn install(hwnd: HWND) -> bool {
    unsafe {
        let restart = RegisterWindowMessageW(w!("TaskbarCreated"));
        if restart == 0 || SetWindowSubclass(hwnd, Some(callback), 1, restart as usize) == 0 {
            return false;
        }
        if !add(hwnd) {
            RemoveWindowSubclass(hwnd, Some(callback), 1);
            return false;
        }
        true
    }
}

fn remove(hwnd: HWND) {
    unsafe {
        RemoveWindowSubclass(hwnd, Some(callback), 1);
        Shell_NotifyIconW(NIM_DELETE, &data(hwnd));
    }
}

unsafe fn show(hwnd: HWND) {
    ShowWindow(hwnd, SW_SHOW);
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    }
    SetForegroundWindow(hwnd);
}

unsafe fn exit(hwnd: HWND) {
    remove(hwnd);
    PostMessageW(hwnd, WM_CLOSE, 0, 0);
}

unsafe fn menu(hwnd: HWND) {
    let mut at = POINT::default();
    let popup = CreatePopupMenu();
    if !popup.is_null()
        && GetCursorPos(&mut at) != 0
        && AppendMenuW(popup, MF_STRING, OPEN, w!("打开设置中心(&O)")) != 0
        && AppendMenuW(popup, MF_STRING, EXIT, w!("退出 Prism(&X)")) != 0
    {
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            popup,
            TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
            at.x,
            at.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        match command as usize {
            OPEN => show(hwnd),
            EXIT => exit(hwnd),
            _ => {}
        }
    } else {
        show(hwnd);
        crate::native::report("无法打开托盘菜单".into());
    }
    if !popup.is_null() {
        DestroyMenu(popup);
    }
}

unsafe extern "system" fn callback(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    restart: usize,
) -> LRESULT {
    match msg {
        CALLBACK => {
            match lp as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => show(hwnd),
                WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                _ => {}
            }
            return 0;
        }
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
            return 0;
        }
        WM_COMMAND if wp == OPEN || wp == EXIT => {
            if wp == OPEN {
                show(hwnd);
            } else {
                exit(hwnd);
            }
            return 0;
        }
        WM_NCDESTROY => remove(hwnd),
        _ if msg as usize == restart => {
            if !add(hwnd) {
                remove(hwnd);
                show(hwnd);
                crate::native::report("托盘不可用，关闭窗口将退出 Prism".into());
            }
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}
