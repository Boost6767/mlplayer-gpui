#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod bilibili;
mod data;
mod float_lyric;
mod hotkeys;
mod lyrics;
mod media;
mod mp4_audio;
mod net;
mod netease;
mod qishui;
mod semantic;
mod tray;
mod video;
mod win_icon;

use std::borrow::Cow;

use gpui_kit::*;

actions!(mlplayer, [Quit]);

struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if path == "icon.png" {
            return Ok(Some(Cow::Borrowed(
                &include_bytes!("../assets/icon.png")[..],
            )));
        }
        // 先走 GPUI Kit 内置的 Lucide 图标资源（icons/*.svg），
        // 再回退到文件系统（assets 目录、用户封面等）。
        if let Ok(Some(bytes)) = gpui_kit::assets::AllAssets.load(path) {
            return Ok(Some(bytes));
        }
        let bytes = std::fs::read(path).ok();
        Ok(bytes.map(Cow::Owned))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        gpui_kit::assets::AllAssets.list(path)
    }
}

fn main() {
    application().with_assets(Assets).run(|cx| {
        gpui_kit::init(cx);
        gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx| {
            tray::shutdown();
            cx.quit();
        });
        open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(80.0), px(80.0)),
                    size(px(1180.0), px(780.0)),
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("ML Player · GPUI Lite".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                window_min_size: Some(size(px(980.0), px(640.0))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| app::AppView::new(window, cx)),
        )
        .expect("无法打开 ML Player 窗口");
        // 悬浮歌词独立窗口（默认隐藏，由设置决定是否显示）
        float_lyric::init(cx);
        win_icon::apply();
        if let Some(hwnd) = win_icon::find_window() {
            media::init(hwnd);
            tray::set_main_hwnd(hwnd);
        }
        // 保留托盘线程句柄，以便退出时清理消息线程。
        match tray::create_tray("ML Player GPUI") {
            Ok(handle) => {
                tray::retain(handle);
            }
            Err(e) => {
                eprintln!("[tray] 创建失败：{}", e);
            }
        }
    });
}

