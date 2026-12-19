//! Exercise the packaged Win32 input path in a separate Prism with disposable preferences.
use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, POINT},
    Graphics::Gdi::{ClientToScreen, GetDC, GetPixel, ReleaseDC},
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

unsafe extern "system" fn find(hwnd: HWND, state: LPARAM) -> i32 {
    let (pid, found) = &mut *(state as *mut (u32, HWND));
    let mut owner = 0;
    GetWindowThreadProcessId(hwnd, &mut owner);
    if owner == *pid && IsWindowVisible(hwnd) != 0 && title(hwnd).starts_with("Prism 设置中心")
    {
        *found = hwnd;
        return 0;
    }
    1
}
unsafe fn title(hwnd: HWND) -> String {
    let mut text = [0u16; 128];
    let n = GetWindowTextW(hwnd, text.as_mut_ptr(), 128);
    String::from_utf16_lossy(&text[..n as usize])
}
fn wait(mut ok: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while !ok() {
        if t.elapsed() > Duration::from_secs(5) {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
    true
}
#[test]
#[ignore = "opens an isolated native Prism and checks all nine sidebar mouse targets"]
fn sidebar_mouse_navigation() {
    let dir = tempfile::tempdir().unwrap();
    let prefs = dir.path().join("Prism/settings-v1");
    std::fs::create_dir(prefs.parent().unwrap()).unwrap();
    std::fs::write(&prefs, (32768 + 16384 + 51).to_string()).unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_prism"))
        .env("LOCALAPPDATA", dir.path())
        .env("PRISM_TEST_NO_AUTOSTART", "1")
        .spawn()
        .unwrap();
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut state: (u32, HWND) = (app.id(), std::ptr::null_mut());
        assert!(wait(|| {
            EnumWindows(Some(find), (&mut state as *mut _) as isize);
            !state.1.is_null()
        }));
        let hwnd = state.1;
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            40,
            40,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE,
        );
        let scale = GetDpiForWindow(hwnd) as f64 / 96.;
        println!("DPI scale={scale}");
        let click = |x: i32, y: i32, paced: bool| {
            let lp =
                (((y as f64 * scale).round() as isize) << 16) | (x as f64 * scale).round() as isize;
            for (msg, wp) in [(WM_MOUSEMOVE, 0), (WM_LBUTTONDOWN, 1), (WM_LBUTTONUP, 0)] {
                assert_ne!(PostMessageW(hwnd, msg, wp, lp), 0);
                // Let Windows deliver hover and focus frames between messages as for a physical click.
                if paced && msg != WM_LBUTTONUP {
                    thread::sleep(Duration::from_millis(45));
                }
            }
        };
        let pages = [
            "常规",
            "外观",
            "快捷键",
            "截图",
            "贴图",
            "标注",
            "保存",
            "取色识别",
            "关于",
        ];
        let pixel = |x: i32, y: i32| {
            let mut pt = POINT {
                x: (x as f64 * scale).round() as i32,
                y: (y as f64 * scale).round() as i32,
            };
            ClientToScreen(hwnd, &mut pt);
            let dc = GetDC(std::ptr::null_mut());
            let color = GetPixel(dc, pt.x, pt.y);
            ReleaseDC(std::ptr::null_mut(), dc);
            color
        };
        let mut failure = None;
        // Exercise the first click after the GPUI frame worker has gone idle.
        thread::sleep(Duration::from_secs(3));
        if !title(hwnd).ends_with("常规") || pixel(145, 89) != 0x323420 {
            let current = title(hwnd);
            PostMessageW(hwnd, WM_COMMAND, 0x5102, 0);
            assert!(wait(|| app.try_wait().unwrap().is_some()));
            panic!("Initial page not visible or test window was operated: {current}");
        }
        let selected = pixel(145, 89);
        println!("selected={selected:x} inactive={:x}", pixel(145, 132));
        for i in [1, 2, 3, 4, 5, 6, 7, 8, 0] {
            let start = Instant::now();
            click(90, 89 + i * 43, i % 2 == 1);
            let target = pages[i as usize];
            if !wait(|| {
                title(hwnd).ends_with(target)
                    && pixel(145, 89 + i * 43) == 0x323420
                    && (i == 0 || pixel(145, 89) != 0x323420)
            }) {
                failure = Some(format!(
                    "expected {target}, got {}, active pixel={:x}",
                    title(hwnd),
                    pixel(145, 89 + i * 43)
                ));
                break;
            }
            println!("mouse -> {} in {:?}", title(hwnd), start.elapsed());
            if i == 2 || i == 3 {
                let expected = if i == 2 { "49459" } else { "49458" };
                let before = pixel(728, 204);
                click(728, 204, true);
                if !wait(|| {
                    std::fs::read_to_string(&prefs).as_deref().ok() == Some(expected)
                        && pixel(728, 204) != before
                }) {
                    failure = Some(format!(
                        "{target}: toggle expected {expected}, got {:?}, pixel {before:x} -> {:x}",
                        std::fs::read_to_string(prefs),
                        pixel(728, 204)
                    ));
                    break;
                }
                println!(
                    "{target} switch persisted {expected}, visible {before:x} -> {:x}",
                    pixel(728, 204)
                );
            }
            thread::sleep(Duration::from_millis(100));
        }
        if failure.is_none() {
            click(770, 26, true);
            if !wait(|| IsWindowVisible(hwnd) == 0) || IsWindow(hwnd) == 0 {
                failure = Some("close button did not hide the panel".into());
            } else {
                PostMessageW(hwnd, WM_COMMAND, 0x5101, 0);
                if !wait(|| IsWindowVisible(hwnd) != 0) {
                    failure = Some("tray open did not show the panel".into());
                } else {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    if !wait(|| IsWindowVisible(hwnd) == 0) || IsWindow(hwnd) == 0 {
                        failure = Some("WM_CLOSE did not hide the panel".into());
                    }
                }
            }
        }
        if app.try_wait().unwrap().is_none() {
            PostMessageW(hwnd, WM_COMMAND, 0x5102, 0);
        }
        assert!(wait(|| app.try_wait().unwrap().is_some()));
        assert!(failure.is_none(), "{failure:?}");
        assert!(app.wait().unwrap().success());
    }
}
