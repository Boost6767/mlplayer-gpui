//! Windows 系统媒体控制（SMTC）：锁屏 / 系统媒体弹窗显示歌曲并响应上一首、下一首、播放暂停。

use std::sync::Mutex;
use std::time::Duration;

use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, PlatformConfig};

static CONTROLS: Mutex<Option<MediaControls>> = Mutex::new(None);
static EVENTS: Mutex<Vec<MediaControlEvent>> = Mutex::new(Vec::new());

/// 用主窗口句柄初始化系统媒体会话。
pub fn init(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let config = PlatformConfig {
        dbus_name: "mlplayer_gpui",
        display_name: "ML Player",
        hwnd: Some(hwnd as *mut std::ffi::c_void),
    };
    let mut controls = match MediaControls::new(config) {
        Ok(controls) => controls,
        Err(_) => return,
    };
    if controls
        .attach(|event| {
            if let Ok(mut events) = EVENTS.lock() {
                events.push(event);
            }
        })
        .is_err()
    {
        return;
    }
    if let Ok(mut slot) = CONTROLS.lock() {
        *slot = Some(controls);
    }
}

/// 取出系统媒体控制事件，由界面线程消费。
pub fn drain() -> Vec<MediaControlEvent> {
    EVENTS
        .lock()
        .map(|mut events| std::mem::take(&mut *events))
        .unwrap_or_default()
}

fn cover_uri(cover: Option<&str>) -> Option<String> {
    cover.map(|path| {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("file:///{}", path.replace('\\', "/"))
        }
    })
}

/// 同步当前歌曲与播放状态到系统媒体控制中心。
pub fn update(
    title: &str,
    artist: &str,
    album: &str,
    cover: Option<&str>,
    duration: f64,
    playing: bool,
) {
    let Ok(mut slot) = CONTROLS.lock() else {
        return;
    };
    let Some(controls) = slot.as_mut() else {
        return;
    };
    let cover = cover_uri(cover);
    let _ = controls.set_metadata(MediaMetadata {
        title: Some(title),
        artist: Some(artist),
        album: (!album.is_empty()).then_some(album),
        cover_url: cover.as_deref(),
        duration: (duration > 0.0).then(|| Duration::from_secs_f64(duration)),
    });
    let _ = controls.set_playback(if playing {
        MediaPlayback::Playing { progress: None }
    } else {
        MediaPlayback::Paused { progress: None }
    });
}
