use crate::{
    capture, pin,
    settings::{self, Flag},
};
use async_channel::{Receiver, Sender};
use std::{ptr::null_mut, sync::OnceLock, thread};
use windows_sys::Win32::{
    Graphics::Dwm::DwmFlush,
    System::Threading::GetCurrentThreadId,
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Binding {
    Primary,
    Alternate,
    Unavailable,
}

pub fn function_keys() -> [u16; 2] {
    [
        VK_F1 + settings::get(Flag::SnipF2) as u16,
        VK_F3 + settings::get(Flag::PinF4) as u16,
    ]
}

fn register(id: i32, key: u16) -> Binding {
    unsafe {
        if RegisterHotKey(null_mut(), id, MOD_NOREPEAT, key.into()) != 0 {
            Binding::Primary
        } else if RegisterHotKey(
            null_mut(),
            id,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            key.into(),
        ) != 0
        {
            Binding::Alternate
        } else {
            Binding::Unavailable
        }
    }
}

pub enum Event {
    Ready([Binding; 2]),
    Status(String),
}
static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();

pub fn report(message: String) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Event::Status(message));
    }
}

// Explicit copy uses an uncompressed DIBV5, independent of the PNG save path.
fn dib(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let len = width.checked_mul(height).and_then(|n| n.checked_mul(4));
    if pixels.is_empty() || len.map(|n| n as usize) != Some(pixels.len()) {
        return Err("截图缓冲区尺寸不一致".into());
    }
    let mut out = Vec::new();
    out.try_reserve_exact(124 + pixels.len())
        .map_err(|_| "可用内存不足")?;
    // Opaque 32-bit BI_RGB: leave the masks zero. With BI_BITFIELDS the
    // clipboard decoder expects another 12 bytes after a V5 header.
    for field in [124, width, height, (32 << 16) | 1, 0, pixels.len() as u32] {
        out.extend_from_slice(&field.to_le_bytes());
    }
    out.resize(124, 0);
    out[56..60].copy_from_slice(&0x73524742_u32.to_le_bytes()); // LCS_sRGB
    out[108] = 4; // LCS_GM_IMAGES
    for row in pixels.rchunks_exact(width as usize * 4) {
        out.extend_from_slice(row);
    }
    for a in out[127..].iter_mut().step_by(4) {
        *a = 255;
    }
    Ok(out)
}

pub fn copy(width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
    dib(width, height, bgra).and_then(|data| {
        // EmptyClipboard needs an actual owner even after the overlay is destroyed.
        let owner = unsafe {
            CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                std::ptr::null(),
            )
        };
        if owner.is_null() {
            return Err("无法初始化剪贴板窗口".into());
        }
        let written = clipboard_win::Clipboard::new_attempts_for(owner.cast(), 10)
            .and_then(|_guard| clipboard_win::raw::set(clipboard_win::formats::CF_DIBV5, &data));
        unsafe {
            DestroyWindow(owner);
        }
        written.map_err(|e| format!("剪贴板写入失败：{e}"))
    })?;
    report(format!("已复制  {width} × {height} px"));
    Ok(())
}

fn paste() -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("剪贴板不可用：{e}"))?;
    let img = clipboard.get_image().map_err(|e| match e {
        arboard::Error::ContentNotAvailable => "剪贴板里没有图片，请先复制图片".to_owned(),
        _ => format!("无法读取剪贴板图片：{e}"),
    })?;
    let mut pixels = img.bytes.into_owned();
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    pin::open(img.width as u32, img.height as u32, pixels)?;
    report(format!("已置顶  {} × {} px", img.width, img.height));
    Ok(())
}

const SNIP: u32 = WM_APP + 1;
const PIN: u32 = WM_APP + 2;
const REBIND: u32 = WM_APP + 3;

fn bind(tx: &Sender<Event>) {
    let [snip, pin] = function_keys();
    let _ = tx.try_send(Event::Ready([register(1, snip), register(3, pin)]));
}

unsafe fn unbind() {
    UnregisterHotKey(null_mut(), 1);
    UnregisterHotKey(null_mut(), 3);
}

pub struct Desktop {
    id: u32,
    worker: Option<thread::JoinHandle<()>>,
}

impl Desktop {
    pub fn start() -> (Self, Receiver<Event>) {
        let (tx, rx) = async_channel::unbounded();
        let _ = EVENTS.set(tx.clone());
        let (ready, wait) = std::sync::mpsc::sync_channel(1);
        let worker = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut msg = MSG::default();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
            bind(&tx);
            let _ = ready.send(GetCurrentThreadId());
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                let action = match (msg.message, msg.wParam) {
                    (REBIND, _) => {
                        unbind();
                        bind(&tx);
                        continue;
                    }
                    (WM_HOTKEY, 1) => capture::start(),
                    (SNIP, _) => {
                        DwmFlush();
                        capture::start()
                    }
                    (WM_HOTKEY, 3) | (PIN, _) if capture::pin_active() => Ok(()),
                    (WM_HOTKEY, 3) | (PIN, _) => paste(),
                    _ => {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                        continue;
                    }
                };
                if let Err(e) = action {
                    report(e);
                }
            }
            capture::shutdown();
            pin::shutdown();
            unbind();
        });
        (
            Self {
                id: wait.recv().expect("桌面线程启动失败"),
                worker: Some(worker),
            },
            rx,
        )
    }

    pub fn invoke(&self, capture: bool) {
        self.post(if capture { SNIP } else { PIN })
    }
    pub fn rebind(&self) {
        self.post(REBIND);
    }
    fn post(&self, msg: u32) {
        if unsafe { PostThreadMessageW(self.id, msg, 0, 0) } == 0 {
            report("桌面操作发送失败，请重新启动 Prism".into());
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.id, WM_QUIT, 0, 0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "temporarily registers hotkeys on the calling test thread"]
    fn rebind_releases_only_own_keys() {
        let (tx, rx) = async_channel::unbounded();
        assert_eq!(function_keys(), [VK_F1, VK_F3]);
        for _ in 0..2 {
            bind(&tx);
            let Event::Ready(keys) = rx.try_recv().unwrap() else {
                panic!()
            };
            for (i, key) in keys.into_iter().enumerate() {
                assert_eq!(
                    unsafe { UnregisterHotKey(null_mut(), 1 + 2 * i as i32) } != 0,
                    key != Binding::Unavailable
                );
            }
            unsafe { unbind() };
        }
    }
    #[test]
    fn dib_is_bottom_up_and_opaque() {
        let data = dib(1, 2, &[4, 5, 6, 0, 7, 8, 9, 1]).unwrap();
        assert_eq!(&data[124..], &[7, 8, 9, 255, 4, 5, 6, 255]);
        assert_eq!(&data[12..16], &[1, 0, 32, 0]);
    }
    #[test]
    fn dib_roundtrips_with_the_clipboard_decoder() {
        let raw = dib(
            2,
            2,
            &[0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 255, 255, 0],
        )
        .unwrap();
        let decoder =
            image::codecs::bmp::BmpDecoder::new_without_file_header(std::io::Cursor::new(raw))
                .unwrap();
        let image = image::DynamicImage::from_decoder(decoder)
            .unwrap()
            .into_rgba8();
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(
            image.into_raw(),
            [255, 0, 0, 255, 0, 0, 255, 255, 0, 255, 0, 255, 255, 255, 255, 255,]
        );
    }

    #[test]
    fn reject_bad_image_before_touching_clipboard() {
        assert!(dib(u32::MAX, 8, &[1]).is_err());
        assert!(dib(1, 2, &[1, 2, 3, 4]).is_err());
        assert!(dib(0, 0, &[]).is_err());
    }
}
