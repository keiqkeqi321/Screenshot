use crate::{
    native::{self, Binding, Desktop, Event},
    settings::{self, get, Flag::*},
};
use gpui_kit::{prelude::FluentBuilder, *};
use nsh_platform_gpui::{AppOptions, AppView};
use std::time::Duration;
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{PostMessageW, ShowWindow, SW_SHOW, WM_CLOSE},
};
const SURFACE: u32 = 0x111214;
const PANEL: u32 = 0x1c1d21;
const MINT: u32 = 0x68d5c3;
const LINE: u32 = 0x2c2e33;
const PAGES: [(&str, u32); 9] = [
    ("常规", 0xE713),
    ("外观", 0xE790),
    ("快捷键", 0xE765),
    ("截图", 0xE7C5),
    ("贴图", 0xE718),
    ("标注", 0xE70F),
    ("保存", 0xE74E),
    ("取色识别", 0xEF3C),
    ("关于", 0xE946),
];
mod guide {
    use nsh_core::prelude::*;
    #[component]
    pub fn Guide() -> impl IntoElement {
        view()
            .flex_1()
            .flex_row()
            .items_center()
            .bg(rgb(super::SURFACE))
            .child(
                text(|| "截图时按 P 进入取色，按 C 复制颜色。")
                    .text_color(rgb(0xc0c7cd))
                    .text_size(px(13.)),
            )
    }
}
struct Panel {
    desktop: Desktop,
    guide: Entity<AppView>,
    focus: FocusHandle,
    status: String,
    keys: [Binding; 2],
    page: usize,
}
fn icon(code: u32) -> Div {
    div()
        .font_family("Segoe MDL2 Assets")
        .text_size(px(16.))
        .child(char::from_u32(code).unwrap().to_string())
}
// AccessKit's fallback synthesizes a click at the node center. Dispatch the
// same action directly so DPI or a layout change cannot target another row.
trait Activate: Sized {
    fn activate(self, action: impl Fn(&mut Window, &mut App) + Clone + 'static) -> Self;
}
impl Activate for Stateful<Div> {
    fn activate(self, action: impl Fn(&mut Window, &mut App) + Clone + 'static) -> Self {
        let accessible = action.clone();
        self.on_a11y_action(AccessibleAction::Click, move |_, w, cx| accessible(w, cx))
            .on_click(move |_, w, cx| action(w, cx))
    }
}
fn hwnd(w: &Window) -> Option<HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(w).ok()?.as_raw() {
        RawWindowHandle::Win32(raw) => Some(raw.hwnd.get() as HWND),
        _ => None,
    }
}
// A dirty GPUI frame may stay queued after the Windows frame worker goes idle.
// Invalidate this HWND only; never render recursively inside an input callback.
fn repaint(w: &mut Window) {
    w.refresh();
    if let Some(hwnd) = hwnd(w) {
        unsafe {
            windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}
fn command(
    cx: &Context<Panel>,
    f: impl Fn(&mut Panel, &mut Window, &mut Context<Panel>) + Clone + 'static,
) -> impl Fn(&mut Window, &mut App) + Clone + 'static {
    let panel = cx.entity().downgrade();
    move |w, cx| {
        let _ = panel.update(cx, |p, cx| f(p, w, cx));
        w.defer(cx, |w, _| repaint(w));
    }
}
fn button(id: &'static str, label: &'static str, index: isize) -> Stateful<Div> {
    div()
        .id(id)
        .accessibility_id(id)
        .role(Role::Button)
        .aria_label(label)
        .tab_index(index)
        .border_1()
        .border_color(rgba(0))
        .focus_visible(|s| s.border_color(rgb(MINT)))
        .cursor_pointer()
        .flex()
        .items_center()
        .rounded(px(7.))
}
fn muted() -> u32 {
    if get(Contrast) {
        0xe0e4eb
    } else {
        0xa7adb7
    }
}
fn key_name(key: u16, b: Binding) -> String {
    let key = format!(
        "F{}",
        key - windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F1 + 1
    );
    match b {
        Binding::Primary => key,
        Binding::Alternate => format!("Ctrl + Alt + {key}"),
        Binding::Unavailable => format!("{key} 不可用"),
    }
}
impl Panel {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut warning = settings::load()
            .err()
            .map(|e| format!("已使用默认设置 · {e}"));
        let (desktop, events) = Desktop::start();
        let panel_hwnd = hwnd(window);
        let tray = panel_hwnd.is_some_and(crate::tray::install);
        if !tray {
            window.activate_window();
            warning = Some("托盘不可用，关闭窗口将退出 Prism".into());
        } else if warning.is_none() {
            if let Err(e) = settings::init_startup() {
                warning = Some(format!("开机自启动未开启 · {e}"));
            }
        }
        let start_in_tray = std::env::args_os().any(|arg| arg == "--tray");
        if !tray || !start_in_tray {
            if let Some(hwnd) = panel_hwnd {
                unsafe { ShowWindow(hwnd, SW_SHOW) };
            }
        }
        let guide = cx.new(|cx| {
            let app = AppView::new(
                AppOptions {
                    inline_root: true,
                    app_id: "dev.prism.capture".into(),
                    ..Default::default()
                },
                window,
                cx,
            );
            app.load(nsh_platform_gpui::App::Rust(nsh_platform_gpui::Root::of::<
                guide::Guide,
            >()));
            app
        });
        let handle = window.window_handle();
        let focus = cx.focus_handle();
        if !start_in_tray {
            window.focus(&focus, cx);
        }
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this
                    .update(cx, |panel, cx| {
                        match event {
                            Event::Ready(keys) => {
                                panel.keys = keys;
                                panel.status = if let Some(e) = warning.take() {
                                    e
                                } else if keys.contains(&Binding::Unavailable) {
                                    "部分快捷键不可用，可用右上角按钮".into()
                                } else if keys.contains(&Binding::Alternate) {
                                    "默认键被占用，已启用备用键".into()
                                } else {
                                    "全局快捷键已就绪".into()
                                };
                            }
                            Event::Status(message) => panel.status = message,
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                let _ = cx.update_window(handle, |_, w, _| repaint(w));
            }
        })
        .detach();
        Self {
            desktop,
            guide,
            focus,
            status: "正在注册快捷键…".into(),
            keys: [Binding::Unavailable; 2],
            page: 0,
        }
    }
    fn action(&self, i: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let (id, label, symbol) = [("snip", "截图", 0xE7C5), ("paste", "贴图", 0xE718)][i];
        let key = key_name(native::function_keys()[i], self.keys[i]);
        button(id, label, 20 + i as isize)
            .hover(|s| s.bg(rgb(0x2a2d32)))
            .aria_label(format!("{label} {key}"))
            .h(px(33.))
            .px(px(10.))
            .gap(px(8.))
            .bg(rgb(if i == 0 { 0x203834 } else { PANEL }))
            .text_color(rgb(if i == 0 { MINT } else { 0xe5e8ec }))
            .child(icon(symbol))
            .child(label)
            .child(
                div()
                    .font_family("Segoe UI")
                    .text_size(px(12.))
                    .text_color(rgb(if self.keys[i] == Binding::Unavailable {
                        0xffb48a
                    } else {
                        muted()
                    }))
                    .child(key),
            )
            .activate(command(cx, move |p, w, cx| {
                if i == 0 && get(HidePanel) {
                    w.minimize_window();
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(230))
                            .await;
                        let _ = this.update(cx, |p, _| p.desktop.invoke(true));
                    })
                    .detach();
                } else {
                    p.desktop.invoke(i == 0)
                }
            }))
    }
    fn content(&self, cx: &mut Context<Self>) -> Div {
        let section = |t: &'static str| {
            div()
                .text_size(px(13.))
                .text_color(rgb(MINT))
                .pt(px(7.))
                .child(t)
        };
        let info = |title: &'static str, detail: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(div().text_size(px(14.)).child(title))
                .child(
                    div()
                        .text_color(rgb(muted()))
                        .text_size(px(13.))
                        .child(detail),
                )
        };
        let group = |rows: Vec<AnyElement>| {
            div()
                .flex()
                .flex_col()
                .bg(rgb(PANEL))
                .border_1()
                .border_color(rgb(LINE))
                .rounded(px(10.))
                .p(px(4.))
                .gap(px(2.))
                .children(rows)
        };
        let mut index = 9;
        let mut toggle = |flag: settings::Flag, title: &'static str, description: &'static str| {
            index += 1;
            let on = get(flag);
            button(title, title, index)
                .hover(|s| s.bg(rgb(0x2a2d32)))
                .role(Role::Switch)
                .aria_toggled(if on { Toggled::True } else { Toggled::False })
                .aria_description(description)
                .h(px(if get(Compact) { 56. } else { 68. }))
                .px(px(14.))
                .justify_between()
                .child(info(title, description))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .w(px(36.))
                        .h(px(20.))
                        .rounded_full()
                        .px(px(3.))
                        .when(on, |d| d.justify_end())
                        .bg(rgb(if on { MINT } else { 0x525661 }))
                        .child(div().rounded_full().size(px(14.)).bg(rgb(if on {
                            SURFACE
                        } else {
                            0xf2f3f6
                        }))),
                )
                .activate(command(cx, move |p, _, cx| {
                    match settings::toggle(flag) {
                        Ok(()) if matches!(flag, SnipF2 | PinF4) => p.desktop.rebind(),
                        Ok(()) => {
                            p.status =
                                format!("{title} · 已{}", if get(flag) { "开启" } else { "关闭" })
                        }
                        Err(e) => p.status = format!("未更改 · 设置保存失败 {e}"),
                    }
                    cx.notify();
                }))
                .into_any_element()
        };
        let body = div().flex().flex_col().gap(px(13.));
        match self.page {
            0 => body
                .child(section("启动与窗口"))
                .child(group(vec![
                    toggle(
                        AutoStart,
                        "开机自启动",
                        "登录 Windows 后自动在托盘运行，不弹出设置中心",
                    ),
                    toggle(
                        HidePanel,
                        "截图前最小化设置中心",
                        "仅在点击右上角的截图按钮时生效",
                    ),
                    toggle(Tips, "显示取色提示", "在常规页显示取色快捷键"),
                ]))
                .child(info(
                    "关闭窗口时收起到托盘",
                    "快捷键和贴图继续可用。单击托盘图标打开设置，右键可退出。",
                ))
                .when(get(Tips), |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.))
                            .mt(px(6.))
                            .child(icon(0xEA80).text_color(rgb(MINT)))
                            .child(div().h(px(30.)).flex_1().child(self.guide.clone())),
                    )
                }),
            1 => body
                .child(section("石墨  /  冰川青"))
                .child(group(vec![
                    toggle(
                        Contrast,
                        "增强文字对比度",
                        "提亮设置中心的说明文字与侧栏标签",
                    ),
                    toggle(Compact, "紧凑布局", "减小设置项的垂直间距"),
                ]))
                .child(info("界面缩放", "跟随 Windows 显示设置。")),
            2 => body
                .child(section("全局快捷键"))
                .child(group(vec![
                    toggle(SnipF2, "使用 F2 截图", "关闭时使用 F1"),
                    toggle(PinF4, "使用 F4 贴图", "关闭时使用 F3，编辑截图时直接钉住"),
                ]))
                .child(info(
                    "冲突时自动添加 Ctrl + Alt",
                    "右上角显示实际按键。退出冲突程序后可以重新注册。",
                ))
                .child(
                    button("rebind", "重新注册", 15)
                        .hover(|s| s.bg(rgb(0x2a2d32)))
                        .bg(rgb(PANEL))
                        .px(px(16.))
                        .h(px(37.))
                        .w(px(112.))
                        .justify_center()
                        .child("重新注册")
                        .activate(command(cx, |p, _, _| p.desktop.rebind())),
                ),
            3 => body
                .child(section("框选辅助"))
                .child(group(vec![
                    toggle(Lens, "像素放大镜", "框选前显示像素网格、颜色与物理坐标"),
                    toggle(Dimensions, "显示选区尺寸", "以原始像素显示宽度和高度"),
                    toggle(LightMask, "减淡遮罩", "提高选区外冻结画面的亮度"),
                ]))
                .child(info(
                    "松手后继续编辑",
                    "确认复制才会更新剪贴板。Esc 取消截图。",
                )),
            4 => body
                .child(section("鼠标滚轮"))
                .child(group(vec![toggle(
                    FineZoom,
                    "精细缩放",
                    "每格放大 5%，关闭时为 12%",
                )]))
                .child(info(
                    "贴图操作",
                    "Ctrl + 滚轮调整透明度。空格打开工具条继续编辑。",
                )),
            5 => body
                .child(section("新笔迹"))
                .child(group(vec![
                    toggle(BlueInk, "冰川青笔色", "关闭时使用珊瑚红，保留已有笔迹颜色"),
                    toggle(WideInk, "加粗线条", "使用 6 px 笔宽，关闭时为 3 px"),
                ]))
                .child(info(
                    "适用于截图和贴图",
                    "画笔、矩形和箭头共用这些设置。Ctrl + Z 撤销上一笔。",
                )),
            6 => body
                .child(section("PNG 另存为"))
                .child(group(vec![toggle(
                    Compress,
                    "优先压缩体积",
                    "无损压缩可能耗时更长，关闭时优先保存速度",
                )]))
                .child(info(
                    "保护原文件",
                    "Ctrl + S 选择位置，取消后返回编辑。写入成功后才替换文件。",
                )),
            7 => body
                .child(section("像素取色"))
                .child(group(vec![
                    toggle(
                        Rgb,
                        "默认复制 RGB",
                        "关闭时复制 HEX。Shift + C 临时切换格式。",
                    ),
                    toggle(Lens, "像素放大镜", "在框选前自动显示，关闭后仍可按 P 取色"),
                ]))
                .child(info(
                    "从原始快照采样",
                    "按 P 或点工具条的取色，再单击像素。也可直接按 C。",
                ))
                .child(info(
                    "截图文字识别",
                    "框选后单击「提取文字」，或按 O。Windows 本机离线识别，结果直接复制，截图保留。",
                ))
                .child(info(
                    "中文识别",
                    "如无法识别，请在 Windows 设置中安装简体中文语言的 OCR 组件。",
                )),
            _ => body
                .child(section(concat!(
                    "Prism  ",
                    env!("CARGO_PKG_VERSION"),
                    "   /   Windows x64"
                )))
                .child(info(
                    "本地处理",
                    "不上传截图，不保存截图历史。设置保存在本机用户目录。",
                ))
                .child(info("渲染与捕获", "GPUI Kit · GPUI Fast · NSH · Win32 GDI"))
                .child(info(
                    "退出之前",
                    "贴图只在本次运行中保留，请先另存需要的图片。",
                )),
        }
    }
}
impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title_button = |close: bool| {
            let (id, label, glyph, index) = if close {
                ("close", "关闭窗口并收起到托盘", 0xE8BB, 23)
            } else {
                ("minimize", "最小化", 0xE921, 22)
            };
            button(id, label, index)
                .size(px(32.))
                .justify_center()
                .text_color(rgb(muted()))
                .hover(move |s| s.bg(rgb(if close { 0xac3441 } else { LINE })))
                .child(icon(glyph).text_size(px(11.)))
                .activate(move |w, _| {
                    if !close {
                        w.minimize_window();
                    } else if let Some(hwnd) = hwnd(w) {
                        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                    } else {
                        w.remove_window();
                    }
                })
        };
        let page = self.page;
        let nav = PAGES
            .iter()
            .enumerate()
            .map(|(i, &(label, symbol))| {
                let active = i == page;
                let select = command(cx, move |p, w, cx| {
                    if p.page != i {
                        p.page = i;
                        w.set_window_title(&format!("Prism 设置中心 · {label}"));
                        cx.notify();
                    }
                });
                let down = select.clone();
                button(label, label, 1 + i as isize)
                    // AccessKit suppresses Windows Invoke for buttons with a selected state.
                    .when(active, |d| d.aria_description("当前页面"))
                    .h(px(39.))
                    .px(px(12.))
                    .gap(px(13.))
                    .text_size(px(14.))
                    .text_color(rgb(if active { MINT } else { muted() }))
                    .when(active, |d| d.bg(rgb(0x203432)))
                    .hover(move |s| s.bg(rgb(if active { 0x203432 } else { 0x2a2d32 })))
                    .child(icon(symbol))
                    .child(label)
                    // Change pages on press; don't depend on retaining pending clicks across focus/layout frames.
                    .on_mouse_down(MouseButton::Left, move |_, w, cx| down(w, cx))
                    .on_a11y_action(AccessibleAction::Click, {
                        let f = select.clone();
                        move |_, w, cx| f(w, cx)
                    })
                    .on_click(move |e, w, cx| {
                        if !matches!(e, ClickEvent::Mouse(_)) {
                            select(w, cx)
                        }
                    })
            })
            .collect::<Vec<_>>();
        let content = self.content(cx).id(("page", page));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(SURFACE))
            .font_family("Microsoft YaHei UI")
            .text_size(px(13.))
            .text_color(rgb(0xf1f3f6))
            .track_focus(&self.focus)
            .on_key_down(|event, w, cx| {
                if event.keystroke.key == "tab" {
                    if event.keystroke.modifiers.shift {
                        w.focus_prev(cx)
                    } else {
                        w.focus_next(cx)
                    }
                    cx.stop_propagation();
                }
            })
            .child(
                div()
                    .flex()
                    .h(px(62.))
                    .items_center()
                    .border_b_1()
                    .border_color(rgb(LINE))
                    .px(px(16.))
                    .gap(px(7.))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .h_full()
                            .items_center()
                            .gap(px(10.))
                            .pl(px(7.))
                            .window_control_area(WindowControlArea::Drag)
                            .child(div().text_size(px(25.)).text_color(rgb(MINT)).child("◈"))
                            .child(
                                div()
                                    .font_family("Segoe UI")
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(21.))
                                    .child("Prism"),
                            )
                            .child(div().ml(px(7.)).text_color(rgb(muted())).child("设置中心")),
                    )
                    .child(self.action(0, cx))
                    .child(self.action(1, cx))
                    .child(div().w(px(1.)).h(px(18.)).mx(px(7.)).bg(rgb(LINE)))
                    .child(title_button(false))
                    .child(title_button(true)),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w(px(180.))
                            .p(px(15.))
                            .gap(px(4.))
                            .bg(rgb(0x151619))
                            .border_r_1()
                            .border_color(rgb(LINE))
                            .children(nav),
                    )
                    .child(
                        div()
                            .flex_1()
                            .px(px(32.))
                            .py(px(23.))
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .child(
                                div()
                                    .id("heading")
                                    .role(Role::Heading)
                                    .aria_label(PAGES[page].0)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(24.))
                                    .child(PAGES[page].0),
                            )
                            .child(content),
                    ),
            )
            .child(
                div()
                    .flex()
                    .h(px(42.))
                    .px(px(23.))
                    .items_center()
                    .gap(px(9.))
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .text_size(px(12.))
                    .text_color(rgb(muted()))
                    .child(div().rounded_full().size(px(7.)).bg(rgb(
                        if self.keys.contains(&Binding::Unavailable) {
                            0xffb48a
                        } else {
                            MINT
                        },
                    )))
                    .child(
                        div()
                            .id("status")
                            .role(Role::Status)
                            .aria_label(self.status.clone())
                            .flex_1()
                            .truncate()
                            .child(self.status.clone()),
                    )
                    .child(concat!("Prism   ", env!("CARGO_PKG_VERSION"))),
            )
    }
}
pub fn run() {
    nsh_platform_gpui::set_ui_sets(vec![nsh_base::registry_of([
        nsh_base::parts::core as nsh_base::parts::Part
    ])]);
    let start_in_tray = std::env::args_os().any(|arg| arg == "--tray");
    application().run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            show: !start_in_tray,
            focus: !start_in_tray,
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(800.), px(554.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("Prism 设置中心 · 常规".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            is_resizable: false,
            ..Default::default()
        };
        let task = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Panel::new(window, cx))
        });
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.spawn(async move |cx| {
            if let Err(e) = task.await {
                let message: Vec<_> = format!("Prism 无法创建窗口：{e}\0")
                    .encode_utf16()
                    .collect();
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                        std::ptr::null_mut(),
                        message.as_ptr(),
                        windows_sys::core::w!("Prism"),
                        0x10,
                    );
                }
                cx.update(|app| app.quit());
            }
        })
        .detach();
    });
}
#[cfg(test)]
mod tests {
    use super::{key_name, Binding};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    #[test]
    fn actual_key_labels() {
        assert_eq!(key_name(VK_F1, Binding::Primary), "F1");
        assert_eq!(key_name(VK_F2, Binding::Alternate), "Ctrl + Alt + F2");
        assert_eq!(key_name(VK_F4, Binding::Unavailable), "F4 不可用");
    }
}
