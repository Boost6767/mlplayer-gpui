//! 桌面悬浮歌词窗。
//!
//! 主窗口在 `on_tick` 里把「当前行 / 下一行」写入全局状态，本模块的独立窗口
//! 只负责展示；窗口本身由 Win32 调整成置顶、不抢焦点、锁定后鼠标穿透。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use gpui_kit::*;

#[derive(Clone, Debug)]
pub struct FloatState {
    pub title: String,
    pub artist: String,
    pub line: String,
    pub next: String,
    pub playing: bool,
    pub accent: u32,
    pub font: f32,
}

impl Default for FloatState {
    fn default() -> Self {
        Self {
            title: String::new(),
            artist: String::new(),
            line: String::new(),
            next: String::new(),
            playing: false,
            accent: 0x7FB4A0,
            font: 34.0,
        }
    }
}

static STATE: OnceLock<Mutex<FloatState>> = OnceLock::new();
static VERSION: AtomicU64 = AtomicU64::new(0);
static SEEN: AtomicU64 = AtomicU64::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(false);
static STYLE_DIRTY: AtomicBool = AtomicBool::new(true);
static HWND_STORE: AtomicIsize = AtomicIsize::new(0);

fn state() -> &'static Mutex<FloatState> {
    STATE.get_or_init(|| Mutex::new(FloatState::default()))
}

/// 主窗口每次刷新歌词时调用；内部做了去重，重复调用不会有额外开销。
pub fn set_text(
    title: &str,
    artist: &str,
    line: &str,
    next: &str,
    playing: bool,
    accent: u32,
    font: f32,
) {
    let Ok(mut state) = state().lock() else {
        return;
    };
    let changed = state.title != title
        || state.artist != artist
        || state.line != line
        || state.next != next
        || state.playing != playing
        || state.accent != accent
        || (state.font - font).abs() > 0.01;
    if !changed {
        return;
    }
    state.title = title.to_string();
    state.artist = artist.to_string();
    state.line = line.to_string();
    state.next = next.to_string();
    state.playing = playing;
    state.accent = accent;
    state.font = font;
    VERSION.fetch_add(1, Ordering::Relaxed);
}

pub fn set_visible(visible: bool) {
    VISIBLE.store(visible, Ordering::Relaxed);
    STYLE_DIRTY.store(true, Ordering::Relaxed);
}

pub fn set_locked(locked: bool) {
    LOCKED.store(locked, Ordering::Relaxed);
    STYLE_DIRTY.store(true, Ordering::Relaxed);
}

pub fn set_font(font: f32) {
    if let Ok(mut state) = state().lock() {
        state.font = font.clamp(16.0, 80.0);
        VERSION.fetch_add(1, Ordering::Relaxed);
    }
}

/// 在应用启动时创建悬浮歌词窗（默认隐藏，由设置决定是否显示）。
pub fn init(cx: &mut App) {
    let window_size = size(px(760.0), px(122.0));
    let window_bounds = cx
        .primary_display()
        .map(|display| {
            let visible = display.visible_bounds();
            let window_size = size(
                window_size.width.min(visible.size.width),
                window_size.height.min(visible.size.height),
            );
            let available_width = visible.size.width - window_size.width;
            let available_height = visible.size.height - window_size.height;
            let bottom_margin = px(36.0).min(available_height);
            Bounds::new(
                point(
                    visible.origin.x + available_width / 2.0,
                    visible.origin.y + available_height - bottom_margin,
                ),
                window_size,
            )
        })
        .unwrap_or_else(|| Bounds::new(point(px(0.0), px(0.0)), window_size));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(window_bounds)),
        titlebar: None,
        kind: WindowKind::PopUp,
        focus: false,
        show: VISIBLE.load(Ordering::Relaxed),
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };
    match open_window(options, cx, |window, cx| {
        if let Some(hwnd) = hwnd_of(window) {
            HWND_STORE.store(hwnd, Ordering::Relaxed);
            apply_style(
                hwnd,
                VISIBLE.load(Ordering::Relaxed),
                LOCKED.load(Ordering::Relaxed),
            );
        }
        cx.new(FloatView::new)
    }) {
        Ok(_) => {}
        Err(error) => eprintln!("[float-lyric] 创建悬浮歌词窗失败：{error}"),
    }
}

#[cfg(target_os = "windows")]
fn hwnd_of(window: &Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(win32.hwnd.get())
}

#[cfg(not(target_os = "windows"))]
fn hwnd_of(_window: &Window) -> Option<isize> {
    None
}

struct FloatView {
    seen_version: u64,
}

impl FloatView {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let result = this.update(cx, |this, cx| {
                    if STYLE_DIRTY.swap(false, Ordering::Relaxed) {
                        let hwnd = HWND_STORE.load(Ordering::Relaxed);
                        if hwnd != 0 {
                            apply_style(
                                hwnd,
                                VISIBLE.load(Ordering::Relaxed),
                                LOCKED.load(Ordering::Relaxed),
                            );
                        }
                        cx.notify();
                    }
                    let version = VERSION.load(Ordering::Relaxed);
                    if version != this.seen_version {
                        this.seen_version = version;
                        cx.notify();
                    }
                });
                if result.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            seen_version: u64::MAX,
        }
    }
}

impl Render for FloatView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if !VISIBLE.load(Ordering::Relaxed) {
            return div().w_full().h_full().into_any_element();
        }
        let state = state()
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default();
        let accent = rgb(state.accent);
        let accent_border = rgba((state.accent << 8) | 0x55);
        let font = state.font.clamp(16.0, 50.0);
        let line = if state.line.trim().is_empty() {
            state.title.clone()
        } else {
            state.line.clone()
        };
        let line = if line.trim().is_empty() {
            "ML Player".to_string()
        } else {
            line
        };

        let subtitle = if state.next.trim().is_empty() {
            if state.artist.is_empty() {
                state.title.clone()
            } else {
                format!("{} · {}", state.title, state.artist)
            }
        } else {
            state.next.clone()
        };

        div()
            .w_full()
            .h_full()
            .rounded(px(18.0))
            .bg(rgba(0x0B0C12F5))
            .border(px(1.0))
            .border_color(accent_border)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(3.0))
            .px(px(22.0))
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                // 未锁定时拖动窗口
                if !LOCKED.load(Ordering::Relaxed) {
                    window.start_window_move();
                }
            })
            .child(
                div()
                    .w_full()
                    .text_size(px(font))
                    .line_height(px(font * 1.2))
                    .font_weight(FontWeight::BOLD)
                    .text_color(accent)
                    .text_center()
                    .truncate()
                    .child(line),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(font * 0.42))
                    .line_height(px(font * 0.55))
                    .text_color(rgba(0xFFFFFF8A))
                    .text_center()
                    .truncate()
                    .child(subtitle),
            )
            .into_any_element()
    }
}

#[cfg(target_os = "windows")]
fn apply_style(hwnd: isize, visible: bool, locked: bool) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SW_HIDE, SW_SHOWNOACTIVATE, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_NOACTIVATE,
        WS_EX_TRANSPARENT,
    };

    let hwnd = hwnd as HWND;
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let mut next = current | WS_EX_NOACTIVATE as isize;
        if locked {
            next |= WS_EX_TRANSPARENT as isize;
        } else {
            next &= !(WS_EX_TRANSPARENT as isize);
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        if visible {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_style(_hwnd: isize, _visible: bool, _locked: bool) {}
