//! 系统级全局热键。
//!
//! 用一个独立线程注册 `RegisterHotKey`：注册和消息循环必须在同一线程，
//! 命中后通过 channel 把动作回传给 UI 线程。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 支持绑定热键的动作，顺序即设置页展示顺序。
pub const ACTIONS: [&str; 9] = [
    "play_pause",
    "prev",
    "next",
    "vol_up",
    "vol_down",
    "mute",
    "seek_back",
    "seek_forward",
    "float_lyric",
];

pub fn action_label(action: &str) -> &'static str {
    match action {
        "play_pause" => "播放 / 暂停",
        "prev" => "上一首",
        "next" => "下一首",
        "vol_up" => "音量 +",
        "vol_down" => "音量 −",
        "mute" => "静音切换",
        "seek_back" => "后退 5 秒",
        "seek_forward" => "前进 5 秒",
        "float_lyric" => "悬浮歌词开关",
        _ => "未命名动作",
    }
}

/// 默认绑定：避开常见的编辑器 / 输入法组合。
pub fn default_bindings() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("play_pause".to_string(), "ctrl+alt+space".to_string());
    map.insert("prev".to_string(), "ctrl+alt+left".to_string());
    map.insert("next".to_string(), "ctrl+alt+right".to_string());
    map.insert("vol_up".to_string(), "ctrl+alt+up".to_string());
    map.insert("vol_down".to_string(), "ctrl+alt+down".to_string());
    map.insert("mute".to_string(), "ctrl+alt+m".to_string());
    map.insert("seek_back".to_string(), "ctrl+alt+,".to_string());
    map.insert("seek_forward".to_string(), "ctrl+alt+.".to_string());
    map.insert("float_lyric".to_string(), "ctrl+alt+l".to_string());
    map
}

/// 把 "ctrl+alt+space" 解析成 (修饰键, 虚拟键码)。
pub fn parse_combo(combo: &str) -> Option<(u32, u32)> {
    let mut modifiers = 0u32;
    let mut key: Option<String> = None;
    for part in combo.split('+') {
        let part = part.trim().to_lowercase();
        if part.is_empty() {
            continue;
        }
        match part.as_str() {
            "ctrl" | "control" => modifiers |= 0x0002,
            "alt" => modifiers |= 0x0001,
            "shift" => modifiers |= 0x0004,
            "win" | "super" | "meta" | "cmd" => modifiers |= 0x0008,
            other => key = Some(other.to_string()),
        }
    }
    let key = key?;
    let vk = match key.as_str() {
        "space" => 0x20,
        "left" | "arrowleft" => 0x25,
        "up" | "arrowup" => 0x26,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "media_play_pause" | "play_pause" => 0xB3,
        "media_next" | "next_track" => 0xB0,
        "media_prev" | "prev_track" => 0xB1,
        "volume_up" => 0xAF,
        "volume_down" => 0xAE,
        "volume_mute" => 0xAD,
        _ => {
            if let Some(rest) = key.strip_prefix('f') {
                if let Ok(index) = rest.parse::<u32>() {
                    if (1..=24).contains(&index) {
                        return Some((modifiers, 0x70 + index - 1));
                    }
                }
            }
            let mut chars = key.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            match ch {
                'a'..='z' => ch.to_ascii_uppercase() as u32,
                '0'..='9' => ch as u32,
                ',' => 0xBC,
                '.' => 0xBE,
                '/' => 0xBF,
                ';' => 0xBA,
                '\'' => 0xDE,
                '[' => 0xDB,
                ']' => 0xDD,
                '-' => 0xBD,
                '=' => 0xBB,
                '`' => 0xC0,
                _ => return None,
            }
        }
    };
    // MOD_NOREPEAT，长按不重复触发
    Some((modifiers | 0x4000, vk))
}

pub struct Hotkeys {
    rx: Receiver<String>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// 实际注册成功的动作数量，便于设置页提示
    pub registered: usize,
}

impl Hotkeys {
    pub fn try_recv(&self) -> Option<String> {
        self.rx.try_recv().ok()
    }

    pub fn start(bindings: &BTreeMap<String, String>) -> Self {
        let (tx, rx) = mpsc::channel::<String>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let combos = bindings
            .iter()
            .filter_map(|(action, combo)| {
                parse_combo(combo).map(|parsed| (action.clone(), combo.clone(), parsed))
            })
            .collect::<Vec<_>>();
        let registered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registered_thread = registered.clone();
        let worker = thread::spawn(move || {
            register_loop(combos, tx, stop_thread, registered_thread);
        });
        // 注册发生在子线程，这里最多等 300ms 拿到结果
        for _ in 0..30 {
            if registered.load(Ordering::Relaxed) > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        Self {
            rx,
            stop,
            worker: Some(worker),
            registered: registered.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(target_os = "windows")]
fn register_loop(
    combos: Vec<(String, String, (u32, u32))>,
    tx: mpsc::Sender<String>,
    stop: Arc<AtomicBool>,
    registered: Arc<std::sync::atomic::AtomicUsize>,
) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MSG, PM_REMOVE, PeekMessageW, WM_HOTKEY,
    };

    unsafe {
        let mut ids: Vec<(i32, String)> = Vec::new();
        for (index, (action, combo, (modifiers, vk))) in combos.iter().enumerate() {
            let id = 0xA000 + index as i32;
            if RegisterHotKey(std::ptr::null_mut(), id, *modifiers, *vk) != 0 {
                ids.push((id, action.clone()));
            } else {
                eprintln!("[hotkeys] 注册失败：{action} = {combo}");
            }
        }
        registered.store(ids.len(), Ordering::Relaxed);

        while !stop.load(Ordering::Relaxed) {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_HOTKEY {
                    if let Some((_, action)) = ids.iter().find(|(id, _)| *id == msg.wParam as i32) {
                        let _ = tx.send(action.clone());
                    }
                }
            }
            thread::sleep(Duration::from_millis(25));
        }

        for (id, _) in ids {
            UnregisterHotKey(std::ptr::null_mut(), id);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn register_loop(
    _combos: Vec<(String, String, (u32, u32))>,
    _tx: mpsc::Sender<String>,
    _stop: Arc<AtomicBool>,
    registered: Arc<std::sync::atomic::AtomicUsize>,
) {
    registered.store(0, Ordering::Relaxed);
}
