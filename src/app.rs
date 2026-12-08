use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{Datelike, TimeZone, Timelike};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::Icon;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::*;

use crate::audio::AudioEngine;
use crate::data::{self, AppData, Song};
use crate::lyrics::{Lyrics, WordSpan};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Home,
    Wall,
    Search,
    Liked,
    Local,
    Collections,
    Discover,
    Player,
    /// B 站视频页：全窗口播放画面，控件对齐系统播放器的基础操作。
    BiliVideo,
    Settings,
}

#[derive(Clone, Debug)]
enum RowMode {
    Normal,
    Playlist(String),
    Queue,
}

/// 视频页底部的两条自绘滑条。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoBarKind {
    Seek,
    Volume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayMode {
    ListLoop,
    SingleLoop,
    Sequential,
    Shuffle,
}

/// 歌词自动滚动的逐帧逼近参数：每帧 16ms，时间常数越小追得越紧。
const LYRIC_SCROLL_FRAME_MS: u64 = 16;
const LYRIC_SCROLL_TAU: f32 = 0.075;
/// 一帧最多追多少进度，避免首帧跳变太猛
const LYRIC_SCROLL_MAX_STEP: f32 = 0.28;
/// 一帧内认为“已经对中”的误差
const LYRIC_SCROLL_SNAP_PX: f32 = 0.35;
/// 一次居中最多追多少帧（约 1.4s），够覆盖行高回流后的二次校正
const LYRIC_SCROLL_MAX_FRAMES: u32 = 88;

impl PlayMode {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::SingleLoop,
            2 => Self::Sequential,
            3 => Self::Shuffle,
            _ => Self::ListLoop,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::ListLoop => 0,
            Self::SingleLoop => 1,
            Self::Sequential => 2,
            Self::Shuffle => 3,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ListLoop => "列表循环",
            Self::SingleLoop => "单曲循环",
            Self::Sequential => "顺序播放",
            Self::Shuffle => "随机播放",
        }
    }

    fn next(self) -> Self {
        // 与原版 renderer.js 对齐: order→loop→single→shuffle→order
        match self {
            Self::Sequential => Self::ListLoop,
            Self::ListLoop => Self::SingleLoop,
            Self::SingleLoop => Self::Shuffle,
            Self::Shuffle => Self::Sequential,
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::ListLoop => IconName::Repeat,
            Self::SingleLoop => IconName::Repeat1,
            Self::Sequential => IconName::List,
            Self::Shuffle => IconName::Shuffle,
        }
    }
}

const APP_ICON: &str = "icon.png";

const EQ_BANDS: usize = 10;
const EQ_LABELS: [&str; EQ_BANDS] = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
const LYRIC_SCROLL_PADDING_ROWS: usize = 16;
/// 歌词字号范围：上下限都放开，方便大屏或投屏用超大字号。
const LYRIC_FONT_MIN: f32 = 12.0;
const LYRIC_FONT_MAX: f32 = 128.0;

fn eq_from_vec(vec: &[f32]) -> [f32; EQ_BANDS] {
    let mut arr = [0.0f32; EQ_BANDS];
    for (i, v) in vec.iter().take(EQ_BANDS).enumerate() {
        arr[i] = *v;
    }
    arr
}

/// 搜索来源：前两个走本地曲库，后三个是在线音源。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SearchSource {
    Local,
    Semantic,
    Netease,
    Qishui,
    Bilibili,
}

impl SearchSource {
    const ALL: [SearchSource; 5] = [
        SearchSource::Local,
        SearchSource::Semantic,
        SearchSource::Netease,
        SearchSource::Qishui,
        SearchSource::Bilibili,
    ];

    fn id(self) -> &'static str {
        match self {
            SearchSource::Local => "search-mode-keyword",
            SearchSource::Semantic => "search-mode-ai",
            SearchSource::Netease => "search-mode-cloud",
            SearchSource::Qishui => "search-mode-qishui",
            SearchSource::Bilibili => "search-mode-bili",
        }
    }

    fn label(self) -> &'static str {
        match self {
            SearchSource::Local => "关键词搜索",
            SearchSource::Semantic => "AI 语义找歌",
            SearchSource::Netease => "网易云音乐",
            SearchSource::Qishui => "汽水音乐",
            SearchSource::Bilibili => "B站",
        }
    }

    fn is_online(self) -> bool {
        !matches!(self, SearchSource::Local | SearchSource::Semantic)
    }

    fn is_netease(self) -> bool {
        self == SearchSource::Netease
    }

    /// 空结果时的提示语。
    fn hint(self) -> &'static str {
        match self {
            SearchSource::Qishui => "输入歌名或歌手，从汽水音乐搜索在线歌曲",
            SearchSource::Bilibili => "输入歌名或 UP 主，从 B 站取音频播放",
            _ => "输入歌名、歌手或专辑，联网搜索在线歌曲",
        }
    }
}

fn source_label(source: &str) -> &'static str {
    match source {
        "netease" => "网易云音乐",
        "qishui" => "汽水音乐",
        "bilibili" => "B 站",
        _ => "在线",
    }
}

/// 在线歌曲统一走 `pending_cloud_key` + 后台解析。
fn is_online_source(source: &str) -> bool {
    matches!(source, "netease" | "qishui" | "bilibili")
}

/// 网易云后台任务回传结果，避免在非 UI 线程借用 App。
enum CloudEvent {
    Search {
        source: SearchSource,
        result: Result<Vec<Song>, String>,
    },
    SemanticSearch {
        query: String,
        request_id: u64,
        result: Result<Vec<String>, String>,
    },
    Toplists(Result<Vec<crate::netease::CloudPlaylist>, String>),
    Playlist(Result<Vec<Song>, String>),
    Resolved {
        key: String,
        result: Result<ResolvedCloud, String>,
    },
    // --- 登录相关 ---
    QrRequested {
        key: String,
        content: String,
    },
    QrPolled {
        status: crate::netease::QrStatus,
    },
    QrError(String),
    UserInfo {
        id: String,
        nickname: String,
    },
    AccountData {
        user_id: String,
        playlists: Result<Vec<crate::netease::CloudPlaylist>, String>,
        history: Result<Vec<crate::netease::CloudTrack>, String>,
        liked: Result<Vec<crate::netease::CloudTrack>, String>,
    },
    // --- 个性化推荐 ---
    DailyRecommend(Result<Vec<crate::netease::CloudTrack>, String>),
    PersonalFm(Result<Vec<crate::netease::CloudTrack>, String>),
    PlayReported(Result<(), String>),
    // --- 搜索增强 ---
    HotSearch(Result<Vec<String>, String>),
    SearchSuggest {
        query: String,
        result: Result<Vec<String>, String>,
    },
    CloudPlaylistsOnline(Result<Vec<crate::netease::CloudPlaylist>, String>),
    CloudMvs(Result<Vec<crate::netease::MvInfo>, String>),
    // --- 下载 ---
    DownloadResult {
        key: String,
        result: Result<String, String>,
    },
    /// B 站视频页：完整 mp4 准备好了，可以直接播
    VideoReady {
        key: String,
        result: Result<crate::bilibili::VideoFile, String>,
    },
    VideoLyrics {
        key: String,
        result: Result<String, String>,
    },
    /// 整段视频已经落到本地缓存，可以切成本地文件解码
    VideoCached {
        key: String,
        path: std::path::PathBuf,
    },
}

struct ResolvedCloud {
    audio: String,
    lyric: String,
    cover: Option<String>,
    /// 逐字时间戳（来自 YRC/TTML）。空表示行级歌词。
    ttml_words: Vec<WordSpan>,
    /// 是否使用逐字格式。
    ttml: bool,
}

fn cloud_song(track: crate::netease::CloudTrack) -> Song {
    Song {
        path: format!("netease://{}", track.id),
        title: track.name,
        artist: if track.artist.trim().is_empty() {
            "未知歌手".to_string()
        } else {
            track.artist
        },
        album: track.album,
        duration: track.duration,
        cover: None,
        lyric: String::new(),
        added_at: 0,
        source: "netease".to_string(),
        remote_id: track.id.to_string(),
        remote_pic: track.pic,
        local: None,
    }
}

fn qishui_song(track: crate::qishui::Track) -> Song {
    Song {
        path: format!("qishui://{}", track.id),
        title: track.name,
        artist: if track.artist.trim().is_empty() {
            "汽水音乐".to_string()
        } else {
            track.artist
        },
        album: "汽水音乐".to_string(),
        duration: track.duration,
        cover: None,
        lyric: String::new(),
        added_at: 0,
        source: "qishui".to_string(),
        remote_id: track.id,
        remote_pic: track.pic,
        local: None,
    }
}

fn bili_song(video: crate::bilibili::Video) -> Song {
    Song {
        path: format!("bilibili://{}", video.bvid),
        title: video.title,
        artist: if video.author.trim().is_empty() {
            "B站".to_string()
        } else {
            video.author
        },
        album: "B站".to_string(),
        duration: video.duration,
        cover: None,
        lyric: String::new(),
        added_at: 0,
        source: "bilibili".to_string(),
        remote_id: video.bvid,
        remote_pic: video.pic,
        local: None,
    }
}

#[derive(Clone)]
struct Recommendation {
    title: String,
    subtitle: String,
    songs: Vec<String>,
}

struct Palette {
    bg: Rgba,
    panel: Rgba,
    panel_strong: Rgba,
    card: Rgba,
    border: Rgba,
    text: Rgba,
    muted: Rgba,
    soft: Rgba,
    accent: Rgba,
    accent_dim: Rgba,
    like: Rgba,
}

/// 与高性能版保持同一套暖金暗色气质，只换实现方式。
fn palette(index: usize) -> Palette {
    let (accent, accent_dim) = match index {
        1 => (rgb(0x62E6C4), rgba(0x62E6C420)),
        2 => (rgb(0x8B9CFF), rgba(0x8B9CFF20)),
        3 => (rgb(0xFF9BB0), rgba(0xFF9BB020)),
        4 => (rgb(0x7FB4FF), rgba(0x7FB4FF20)),
        _ => (rgb(0xFFCF8B), rgba(0xFFCF8B20)),
    };
    Palette {
        bg: rgb(0x0A0B10),
        panel: rgba(0x101016E6),
        panel_strong: rgba(0x0C0D13F0),
        card: rgba(0xFFFFFF0A),
        border: rgba(0xFFDCAA21),
        text: rgba(0xF6EFE4F2),
        muted: rgba(0xF6EFE485),
        soft: rgba(0xF6EFE457),
        accent,
        accent_dim,
        like: rgb(0xFF7A93),
    }
}

/// 歌词高亮用的线性混色：t=0 取 from，t=1 取 to。
fn mix_color(from: Rgba, to: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    Rgba {
        r: from.r + (to.r - from.r) * t,
        g: from.g + (to.g - from.g) * t,
        b: from.b + (to.b - from.b) * t,
        a: from.a + (to.a - from.a) * t,
    }
}

/// 平滑插值，两端导数为 0，高亮推进时才不会有生硬的起停。
fn smoothstep01(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

fn has_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

/// 把一行歌词切成可以逐块点亮的片段，并按字宽比例分配时间。
///
/// - 中日韩字符逐字切，方便做「逐字擦亮」；
/// - 英文按单词切，保证 `flex_wrap` 换行只发生在词与词之间；
/// - 空白单独成块，标点粘在前一个块上，避免行首出现孤零零的逗号。
fn lyric_tokens(text: &str, start: f64, duration: f64) -> Vec<(String, f64, f64)> {
    let mut parts: Vec<String> = Vec::new();
    for ch in text.chars() {
        if ch.is_whitespace() {
            parts.push(ch.to_string());
            continue;
        }
        if has_cjk(ch) {
            parts.push(ch.to_string());
        } else if ch.is_ascii_alphanumeric() {
            match parts.last_mut() {
                Some(last)
                    if last
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_ascii_alphanumeric()) =>
                {
                    last.push(ch)
                }
                _ => parts.push(ch.to_string()),
            }
        } else {
            match parts.last_mut() {
                Some(last) => last.push(ch),
                None => parts.push(ch.to_string()),
            }
        }
    }

    let total: f64 = parts
        .iter()
        .map(|part| part.chars().count().max(1) as f64)
        .sum::<f64>()
        .max(1.0);
    let mut acc = 0.0;
    parts
        .into_iter()
        .map(|part| {
            let weight = part.chars().count().max(1) as f64;
            let from = start + duration * (acc / total);
            acc += weight;
            let to = start + duration * (acc / total);
            (part, from, to)
        })
        .collect()
}

/// 统一的线性图标，尺寸与颜色都走设计令牌。
fn glyph(name: IconName, size: f32, color: Rgba) -> AnyElement {
    Icon::default()
        .path(name.path())
        .size(px(size))
        .text_color(color)
        .into_any_element()
}

const RATES: [(&str, f32); 7] = [
    ("x0.5", 0.5),
    ("x0.75", 0.75),
    ("x1", 1.0),
    ("x1.25", 1.25),
    ("x1.5", 1.5),
    ("x1.75", 1.75),
    ("x2", 2.0),
];
const QUALITIES: [&str; 5] = ["标准", "高清", "超清", "杜比", "超清人声"];
const ACCENTS: [(u32, &str); 5] = [
    (0xFFCF8B, "琥珀"),
    (0x62E6C4, "薄荷"),
    (0x8B9CFF, "靛蓝"),
    (0xFF9BB0, "樱粉"),
    (0x7FB4FF, "湖蓝"),
];

pub struct AppView {
    page: Page,
    data: AppData,
    audio: AudioEngine,
    current_key: Option<String>,
    queue: Vec<String>,
    queue_index: usize,
    position: f64,
    duration: f64,
    playing: bool,
    paused: bool,
    finish_seen: u64,
    lyrics: Lyrics,
    /// 全局逐字时间戳（按时间排序），来自 YRC/TTML。空表示无逐字数据。
    lyric_words: Vec<WordSpan>,
    /// 是否使用逐字格式（YRC/TTML）渲染。
    lyric_ttml: bool,
    status: String,
    search_query: String,
    local_query: String,
    local_sort: usize,
    selected_playlist: Option<String>,
    search_input: Entity<InputState>,
    local_input: Entity<InputState>,
    playlist_input: Entity<InputState>,
    progress_slider: Entity<SliderState>,
    volume_slider: Entity<SliderState>,
    eq_sliders: Vec<Entity<SliderState>>,
    scrubbing: bool,
    scrub_position: f64,
    sidebar_open: bool,
    carousel: usize,
    home_rec_offset: usize,
    search_source: SearchSource,
    search_tab: usize,
    discover_tab: usize,
    settings_tab: usize,
    batch_mode: bool,
    lyric_font: f32,
    rate_index: usize,
    quality: usize,
    last_volume: f32,
    play_mode: PlayMode,
    shuffle_seed: u64,
    lyric_menu: bool,
    cloud_tx: mpsc::Sender<CloudEvent>,
    cloud_rx: mpsc::Receiver<CloudEvent>,
    cloud_songs: Vec<Song>,
    semantic_results: Vec<String>,
    semantic_loading: bool,
    semantic_submitted: bool,
    semantic_request_id: u64,
    /// 在线搜索的失败原因，供搜索页空态展示。
    search_error: Option<String>,
    cloud_playlists: Vec<crate::netease::CloudPlaylist>,
    cloud_hot: Vec<String>,
    cloud_suggest: Vec<String>,
    cloud_mvs: Vec<crate::netease::MvInfo>,
    cloud_search_kind: usize,
    cloud_loading: usize,
    cloud_open: Option<(String, String)>,
    pending_cloud_key: Option<String>,
    // --- 网易云登录状态 ---
    ne_qr_key: Option<String>,
    ne_qr_matrix: Vec<Vec<bool>>,
    ne_qr_status: String,
    ne_login_open: bool,
    ne_qr_polling: bool,
    ne_daily_tracks: Vec<Song>,
    ne_fm_tracks: Vec<Song>,
    ne_user_playlists: Vec<crate::netease::CloudPlaylist>,
    ne_play_history: Vec<Song>,
    ne_liked_tracks: Vec<Song>,
    ne_account_syncing: bool,
    ne_account_synced: bool,
    ne_account_error: String,
    media_key: Option<String>,
    media_playing: bool,
    /// 播放页歌词列表的滚动句柄
    lyric_scroll: ScrollHandle,
    wall_scroll: ScrollHandle,
    wall_film_scroll: ScrollHandle,
    wall_auto_scroll_selection: Option<(String, u8)>,
    wall_style_generation: u64,
    last_active_line: Option<usize>,
    /// 每次发起居中都会自增，异步动画靠它判断自己是否已经过期
    lyric_scroll_generation: u64,
    eq_open: bool,
    quality_menu: bool,
    queue_open: bool,
    // --- 外观：背景图参数滑条 ---
    bg_blur_slider: Entity<SliderState>,
    bg_mask_slider: Entity<SliderState>,
    bg_gray_slider: Entity<SliderState>,
    /// 后台生成背景图的任务
    bg_task: Option<mpsc::Receiver<Option<String>>>,
    mosaic_bg_task: Option<mpsc::Receiver<Option<String>>>,
    mosaic_bg_source: String,
    mosaic_bg_image: String,
    /// 上次写盘时的播放进度，避免 200ms 一次频繁保存
    saved_position: f64,
    // --- 全局热键 ---
    hotkeys: Option<crate::hotkeys::Hotkeys>,
    /// 正在录制新组合的动作 id
    recording_hotkey: Option<String>,
    /// 由热键等方式改动的音量，需要在下一次 render 时同步到滑条
    pending_volume_sync: Option<f32>,
    // --- B 站视频页 ---
    video: Option<crate::video::VideoSession>,
    video_title: String,
    video_author: String,
    video_loading: bool,
    video_error: String,
    /// 当前正在显示的那一帧。换帧时必须先把它从 sprite atlas 里摘掉，
    /// 否则每帧 3.5MB 的纹理只增不减（gpui 不会自动回收）。
    video_shown: Option<std::sync::Arc<RenderImage>>,
    /// 视频源留一份，画面卡死时可以据此重开一路解码器（声音不用重来）。
    video_source: Option<crate::video::VideoSource>,
    /// 最近一次换帧的时刻和当时的播放位置：用来判断画面是不是卡住了。
    video_frame_at: Instant,
    video_frame_pos: f64,
    /// 自动重接画面的次数，连续接不上就别再折腾了。
    video_restarts: u32,
    /// 两次重接之间的冷却，防止抖动式重开
    video_restart_guard: Option<Instant>,
    /// 正在重接画面（只在画面上闪一条临时提示，接上新帧就消失）
    video_recovering: bool,
    /// 显示时钟的锚点：播放位置 + 观察时刻，用来在两次位置更新之间外推
    video_clock_base: f64,
    video_clock_at: Instant,
    /// 上次重绘时进度文字对应的整秒，用来避免为了走秒而每帧重建界面
    video_second: i64,
    /// 视频页调试信息（F9 开关）：预读水位、领先秒数
    video_stats: bool,
    /// 当前画面实际拿到的清晰度（qn 码），B 站可能降级，所以和设置分开存
    video_quality_actual: u32,
    /// 清晰度菜单是否展开
    video_quality_open: bool,
    video_scrubbing: bool,
    video_scrub: f64,
    video_volume_dragging: bool,
    video_fullscreen: bool,
    video_muted: bool,
    video_pumping: bool,
    /// 从底部进度条的视频图标回到视频页：只挂画面，不重开音频
    video_resume: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let data = AppData::load();
        let volume = data.settings.volume;
        let rate_index = data.settings.rate_index.min(RATES.len() - 1);
        let play_mode = PlayMode::from_u8(data.settings.play_mode);
        let shuffle_seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        let audio = AudioEngine::new(volume);
        audio.set_speed(RATES[rate_index].1);
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索歌曲 / 歌手 / 歌单…"));
        let local_input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索歌名 / 歌手"));
        let playlist_input = cx.new(|cx| InputState::new(window, cx).placeholder("新歌单名称"));
        let progress_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(0.1)
                .default_value(0.0)
        });
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(volume * 100.0)
        });
        // EQ sliders (10 bands, -12..+12 dB)
        let eq_initial = eq_from_vec(&data.settings.eq);
        let eq_sliders: Vec<Entity<SliderState>> = (0..10)
            .map(|i| {
                cx.new(move |_| {
                    SliderState::new()
                        .min(-12.0)
                        .max(12.0)
                        .step(0.1)
                        .default_value(eq_initial[i])
                })
            })
            .collect();
        let mut subscriptions = Vec::new();
        // 背景图：模糊 / 遮罩 / 灰度
        let bg_blur_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(data.settings.bg_blur * 100.0)
        });
        let bg_mask_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(data.settings.bg_mask * 100.0)
        });
        let bg_gray_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(data.settings.bg_gray * 100.0)
        });
        // 遮罩 / 灰度只影响合成参数，拖动即时重绘；模糊需要重新生成图片，松手时处理。
        for (slider, kind) in [
            (bg_mask_slider.clone(), 1u8),
            (bg_gray_slider.clone(), 2u8),
            (bg_blur_slider.clone(), 0u8),
        ] {
            subscriptions.push(cx.subscribe(&slider, move |this, _, event, cx| match event {
                SliderEvent::Change(value) => {
                    let ratio = (value.end() / 100.0).clamp(0.0, 1.0);
                    match kind {
                        0 => this.data.settings.bg_blur = ratio,
                        1 => this.data.settings.bg_mask = ratio,
                        _ => this.data.settings.bg_gray = ratio,
                    }
                    cx.notify();
                }
                SliderEvent::Release(_) => {
                    if kind == 0 {
                        this.refresh_background(cx);
                    }
                    this.data.save();
                    cx.notify();
                }
            }));
        }
        subscriptions.push(
            cx.subscribe_in(
                &search_input,
                window,
                |this, state, event, window, cx| match event {
                    InputEvent::Change => {
                        let query = state.read(cx).value().to_string();
                        let query_changed = this.search_query != query;
                        this.search_query = query;
                        if query_changed && this.search_source == SearchSource::Semantic {
                            this.semantic_request_id =
                                this.semantic_request_id.wrapping_add(1);
                            this.semantic_loading = false;
                            this.semantic_submitted = false;
                            this.semantic_results.clear();
                            this.search_error = None;
                        }
                        // 网易云模式 + query 非空 → 触发防抖 suggest
                        if this.search_source.is_netease() && !this.search_query.trim().is_empty() {
                            let q = this.search_query.clone();
                            this.spawn_search_suggest(q);
                        } else {
                            this.cloud_suggest.clear();
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        let query = this.search_query.trim().to_string();
                        if !query.is_empty() {
                            // 回车与「搜索」按钮同一条路径
                            this.apply_search(query, window, cx);
                        }
                    }
                    _ => {}
                },
            ),
        );
        subscriptions.push(
            cx.subscribe_in(&local_input, window, |this, state, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.local_query = state.read(cx).value().to_string();
                    cx.notify();
                }
            }),
        );
        subscriptions.push(cx.subscribe(&volume_slider, |this, _, event, cx| {
            if let SliderEvent::Change(value) = event {
                this.set_volume(value.start(), cx);
            }
        }));
        // EQ slider subscriptions
        let eq_subs: Vec<_> = eq_sliders
            .iter()
            .map(|slider| {
                let s = slider.clone();
                cx.subscribe(&s, move |this, _, event, cx| {
                    if let SliderEvent::Change(_) = event {
                        this.apply_eq_from_sliders(cx);
                    }
                })
            })
            .collect();
        subscriptions.extend(eq_subs);
        subscriptions.push(
            cx.subscribe(&progress_slider, |this, _, event, cx| match event {
                SliderEvent::Change(value) => {
                    this.scrubbing = true;
                    this.scrub_position = (value.start() as f64 / 100.0) * this.duration;
                    cx.notify();
                }
                SliderEvent::Release(value) => {
                    this.scrubbing = false;
                    let target = (value.start() as f64 / 100.0) * this.duration;
                    this.position = target;
                    this.audio.seek(target);
                    cx.notify();
                }
            }),
        );
        let (cloud_tx, cloud_rx) = mpsc::channel();
        let lyric_font = data.settings.lyric_font.clamp(LYRIC_FONT_MIN, LYRIC_FONT_MAX);
        let mut view = Self {
            page: Page::Home,
            data,
            audio,
            current_key: None,
            queue: Vec::new(),
            queue_index: 0,
            position: 0.0,
            duration: 0.0,
            playing: false,
            paused: false,
            finish_seen: 0,
            lyrics: Lyrics::default(),
            lyric_words: Vec::new(),
            lyric_ttml: false,
            status: String::new(),
            search_query: String::new(),
            local_query: String::new(),
            local_sort: 0,
            selected_playlist: None,
            search_input,
            local_input,
            playlist_input,
            progress_slider,
            volume_slider,
            eq_sliders,
            scrubbing: false,
            scrub_position: 0.0,
            sidebar_open: true,
            carousel: 0,
            home_rec_offset: 0,
            search_source: SearchSource::Local,
            search_tab: 0,
            discover_tab: 0,
            settings_tab: 0,
            batch_mode: false,
            lyric_font,
            rate_index,
            quality: 0,
            last_volume: volume,
            play_mode,
            shuffle_seed,
            lyric_menu: false,
            cloud_tx,
            cloud_rx,
            cloud_songs: Vec::new(),
            semantic_results: Vec::new(),
            semantic_loading: false,
            semantic_submitted: false,
            semantic_request_id: 0,
            search_error: None,
            cloud_playlists: Vec::new(),
            cloud_hot: Vec::new(),
            cloud_suggest: Vec::new(),
            cloud_mvs: Vec::new(),
            cloud_search_kind: 0,
            cloud_loading: 0,
            cloud_open: None,
            pending_cloud_key: None,
            ne_qr_key: None,
            ne_qr_matrix: Vec::new(),
            ne_qr_status: String::new(),
            ne_login_open: false,
            ne_qr_polling: false,
            ne_daily_tracks: Vec::new(),
            ne_fm_tracks: Vec::new(),
            ne_user_playlists: Vec::new(),
            ne_play_history: Vec::new(),
            ne_liked_tracks: Vec::new(),
            ne_account_syncing: false,
            ne_account_synced: false,
            ne_account_error: String::new(),
            media_key: None,
            media_playing: false,
            lyric_scroll: ScrollHandle::new(),
            wall_scroll: ScrollHandle::new(),
            wall_film_scroll: ScrollHandle::new(),
            wall_auto_scroll_selection: None,
            wall_style_generation: 0,
            last_active_line: None,
            lyric_scroll_generation: 0,
            eq_open: false,
            quality_menu: false,
            queue_open: false,
            bg_blur_slider,
            bg_mask_slider,
            bg_gray_slider,
            bg_task: None,
            mosaic_bg_task: None,
            mosaic_bg_source: String::new(),
            mosaic_bg_image: String::new(),
            saved_position: 0.0,
            hotkeys: None,
            recording_hotkey: None,
            pending_volume_sync: None,
            video: None,
            video_title: String::new(),
            video_author: String::new(),
            video_loading: false,
            video_error: String::new(),
            video_shown: None,
            video_source: None,
            video_frame_at: Instant::now(),
            video_frame_pos: 0.0,
            video_restarts: 0,
            video_restart_guard: None,
            video_recovering: false,
            video_clock_base: 0.0,
            video_clock_at: Instant::now(),
            video_second: -1,
            video_stats: false,
            video_quality_actual: 64,
            video_quality_open: false,
            video_scrubbing: false,
            video_scrub: 0.0,
            video_volume_dragging: false,
            video_fullscreen: false,
            video_muted: false,
            video_pumping: false,
            video_resume: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        if view.data.playlists.is_empty() {
            view.data.create_playlist("我的歌单");
            view.data.save();
        }
        view.selected_playlist = view
            .data
            .playlists
            .first()
            .map(|playlist| playlist.id.clone());
        view.audio.set_eq(eq_initial);
        view.audio.set_fade(view.data.settings.fade);
        crate::float_lyric::set_visible(view.data.settings.float_lyric);
        crate::float_lyric::set_locked(view.data.settings.float_locked);
        crate::float_lyric::set_font(view.data.settings.float_font);
        view.start_ticker(window, cx);
        view.start_lyric_pulse(window, cx);
        view.apply_hotkeys(cx);
        if !view.data.settings.ne_cookie.trim().is_empty() {
            let cookie = view.data.settings.ne_cookie.clone();
            let tx = view.cloud_tx.clone();
            std::thread::spawn(move || {
                let event = match crate::netease::user_info(&cookie) {
                    Ok((id, nickname)) => CloudEvent::UserInfo { id, nickname },
                    Err(error) => CloudEvent::QrError(error),
                };
                let _ = tx.send(event);
            });
        }
        view
    }

    fn start_ticker(&self, window: &Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            if this
                .update_in(cx, |this, _window, cx| this.on_tick(cx))
                .is_err()
            {
                break;
            }
        })
        .detach();
    }

    fn on_tick(&mut self, cx: &mut Context<Self>) {
        if crate::tray::take_exit_requested() {
            self.data.save();
            crate::tray::shutdown();
            cx.quit();
            return;
        }
        let mut changed = self.drain_cloud_events(cx);
        changed |= self.drain_media_events(cx);
        // 背景图生成结果
        if let Some(rx) = self.bg_task.take() {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.data.settings.bg_image = path;
                    self.data.save();
                    self.status = "背景图已更新".to_string();
                    changed = true;
                }
                Ok(None) => {
                    self.status = "背景图生成失败，请换一张图片".to_string();
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.bg_task = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.status = "背景图生成失败".to_string();
                    changed = true;
                }
            }
        }
        if let Some(rx) = self.mosaic_bg_task.take() {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.mosaic_bg_image = path;
                    changed = true;
                }
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.mosaic_bg_image.clear();
                    self.status = "封面墙背景模糊生成失败，使用原背景".to_string();
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.mosaic_bg_task = Some(rx);
                }
            }
        }
        let snapshot = self.audio.snapshot();
        let live_position = snapshot.live_position();
        if !snapshot.path.is_empty() {
            if (live_position - self.position).abs() > 0.001 {
                self.position = live_position;
                changed = true;
            }
            if snapshot.duration > 0.0 && (snapshot.duration - self.duration).abs() > 0.001 {
                self.duration = snapshot.duration;
                changed = true;
            }
            if self.playing != snapshot.playing {
                self.playing = snapshot.playing;
                changed = true;
            }
            if self.paused != snapshot.paused {
                self.paused = snapshot.paused;
                changed = true;
            }
            if snapshot.finished && snapshot.generation != self.finish_seen {
                self.finish_seen = snapshot.generation;
                self.on_finish(cx);
                changed = true;
            }
        }
        if !snapshot.error.is_empty() && snapshot.error != self.status {
            self.status = snapshot.error;
            changed = true;
        }
        // 记记忆播放：播放中每 5 秒落一次盘，暂停时立即保存
        if let Some(key) = self.current_key.clone() {
            let should_save = if self.playing && !self.paused {
                (self.position - self.saved_position).abs() >= 5.0
            } else {
                self.saved_position > 0.0
            };
            if should_save {
                self.data.remember_position(&key, self.position, self.duration);
                self.saved_position = if self.playing { self.position } else { 0.0 };
                self.data.save();
            }
        }
        // 全局热键：把这一轮累积的动作依次执行
        let mut actions = Vec::new();
        if let Some(hotkeys) = self.hotkeys.as_ref() {
            while let Some(action) = hotkeys.try_recv() {
                actions.push(action);
            }
        }
        for action in actions {
            self.dispatch_hotkey(action, cx);
            changed = true;
        }
        // 同步到 Windows 系统媒体控制中心。
        if self.current_key != self.media_key || self.playing != self.media_playing {
            self.media_key = self.current_key.clone();
            self.media_playing = self.playing;
            let info = self.current_song().map(|song| {
                (
                    song.title.clone(),
                    song.artist.clone(),
                    song.album.clone(),
                    song.cover.clone(),
                )
            });
            if let Some((title, artist, album, cover)) = info {
                crate::media::update(
                    &title,
                    &artist,
                    &album,
                    cover.as_deref(),
                    self.duration,
                    self.playing,
                );
            }
        }
        // 歌词页自动滚动：活跃行变化时滚动到对应条目。
        if self.page == Page::Player
            && self.lyrics.synced
            && self.data.settings.lyric_auto_scroll
        {
            if let Some(active) = self.lyrics.index_at(self.lyric_clock()) {
                if self.last_active_line != Some(active) {
                    if self.center_lyric_line(active, cx) {
                        self.last_active_line = Some(active);
                    } else {
                        self.last_active_line = None;
                    }
                }
            }
        } else {
            self.last_active_line = None;
            self.cancel_lyric_scroll_animation();
        }
        self.sync_float_lyric();
        if changed {
            cx.notify();
        }
    }

    fn set_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.last_active_line = None;
            self.cancel_lyric_scroll_animation();
            if page != Page::Wall {
                self.wall_auto_scroll_selection = None;
            }
        }
        // 离开视频页就关掉解码线程，画面不再占用内存
        if page != Page::BiliVideo && self.page == Page::BiliVideo {
            self.video = None;
            self.video_pumping = false;
            self.video_scrubbing = false;
            self.video_volume_dragging = false;
        }
        self.page = page;
        // 切页时收起浮层，免得面板留在别的页面上又找不到原来的按钮
        self.queue_open = false;
        self.status.clear();
        if page == Page::Search && self.search_source.is_netease() {
            self.load_hot_search(cx);
        }
        cx.notify();
    }

    fn set_volume(&mut self, value: f32, cx: &mut Context<Self>) {
        let volume = (value / 100.0).clamp(0.0, 1.0);
        self.data.settings.volume = volume;
        self.audio.set_volume(volume);
        self.data.save();
        cx.notify();
    }

    fn apply_eq_from_sliders(&mut self, cx: &mut Context<Self>) {
        let mut gains = [0.0f32; 10];
        for (i, slider) in self.eq_sliders.iter().enumerate() {
            gains[i] = slider.read(cx).value().end().clamp(-12.0, 12.0);
        }
        self.audio.set_eq(gains);
        self.data.settings.eq = gains.to_vec();
        self.data.save();
        cx.notify();
    }

    fn apply_eq_preset(&mut self, preset: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.audio.apply_eq_preset(preset);
        let gains = self.audio.eq();
        let window_ptr = window as *mut Window;
        for (i, slider) in self.eq_sliders.iter().enumerate() {
            let target = gains[i];
            slider.update(cx, move |state, cx| unsafe {
                state.set_value(target, &mut *window_ptr, cx);
            });
        }
        self.data.settings.eq = gains.to_vec();
        self.data.save();
        cx.notify();
    }

    fn reset_eq(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.audio.reset_eq();
        let window_ptr = window as *mut Window;
        for slider in self.eq_sliders.iter() {
            slider.update(cx, move |state, cx| unsafe {
                state.set_value(0.0f32, &mut *window_ptr, cx);
            });
        }
        self.data.settings.eq = vec![0.0; 10];
        self.data.save();
        cx.notify();
    }

    fn set_accent(&mut self, index: usize, cx: &mut Context<Self>) {
        self.data.settings.accent = index;
        self.data.save();
        cx.notify();
    }

    /// 重新生成背景缓存图（模糊 / 灰度走 CPU 预处理，放在后台线程）。
    fn refresh_background(&mut self, cx: &mut Context<Self>) {
        let source = self.data.settings.bg_source.clone();
        if source.is_empty() {
            return;
        }
        let blur = self.data.settings.bg_blur;
        let gray = self.data.settings.bg_gray;
        let (tx, rx) = mpsc::channel();
        self.bg_task = Some(rx);
        self.status = "正在生成背景图…".to_string();
        std::thread::spawn(move || {
            let path = crate::data::prepare_background(std::path::Path::new(&source), blur, gray)
                .map(|path| path.to_string_lossy().to_string());
            let _ = tx.send(path);
        });
        cx.notify();
    }

    fn mosaic_wall_background(&mut self) -> Option<String> {
        let source = if !self.data.settings.wall_bg.is_empty() {
            Some(self.data.settings.wall_bg.clone())
        } else if !self.data.settings.bg_source.is_empty() {
            Some(self.data.settings.bg_source.clone())
        } else {
            self.current_song()
                .and_then(|song| song.cover.clone())
                .or_else(|| {
                    self.data
                        .recent_songs(1000)
                        .into_iter()
                        .find_map(|song| song.cover.clone())
                })
                .or_else(|| self.data.songs.iter().find_map(|song| song.cover.clone()))
        }?;

        if self.mosaic_bg_source == source {
            return if self.mosaic_bg_image.is_empty() {
                None
            } else {
                Some(self.mosaic_bg_image.clone())
            };
        }

        self.mosaic_bg_source = source.clone();
        self.mosaic_bg_image.clear();
        let (tx, rx) = mpsc::channel();
        self.mosaic_bg_task = Some(rx);
        std::thread::spawn(move || {
            let path = crate::data::prepare_background(std::path::Path::new(&source), 0.78, 0.0)
                .map(|path| path.to_string_lossy().into_owned());
            let _ = tx.send(path);
        });
        None
    }

    fn pick_background(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(file) = rfd::AsyncFileDialog::new()
                .add_filter("图片", &["png", "jpg", "jpeg", "webp", "bmp"])
                .pick_file()
                .await
            else {
                return;
            };
            let source = file.path().to_string_lossy().to_string();
            if this
                .update(cx, |this, cx| {
                    this.data.settings.bg_source = source;
                    this.data.save();
                    this.refresh_background(cx);
                })
                .is_err()
            {
                return;
            }
        })
        .detach();
    }

    fn clear_background(&mut self, cx: &mut Context<Self>) {
        self.data.settings.bg_source.clear();
        self.data.settings.bg_image.clear();
        self.data.save();
        self.status = "已恢复默认背景".to_string();
        cx.notify();
    }

    fn pick_wall_background(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(file) = rfd::AsyncFileDialog::new()
                .add_filter("图片", &["png", "jpg", "jpeg", "webp", "bmp"])
                .pick_file()
                .await
            else {
                return;
            };
            let path = file.path().to_string_lossy().to_string();
            if this
                .update(cx, |this, cx| {
                    this.data.settings.wall_bg = path;
                    this.data.save();
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        })
        .detach();
    }

    fn clear_wall_background(&mut self, cx: &mut Context<Self>) {
        self.data.settings.wall_bg.clear();
        self.data.save();
        cx.notify();
    }

    fn set_wall_style(&mut self, style: u8, cx: &mut Context<Self>) {
        let style = style.min(2);
        if self.data.settings.wall_style != style {
            self.wall_style_generation = self.wall_style_generation.wrapping_add(1);
        }
        self.data.settings.wall_style = style;
        self.data.save();
        let label = match self.data.settings.wall_style {
            1 => "海报墙",
            2 => "胶片墙",
            _ => "马赛克封面墙",
        };
        self.status = format!("音乐墙样式：{label}");
        cx.notify();
    }

    fn set_resume_play(&mut self, on: bool, cx: &mut Context<Self>) {
        self.data.settings.resume_play = on;
        if !on {
            self.data.progress.clear();
        }
        self.data.save();
        cx.notify();
    }

    fn set_fade(&mut self, on: bool, cx: &mut Context<Self>) {
        self.data.settings.fade = on;
        self.audio.set_fade(on);
        self.data.save();
        cx.notify();
    }

    // ---------- 全局热键 ----------

    fn hotkey_bindings(&self) -> BTreeMap<String, String> {
        if self.data.settings.hotkeys.is_empty() {
            crate::hotkeys::default_bindings()
        } else {
            self.data.settings.hotkeys.clone()
        }
    }

    fn apply_hotkeys(&mut self, cx: &mut Context<Self>) {
        let bindings = self.hotkey_bindings();
        let hotkeys = crate::hotkeys::Hotkeys::start(&bindings);
        let failed = crate::hotkeys::ACTIONS.len().saturating_sub(hotkeys.registered);
        self.hotkeys = Some(hotkeys);
        if failed > 0 {
            self.status = format!("{failed} 个全局热键被系统占用，可在设置里改绑");
        }
        cx.notify();
    }

    fn reset_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.data.settings.hotkeys = crate::hotkeys::default_bindings();
        self.data.save();
        self.apply_hotkeys(cx);
        self.status = "已恢复默认全局热键".to_string();
    }

    fn record_hotkey(&mut self, action: &str, cx: &mut Context<Self>) {
        self.recording_hotkey = Some(action.to_string());
        self.status = "请按下新的快捷键组合，Esc 取消".to_string();
        cx.notify();
    }

    /// 由按键事件拼出组合串并写回设置。
    fn capture_hotkey(&mut self, combo: String, cx: &mut Context<Self>) {
        let Some(action) = self.recording_hotkey.take() else {
            return;
        };
        if combo.is_empty() {
            self.status = "已取消改键".to_string();
            cx.notify();
            return;
        }
        if crate::hotkeys::parse_combo(&combo).is_none() {
            self.status = format!("不支持的组合：{combo}");
            cx.notify();
            return;
        }
        let mut bindings = self.hotkey_bindings();
        bindings.insert(action, combo.clone());
        self.data.settings.hotkeys = bindings;
        self.data.save();
        self.apply_hotkeys(cx);
        self.status = format!("已绑定 {combo}");
        cx.notify();
    }

    fn dispatch_hotkey(&mut self, action: String, cx: &mut Context<Self>) {
        match action.as_str() {
            "play_pause" => self.toggle_play(cx),
            "prev" => self.advance(-1, cx),
            "next" => self.advance(1, cx),
            "vol_up" => {
                let target = (self.data.settings.volume + 0.05).min(1.0);
                self.pending_volume_sync = Some(target * 100.0);
                self.set_volume(target * 100.0, cx);
            }
            "vol_down" => {
                let target = (self.data.settings.volume - 0.05).max(0.0);
                self.pending_volume_sync = Some(target * 100.0);
                self.set_volume(target * 100.0, cx);
            }
            "mute" => {
                let target = if self.data.settings.volume > 0.001 {
                    self.last_volume = self.data.settings.volume;
                    0.0
                } else if self.last_volume > 0.001 {
                    self.last_volume
                } else {
                    0.72
                };
                self.pending_volume_sync = Some(target * 100.0);
                self.set_volume(target * 100.0, cx);
            }
            "seek_back" => self.seek_to((self.position - 5.0).max(0.0), cx),
            "seek_forward" => self.seek_to((self.position + 5.0).min(self.duration.max(0.0)), cx),
            "float_lyric" => {
                let on = !self.data.settings.float_lyric;
                self.set_float_lyric(on, cx);
            }
            _ => {}
        }
    }

    // ---------- 悬浮歌词 ----------

    fn set_float_lyric(&mut self, on: bool, cx: &mut Context<Self>) {
        self.data.settings.float_lyric = on;
        self.data.save();
        crate::float_lyric::set_visible(on);
        self.status = if on {
            "悬浮歌词已开启，可拖动位置；锁定后鼠标穿透".to_string()
        } else {
            "悬浮歌词已关闭".to_string()
        };
        cx.notify();
    }

    fn set_float_locked(&mut self, on: bool, cx: &mut Context<Self>) {
        self.data.settings.float_locked = on;
        self.data.save();
        crate::float_lyric::set_locked(on);
        cx.notify();
    }

    fn set_float_font(&mut self, font: f32, cx: &mut Context<Self>) {
        self.data.settings.float_font = font.clamp(16.0, 80.0);
        self.data.save();
        crate::float_lyric::set_font(self.data.settings.float_font);
        cx.notify();
    }

    /// 把当前歌词行同步到悬浮窗（内部自带去重）。
    fn sync_float_lyric(&self) {
        if !self.data.settings.float_lyric {
            return;
        }
        let active = self.lyrics.index_at(self.lyric_clock());
        let line = active
            .and_then(|index| self.lyrics.lines.get(index))
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let next = active
            .and_then(|index| self.lyrics.lines.get(index + 1))
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let song = self.current_key.as_deref().and_then(|key| self.data.song(key));
        let (title, artist, accent) = match song {
            Some(song) => (
                song.title.clone(),
                song.artist.clone(),
                palette(self.data.settings.accent).accent,
            ),
            None => (String::new(), String::new(), palette(self.data.settings.accent).accent),
        };
        crate::float_lyric::set_text(
            &title,
            &artist,
            &line,
            &next,
            self.playing,
            accent_argb(accent),
            self.data.settings.float_font,
        );
    }

    /// 导出外观 / 播放 / 歌词设置（不含登录态与曲库索引）。
    fn export_settings(&mut self, cx: &mut Context<Self>) {
        let mut settings = self.data.settings.clone();
        settings.ne_cookie.clear();
        settings.ne_user_id.clear();
        settings.ne_nickname.clear();
        settings.search_history.clear();
        settings.library_folder.clear();
        cx.spawn(async move |this, cx| {
            let Some(file) = rfd::AsyncFileDialog::new()
                .add_filter("JSON", &["json"])
                .set_file_name("mlplayer-settings.json")
                .save_file()
                .await
            else {
                return;
            };
            let path = file.path().to_path_buf();
            let result = serde_json::to_string_pretty(&settings)
                .map_err(|error| error.to_string())
                .and_then(|text| std::fs::write(&path, text).map_err(|error| error.to_string()));
            let status = match result {
                Ok(_) => format!("配置已导出：{}", path.display()),
                Err(error) => format!("导出失败：{error}"),
            };
            if this
                .update(cx, |this, cx| {
                    this.status = status;
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        })
        .detach();
    }

    fn import_settings(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(file) = rfd::AsyncFileDialog::new()
                .add_filter("JSON", &["json"])
                .pick_file()
                .await
            else {
                return;
            };
            let result = std::fs::read_to_string(file.path())
                .map_err(|error| error.to_string())
                .and_then(|text| {
                    serde_json::from_str::<crate::data::Settings>(&text)
                        .map_err(|error| error.to_string())
                });
            if this
                .update(cx, |this, cx| {
                    match result {
                        Ok(settings) => {
                            // 保留登录态、曲库目录与搜索历史，其余按导入文件覆盖
                            let cookie = std::mem::take(&mut this.data.settings.ne_cookie);
                            let user_id = std::mem::take(&mut this.data.settings.ne_user_id);
                            let nickname = std::mem::take(&mut this.data.settings.ne_nickname);
                            let library = std::mem::take(&mut this.data.settings.library_folder);
                            let history = std::mem::take(&mut this.data.settings.search_history);
                            this.data.settings = settings;
                            this.data.settings.ne_cookie = cookie;
                            this.data.settings.ne_user_id = user_id;
                            this.data.settings.ne_nickname = nickname;
                            this.data.settings.library_folder = library;
                            this.data.settings.search_history = history;
                            this.data.save();
                            this.lyric_font = this
                                .data
                                .settings
                                .lyric_font
                                .clamp(LYRIC_FONT_MIN, LYRIC_FONT_MAX);
                            this.audio.set_volume(this.data.settings.volume);
                            this.audio.set_fade(this.data.settings.fade);
                            this.status = "配置已导入".to_string();
                            this.refresh_background(cx);
                        }
                        Err(error) => this.status = format!("导入失败：{error}"),
                    }
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        })
        .detach();
    }

    fn cycle_play_mode(&mut self, cx: &mut Context<Self>) {
        self.play_mode = self.play_mode.next();
        self.data.settings.play_mode = self.play_mode.as_u8();
        self.data.save();
        self.status = format!("播放模式：{}", self.play_mode.label());
        cx.notify();
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    fn play_key(&mut self, key: String, queue: Vec<String>, cx: &mut Context<Self>) {
        // 切歌前记住当前进度，供记忆播放下次接续
        if let Some(previous) = self.current_key.clone() {
            let position = self.position;
            let duration = self.duration;
            self.data.remember_position(&previous, position, duration);
        }
        let Some(song) = self.song_by_key(&key).cloned() else {
            self.status = "找不到这首歌".to_string();
            cx.notify();
            return;
        };
        let queue = if queue.is_empty() || !queue.iter().any(|item| item == &key) {
            vec![key.clone()]
        } else {
            queue
        };
        let index = queue.iter().position(|item| item == &key).unwrap_or(0);
        self.queue = queue;
        self.queue_index = index;
        self.current_key = Some(key.clone());
        self.lyrics = Lyrics::parse(&song.lyric);
        self.last_active_line = None;
        self.cancel_lyric_scroll_animation();
        self.lyric_words.clear();
        self.lyric_ttml = false;
        self.position = 0.0;
        // 在线歌曲的时长来自搜索接口，先填上，避免解码器报不出总长时沿用上一首的时长
        if song.duration > 0.0 {
            self.duration = song.duration;
        }
        self.playing = true;
        self.paused = false;
        self.status.clear();
        self.finish_seen = self.audio.snapshot().generation;
        // 记忆播放：本地曲目从上次位置继续
        let start = if self.data.settings.resume_play {
            self.data.resume_position(&key)
        } else {
            0.0
        };
        if start > 0.0 {
            self.position = start;
            self.status = format!("从 {} 继续播放", crate::data::format_time(start));
        }
        if let Some(local) = song.local.clone() {
            self.pending_cloud_key = None;
            self.audio.play_from(PathBuf::from(local), start);
        } else if is_online_source(&song.source) {
            // 在线歌曲要先解析直链并缓存，交给后台线程，避免卡住 UI。
            self.pending_cloud_key = Some(key.clone());
            self.playing = false;
            self.paused = false;
            self.audio.stop();
            self.status = format!("正在加载{}音频…", source_label(&song.source));
            self.spawn_cloud_resolve(&song);
            cx.notify();
            return;
        } else {
            self.pending_cloud_key = None;
            self.audio.play_from(PathBuf::from(&song.path), start);
        }
        self.data.push_recent(&song);
        self.data.save();
        cx.notify();
    }

    fn song_by_key(&self, key: &str) -> Option<&Song> {
        self.data
            .song(key)
            .or_else(|| self.cloud_songs.iter().find(|song| song.path == key))
            .or_else(|| self.ne_play_history.iter().find(|song| song.path == key))
            .or_else(|| self.ne_liked_tracks.iter().find(|song| song.path == key))
            .or_else(|| {
                self.data
                    .recent
                    .iter()
                    .find_map(|row| (row.path == key).then_some(row.song.as_ref()).flatten())
            })
    }

    fn spawn_cloud_resolve(&self, song: &Song) {
        let tx = self.cloud_tx.clone();
        let key = song.path.clone();
        let id = song.remote_id.clone();
        let pic = song.remote_pic.clone();
        let source = song.source.clone();
        let ne_cookie = self.data.settings.ne_cookie.clone();
        std::thread::spawn(move || {
            let result = match source.as_str() {
                "qishui" => crate::qishui::resolve(&id, &pic).map(|resolved| ResolvedCloud {
                    audio: resolved.audio.to_string_lossy().into_owned(),
                    lyric: resolved.lyric,
                    cover: resolved.cover.map(|path| path.to_string_lossy().into_owned()),
                    ttml_words: Vec::new(),
                    ttml: false,
                }),
                "bilibili" => crate::bilibili::resolve(&id, &pic).map(|resolved| ResolvedCloud {
                    audio: resolved.audio.to_string_lossy().into_owned(),
                    // B 站没有歌词，留空让播放页显示「暂无歌词」
                    lyric: String::new(),
                    cover: resolved.cover.map(|path| path.to_string_lossy().into_owned()),
                    ttml_words: Vec::new(),
                    ttml: false,
                }),
                _ => {
                    // 网易云：同时拉完整歌词 JSON（含 YRC 逐字）
                    let lyric_payload = crate::netease::lyric_full(&id).ok();
                    crate::netease::resolve_with_cookie(&id, &pic, &ne_cookie).map(|resolved| {
                        // 有完整歌词 JSON 就用它来做 bundle 解析
                        let (ttml_words, ttml) = match &lyric_payload {
                            Some(resp) => {
                                let json_build = serde_json::json!({
                                    "lrc": { "lyric": &resp.lrc },
                                    "tlyric": { "lyric": &resp.tlyric },
                                    "yrc": &resp.yrc.as_ref().map(|s| serde_json::json!({ "lyric": s })).unwrap_or(serde_json::Value::Null),
                                    "romalrc": { "lyric": &resp.romalrc },
                                });
                                let json_str = serde_json::to_string(&json_build).unwrap_or_default();
                                let bundle = crate::lyrics::Lyrics::parse_netease_response(&json_str);
                                (bundle.words, bundle.ttml)
                            }
                            None => (Vec::new(), false),
                        };
                        ResolvedCloud {
                            audio: resolved.audio.to_string_lossy().into_owned(),
                            lyric: resolved.lyric,
                            cover: resolved.cover.map(|path| path.to_string_lossy().into_owned()),
                            ttml_words,
                            ttml,
                        }
                    })
                }
            };
            let _ = tx.send(CloudEvent::Resolved { key, result });
        });
    }

    /// 在线搜索总入口：按当前来源分派到对应音源。
    fn start_search(&mut self, keyword: String, cx: &mut Context<Self>) {
        let keyword = keyword.trim().to_string();
        let source = self.search_source;
        if keyword.is_empty() || !source.is_online() {
            return;
        }
        let tx = self.cloud_tx.clone();
        self.cloud_loading += 1;
        self.search_error = None;
        self.status = format!("正在搜索{}…", source.label());
        std::thread::spawn(move || {
            let result = match source {
                SearchSource::Netease => crate::netease::search(&keyword, 50)
                    .map(|tracks| tracks.into_iter().map(cloud_song).collect()),
                SearchSource::Qishui => crate::qishui::search(&keyword, 50)
                    .map(|tracks| tracks.into_iter().map(qishui_song).collect()),
                SearchSource::Bilibili => crate::bilibili::search(&keyword, 30)
                    .map(|videos| videos.into_iter().map(bili_song).collect()),
                _ => Ok(Vec::<Song>::new()),
            };
            let _ = tx.send(CloudEvent::Search { source, result });
        });
        cx.notify();
    }

    fn start_semantic_search(&mut self, query: String, cx: &mut Context<Self>) {
        let query = query.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.semantic_request_id = self.semantic_request_id.wrapping_add(1);
        self.semantic_results.clear();
        self.semantic_loading = false;
        self.semantic_submitted = true;
        self.search_error = None;
        if self.data.songs.is_empty() {
            self.search_error = Some("本地曲库为空，请先扫描或导入本地歌曲".to_string());
            self.status = "语义找歌需要先建立本地曲库".to_string();
            cx.notify();
            return;
        }

        let request_id = self.semantic_request_id;
        self.semantic_loading = true;
        self.cloud_loading += 1;
        self.status = "正在使用 AI 对本地曲库进行语义匹配…".to_string();
        let tracks = self
            .data
            .songs
            .iter()
            .map(|song| crate::semantic::TrackMetadata {
                key: song.path.clone(),
                title: song.title.clone(),
                artist: song.artist.clone(),
                album: song.album.clone(),
            })
            .collect::<Vec<_>>();
        let tx = self.cloud_tx.clone();
        std::thread::spawn(move || {
            let result = crate::semantic::search(&query, &tracks);
            let _ = tx.send(CloudEvent::SemanticSearch {
                query,
                request_id,
                result,
            });
        });
        cx.notify();
    }

    fn load_hot_search(&mut self, cx: &mut Context<Self>) {
        if !self.cloud_hot.is_empty() {
            return;
        }
        let tx = self.cloud_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(CloudEvent::HotSearch(crate::netease::search_hot()));
        });
        cx.notify();
    }

    fn spawn_search_suggest(&self, query: String) {
        let tx = self.cloud_tx.clone();
        std::thread::spawn(move || {
            // 200ms 防抖等待，后续的 suggest 会覆盖这个结果
            std::thread::sleep(Duration::from_millis(200));
            let _ = tx.send(CloudEvent::SearchSuggest {
                query: query.clone(),
                result: crate::netease::search_suggest(&query),
            });
        });
    }

    fn start_cloud_playlist_search(&mut self, keyword: String, cx: &mut Context<Self>) {
        let keyword = keyword.trim().to_string();
        if keyword.is_empty() {
            return;
        }
        let tx = self.cloud_tx.clone();
        self.cloud_loading += 1;
        self.status = "正在搜索网易云歌单…".to_string();
        std::thread::spawn(move || {
            let _ = tx.send(CloudEvent::CloudPlaylistsOnline(
                crate::netease::search_playlists_online(&keyword, 30),
            ));
        });
        cx.notify();
    }

    fn start_cloud_mv_search(&mut self, keyword: String, cx: &mut Context<Self>) {
        let keyword = keyword.trim().to_string();
        if keyword.is_empty() {
            return;
        }
        let tx = self.cloud_tx.clone();
        self.cloud_loading += 1;
        self.status = "正在搜索网易云 MV…".to_string();
        std::thread::spawn(move || {
            let _ = tx.send(CloudEvent::CloudMvs(
                crate::netease::search_mvs(&keyword, 30),
            ));
        });
        cx.notify();
    }

    fn download_cloud_song(&mut self, song: &Song, cx: &mut Context<Self>) {
        let id = song.remote_id.clone();
        let pic = song.remote_pic.clone();
        let key = song.path.clone();
        let download_dir = self.data.settings.download_dir.clone();
        let write_lrc = self.data.settings.download_write_lrc;
        let ne_cookie = self.data.settings.ne_cookie.clone();
        if id.is_empty() {
            self.status = "该歌曲缺少远程 ID，无法下载".to_string();
            cx.notify();
            return;
        }
        let tx = self.cloud_tx.clone();
        self.status = format!("开始下载：{}", song.title);
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let url = crate::netease::song_url_with_cookie(&id, &ne_cookie)?;
                let dir = std::path::Path::new(&download_dir);
                let audio_path = crate::netease::download_to(&id, &url, Some(&pic), dir)?;
                if write_lrc {
                    let _ = crate::netease::write_lrc_file(dir, &id);
                }
                Ok(audio_path.to_string_lossy().to_string())
            })();
            let _ = tx.send(CloudEvent::DownloadResult { key, result });
        });
        cx.notify();
    }

    fn load_cloud_toplists(&mut self, cx: &mut Context<Self>) {
        let tx = self.cloud_tx.clone();
        self.cloud_loading += 1;
        self.status = "正在加载网易云榜单…".to_string();
        std::thread::spawn(move || {
            let _ = tx.send(CloudEvent::Toplists(crate::netease::toplist()));
        });
        cx.notify();
    }

    fn open_cloud_playlist(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        self.load_cloud_playlist(id, name, None, cx);
    }

    fn load_cloud_playlist(
        &mut self,
        id: String,
        name: String,
        cookie: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let tx = self.cloud_tx.clone();
        self.cloud_loading += 1;
        self.cloud_open = Some((id.clone(), name));
        self.cloud_songs.clear();
        self.status = "正在加载歌单…".to_string();
        std::thread::spawn(move || {
            let tracks = match cookie.as_deref() {
                Some(cookie) => crate::netease::user_playlist(&id, cookie),
                None => crate::netease::playlist(&id),
            };
            let result = tracks
                .map(|tracks| tracks.into_iter().map(cloud_song).collect::<Vec<_>>());
            let _ = tx.send(CloudEvent::Playlist(result));
        });
        cx.notify();
    }

    fn open_ne_user_playlist(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        let cookie = self.data.settings.ne_cookie.clone();
        self.discover_tab = 1;
        self.set_page(Page::Discover, cx);
        self.load_cloud_playlist(id, name, Some(cookie), cx);
    }

    // ==== 网易云登录相关 ====

    fn ne_start_qr_login(&mut self, cx: &mut Context<Self>) {
        let tx = self.cloud_tx.clone();
        self.ne_qr_polling = false;
        self.ne_qr_key = None;
        self.ne_qr_matrix = Vec::new();
        self.ne_qr_status = "正在生成二维码…".to_string();
        std::thread::spawn(move || {
            match crate::netease::qr_key() {
                Ok((key, content)) => {
                    let _ = tx.send(CloudEvent::QrRequested { key, content });
                }
                Err(e) => {
                    let _ = tx.send(CloudEvent::QrError(e));
                }
            }
        });
        cx.notify();
    }

    fn ne_begin_polling(&mut self, cx: &mut Context<Self>) {
        if self.ne_qr_polling {
            return;
        }
        if self.ne_qr_key.is_none() {
            self.ne_start_qr_login(cx);
            return;
        }
        self.ne_qr_polling = true;
        self.schedule_qr_poll();
        cx.notify();
    }

    fn ne_sync_account_data(&mut self, cx: &mut Context<Self>) {
        if self.ne_account_syncing {
            return;
        }
        let cookie = self.data.settings.ne_cookie.clone();
        let user_id = self.data.settings.ne_user_id.clone();
        if cookie.trim().is_empty() || user_id.trim().is_empty() {
            self.status = "网易云登录信息不完整，请重新登录后同步".to_string();
            cx.notify();
            return;
        }

        self.ne_account_syncing = true;
        self.ne_account_error.clear();
        self.cloud_loading += 1;
        self.status = "正在同步网易云歌单、听歌记录和红心收藏…".to_string();
        let tx = self.cloud_tx.clone();
        std::thread::spawn(move || {
            let (playlists, history, liked) = std::thread::scope(|scope| {
                let playlists = scope.spawn(|| crate::netease::user_playlists(&cookie, &user_id));
                let history = scope.spawn(|| crate::netease::user_play_history(&cookie, &user_id));
                let liked = scope.spawn(|| crate::netease::user_liked_songs(&cookie, &user_id));
                (
                    playlists
                        .join()
                        .unwrap_or_else(|_| Err("歌单同步任务异常退出".to_string())),
                    history
                        .join()
                        .unwrap_or_else(|_| Err("听歌记录同步任务异常退出".to_string())),
                    liked
                        .join()
                        .unwrap_or_else(|_| Err("红心收藏同步任务异常退出".to_string())),
                )
            });
            let _ = tx.send(CloudEvent::AccountData {
                user_id,
                playlists,
                history,
                liked,
            });
        });
        cx.notify();
    }

    fn schedule_qr_poll(&self) {
        let tx = self.cloud_tx.clone();
        let key = self.ne_qr_key.clone();
        std::thread::spawn(move || {
            // 网易云建议 2-3 秒轮询一次
            std::thread::sleep(Duration::from_millis(2500));
            if let Some(k) = key {
                let status = crate::netease::qr_poll(&k);
                let event = match status {
                    Ok(s) => CloudEvent::QrPolled { status: s },
                    Err(e) => CloudEvent::QrError(e),
                };
                let _ = tx.send(event);
            }
        });
    }

    fn ne_logout(&mut self, cx: &mut Context<Self>) {
        self.data.settings.ne_cookie.clear();
        self.data.settings.ne_user_id.clear();
        self.data.settings.ne_nickname.clear();
        self.data.save();
        self.ne_qr_polling = false;
        self.ne_qr_key = None;
        self.ne_qr_matrix = Vec::new();
        self.ne_qr_status = String::new();
        self.ne_user_playlists.clear();
        self.ne_play_history.clear();
        self.ne_liked_tracks.clear();
        self.ne_account_syncing = false;
        self.ne_account_synced = false;
        self.ne_account_error.clear();
        self.ne_daily_tracks.clear();
        self.ne_fm_tracks.clear();
        self.status = "已退出登录".to_string();
        cx.notify();
    }

    fn ne_load_daily_recommend(&mut self, cx: &mut Context<Self>) {
        let cookie = self.data.settings.ne_cookie.clone();
        if cookie.is_empty() {
            self.status = "请先登录网易云".to_string();
            cx.notify();
            return;
        }
        let tx = self.cloud_tx.clone();
        self.status = "正在加载每日推荐…".to_string();
        std::thread::spawn(move || {
            let result = crate::netease::daily_recommend(&cookie);
            let _ = tx.send(CloudEvent::DailyRecommend(result));
        });
        cx.notify();
    }

    fn ne_load_personal_fm(&mut self, cx: &mut Context<Self>) {
        let cookie = self.data.settings.ne_cookie.clone();
        if cookie.is_empty() {
            self.status = "请先登录网易云".to_string();
            cx.notify();
            return;
        }
        let tx = self.cloud_tx.clone();
        self.status = "正在加载私人 FM…".to_string();
        std::thread::spawn(move || {
            let result = crate::netease::personal_fm(&cookie);
            let _ = tx.send(CloudEvent::PersonalFm(result));
        });
        cx.notify();
    }

    fn drain_cloud_events(&mut self, cx: &mut Context<Self>) -> bool {
        let events = self.cloud_rx.try_iter().collect::<Vec<_>>();
        let mut changed = false;
        for event in events {
            self.cloud_loading = self.cloud_loading.saturating_sub(1);
            match event {
                CloudEvent::Search { source, result } => match result {
                    Ok(songs) => {
                        let count = songs.len();
                        self.cloud_songs = songs;
                        self.status = format!("{}搜索完成，共 {count} 首", source.label());
                    }
                    Err(error) => {
                        self.search_error = Some(error.clone());
                        self.status = error;
                    }
                },
                CloudEvent::SemanticSearch {
                    query,
                    request_id,
                    result,
                } => {
                    if self.search_source != SearchSource::Semantic
                        || request_id != self.semantic_request_id
                        || query.trim() != self.search_query.trim()
                    {
                        continue;
                    }
                    self.semantic_loading = false;
                    match result {
                        Ok(results) => {
                            let count = results.len();
                            self.semantic_results = results;
                            self.status = format!("AI 语义匹配完成，找到 {count} 首");
                        }
                        Err(error) => {
                            self.search_error = Some(error.clone());
                            self.status = error;
                        }
                    }
                }
                CloudEvent::Toplists(result) => match result {
                    Ok(lists) => {
                        self.cloud_playlists = lists;
                        self.status.clear();
                    }
                    Err(error) => self.status = error,
                },
                CloudEvent::Playlist(result) => match result {
                    Ok(songs) => {
                        let count = songs.len();
                        self.cloud_songs = songs;
                        self.status = format!("歌单加载完成，共 {count} 首");
                    }
                    Err(error) => self.status = error,
                },
                CloudEvent::Resolved { key, result } => match result {                    Ok(resolved) => {
                        if let Some(song) = self.cloud_songs.iter_mut().find(|song| song.path == key) {
                            song.local = Some(resolved.audio.clone());
                            if resolved.cover.is_some() {
                                song.cover = resolved.cover.clone();
                            }
                            if song.lyric.trim().is_empty() {
                                song.lyric = resolved.lyric.clone();
                            }
                        }
                        if self.pending_cloud_key.as_deref() == Some(key.as_str()) {
                            self.pending_cloud_key = None;
                            self.lyrics = Lyrics::parse(&resolved.lyric);
                            self.last_active_line = None;
                            self.cancel_lyric_scroll_animation();
                            // 如果有逐字 YRC，把解析好的 words 挂到对应 LyricLine 上
                            if resolved.ttml && !resolved.ttml_words.is_empty() {
                                attach_words_to_lines(&mut self.lyrics.lines, &resolved.ttml_words);
                                self.lyric_words = resolved.ttml_words;
                                self.lyric_ttml = true;
                            } else {
                                self.lyric_words.clear();
                                self.lyric_ttml = false;
                            }
                            self.position = 0.0;
                            self.playing = true;
                            self.paused = false;
                            self.status.clear();
                            self.finish_seen = self.audio.snapshot().generation;
                            if let Some(mut song) = self.song_by_key(&key).cloned() {
                                song.local = Some(resolved.audio.clone());
                                if resolved.cover.is_some() {
                                    song.cover = resolved.cover.clone();
                                }
                                if song.lyric.trim().is_empty() {
                                    song.lyric = resolved.lyric.clone();
                                }
                                self.data.push_recent(&song);
                                self.data.save();
                            }
                            self.audio.play(PathBuf::from(&resolved.audio));
                        }
                    }
                    Err(error) => {
                        if self.pending_cloud_key.as_deref() == Some(key.as_str()) {
                            self.pending_cloud_key = None;
                            self.playing = false;
                            self.paused = false;
                        }
                        self.status = error;
                    }
                },
                CloudEvent::VideoReady { key, result } => match result {
                    Ok(file) => {
                        let waiting = self.current_key.as_deref() == Some(key.as_str())
                            && self.page == Page::BiliVideo;
                        if waiting {
                            self.video_loading = false;
                            self.video_error.clear();
                            self.video_quality_actual = file.quality;
                            // 画面在联网播放，音频却是本地文件；后台把整段视频拉完，
                            // 完成后切成本地文件解码，画面才能像声音一样不受网络影响。
                            if let Some((urls, target)) = file.cache {
                                let tx = self.cloud_tx.clone();
                                let cache_key = key.clone();
                                std::thread::spawn(move || {
                                    if let Some(path) =
                                        crate::bilibili::download_for_cache(&urls, &target)
                                    {
                                        let _ = tx.send(CloudEvent::VideoCached {
                                            key: cache_key,
                                            path,
                                        });
                                    }
                                });
                            }
                            if file.duration > 0.0 {
                                self.duration = file.duration;
                            }
                            if self.video_resume {
                                // 声音一直在放，只把画面接回来；位置由音频时钟带着走。
                                self.video_resume = false;
                                self.attach_video(file.source.clone());
                                self.status.clear();
                                changed = true;
                                continue;
                            }
                            self.position = 0.0;
                            self.playing = true;
                            self.paused = false;
                            self.status.clear();
                            self.finish_seen = self.audio.snapshot().generation;
                            if let Some(audio_path) = file.audio.as_ref() {
                                self.audio
                                    .play_with_duration(audio_path.clone(), file.duration);
                            } else {
                                match &file.source {
                                    crate::video::VideoSource::File(path) => {
                                        self.audio.play_with_duration(path.clone(), file.duration);
                                    }
                                    crate::video::VideoSource::Stream(proxy) => {
                                        self.audio.play_stream(proxy.clone(), file.duration);
                                    }
                                }
                            }
                            self.attach_video(file.source.clone());
                            changed = true;
                        }
                    }
                    Err(error) => {
                        if self.current_key.as_deref() == Some(key.as_str())
                            && self.page == Page::BiliVideo
                        {
                            self.video_loading = false;
                            self.video_error = error.clone();
                            self.status = error;
                            changed = true;
                        }
                    }
                },
                CloudEvent::VideoCached { key, path } => {
                    // 还在看同一个视频，而且画面正挂在网络流上：就地切成本地文件解码。
                    // 已经在本地文件的就别重开，避免无谓地打断画面。
                    if self.current_key.as_deref() == Some(key.as_str())
                        && self.page == Page::BiliVideo
                        && matches!(
                            self.video_source.as_ref(),
                            Some(crate::video::VideoSource::Stream(_))
                        )
                    {
                        self.attach_video(crate::video::VideoSource::File(path));
                        changed = true;
                    }
                }
                CloudEvent::VideoLyrics { key, result } => {
                    if self.current_key.as_deref() == Some(key.as_str())
                        && self.page == Page::BiliVideo
                    {
                        match result {
                            Ok(raw) if !raw.trim().is_empty() => {
                                self.lyrics = Lyrics::parse(&raw);
                                self.last_active_line = None;
                                self.cancel_lyric_scroll_animation();
                                if let Some(song) = self
                                    .cloud_songs
                                    .iter_mut()
                                    .find(|song| song.path == key)
                                {
                                    song.lyric = raw;
                                }
                                changed = true;
                            }
                            Ok(_) => {}
                            Err(error) => {
                                if self.lyrics.is_empty() {
                                    self.status = format!("字幕加载失败：{error}");
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                // --- 登录相关事件 ---
                CloudEvent::QrRequested { key, content } => {
                    self.ne_qr_key = Some(key);
                    // 本地把登录地址编码成二维码模块矩阵，用 div 网格渲染
                    match crate::netease::qr_matrix(&content) {
                        Ok(matrix) => {
                            self.ne_qr_matrix = matrix;
                            self.ne_qr_status = "请使用网易云音乐 App 扫码登录".to_string();
                        }
                        Err(err) => {
                            self.ne_qr_status = format!("二维码生成失败：{err}");
                        }
                    }
                }
                CloudEvent::QrPolled { status } => match status {
                    crate::netease::QrStatus::Waiting => {
                        self.ne_qr_status = "等待扫描…".to_string();
                        // 继续轮询
                        self.schedule_qr_poll();
                    }
                    crate::netease::QrStatus::Confirmed => {
                        self.ne_qr_status = "已扫描，请在手机上确认登录".to_string();
                        self.schedule_qr_poll();
                    }
                    crate::netease::QrStatus::Expired => {
                        self.ne_qr_polling = false;
                        self.ne_qr_status = "二维码已过期，请点击重新生成".to_string();
                    }
                    crate::netease::QrStatus::Success { cookie } => {
                        self.ne_qr_polling = false;
                        self.data.settings.ne_cookie = cookie.clone();
                        self.data.save();
                        self.ne_qr_status = "登录成功，正在获取用户信息…".to_string();
                        self.status = "登录成功".to_string();
                        // 拉用户信息
                        let tx = self.cloud_tx.clone();
                        std::thread::spawn(move || {
                            let _ = tx.send(match crate::netease::user_info(&cookie) {
                                Ok((id, nickname)) => CloudEvent::UserInfo { id, nickname },
                                Err(e) => CloudEvent::QrError(e),
                            });
                        });
                    }
                },
                CloudEvent::QrError(err) => {
                    self.ne_qr_polling = false;
                    self.ne_qr_status = format!("登录出错：{err}");
                }
                CloudEvent::UserInfo { id, nickname } => {
                    self.data.settings.ne_user_id = id;
                    self.data.settings.ne_nickname = nickname;
                    self.data.save();
                    self.ne_qr_status = String::new();
                    self.ne_qr_key = None;
                    self.status = format!("已登录：{}", self.data.settings.ne_nickname);
                    self.ne_sync_account_data(cx);
                }
                CloudEvent::AccountData {
                    user_id,
                    playlists,
                    history,
                    liked,
                } => {
                    if self.data.settings.ne_user_id != user_id
                        || self.data.settings.ne_cookie.trim().is_empty()
                    {
                        continue;
                    }
                    self.ne_account_syncing = false;
                    self.ne_account_synced = true;
                    let mut errors = Vec::new();
                    match playlists {
                        Ok(playlists) => self.ne_user_playlists = playlists,
                        Err(error) => errors.push(format!("歌单：{error}")),
                    }
                    match history {
                        Ok(history) => {
                            self.ne_play_history =
                                history.into_iter().map(cloud_song).collect();
                        }
                        Err(error) => errors.push(format!("听歌记录：{error}")),
                    }
                    match liked {
                        Ok(liked) => self.ne_liked_tracks =
                            liked.into_iter().map(cloud_song).collect(),
                        Err(error) => errors.push(format!("红心收藏：{error}")),
                    }
                    self.ne_account_error = errors.join("；");
                    if self.ne_account_error.is_empty() {
                        self.status = format!(
                            "网易云同步完成：{} 个歌单、{} 首听歌记录、{} 首红心收藏",
                            self.ne_user_playlists.len(),
                            self.ne_play_history.len(),
                            self.ne_liked_tracks.len()
                        );
                    } else {
                        self.status = format!("网易云数据部分同步失败：{}", self.ne_account_error);
                    }
                }
                CloudEvent::DailyRecommend(result) => match result {
                    Ok(tracks) => {
                        self.ne_daily_tracks = tracks.into_iter().map(cloud_song).collect();
                    }
                    Err(error) => self.status = format!("每日推荐加载失败：{error}"),
                },
                CloudEvent::PersonalFm(result) => match result {
                    Ok(tracks) => {
                        self.ne_fm_tracks = tracks.into_iter().map(cloud_song).collect();
                    }
                    Err(error) => self.status = format!("私人 FM 加载失败：{error}"),
                },
                CloudEvent::PlayReported(_) => { /* 忽略 */ }
                // --- 搜索增强 ---
                CloudEvent::HotSearch(result) => match result {
                    Ok(list) => self.cloud_hot = list,
                    Err(error) => self.status = format!("热搜加载失败：{error}"),
                },
                CloudEvent::SearchSuggest { query, result } => {
                    // 只有 suggest query 仍与当前 search_query 匹配时才更新（防抖）
                    if query.trim() == self.search_query.trim() {
                        match result {
                            Ok(list) => self.cloud_suggest = list,
                            Err(_) => self.cloud_suggest.clear(),
                        }
                    }
                }
                CloudEvent::CloudPlaylistsOnline(result) => match result {
                    Ok(lists) => {
                        self.cloud_playlists = lists;
                        self.status = format!("在线歌单搜索完成，共 {} 个", self.cloud_playlists.len());
                    }
                    Err(error) => self.status = error,
                },
                CloudEvent::CloudMvs(result) => match result {
                    Ok(mvs) => {
                        self.cloud_mvs = mvs;
                        self.status = format!("MV 搜索完成，共 {} 个", self.cloud_mvs.len());
                    }
                    Err(error) => self.status = error,
                },
                CloudEvent::DownloadResult { key: _key, result } => match result {
                    Ok(path) => self.status = format!("下载完成：{path}"),
                    Err(error) => self.status = format!("下载失败：{error}"),
                },
            }
            changed = true;
        }
        if changed {
            cx.notify();
        }
        changed
    }

    fn drain_media_events(&mut self, cx: &mut Context<Self>) -> bool {
        let events = crate::media::drain();
        let mut changed = false;
        for event in events {
            use souvlaki::MediaControlEvent;
            match event {
                MediaControlEvent::Play => {
                    if self.current_key.is_some() && !self.playing {
                        self.toggle_play(cx);
                    }
                }
                MediaControlEvent::Pause => {
                    if self.playing {
                        self.toggle_play(cx);
                    }
                }
                MediaControlEvent::Toggle => self.toggle_play(cx),
                MediaControlEvent::Next => self.advance(1, cx),
                MediaControlEvent::Previous => self.previous_track(cx),
                MediaControlEvent::Stop => {
                    self.audio.stop();
                    self.playing = false;
                    self.paused = false;
                    cx.notify();
                }
                MediaControlEvent::SeekBy(direction, amount) => {
                    let delta = amount.as_secs_f64();
                    let target = match direction {
                        souvlaki::SeekDirection::Forward => self.position + delta,
                        souvlaki::SeekDirection::Backward => (self.position - delta).max(0.0),
                    };
                    self.position = target;
                    self.audio.seek(target);
                    cx.notify();
                }
                MediaControlEvent::Seek(direction) => {
                    let target = match direction {
                        souvlaki::SeekDirection::Forward => self.position + 10.0,
                        souvlaki::SeekDirection::Backward => (self.position - 10.0).max(0.0),
                    };
                    self.position = target;
                    self.audio.seek(target);
                    cx.notify();
                }
                _ => {}
            }
            changed = true;
        }
        changed
    }

    fn play_keys(&mut self, keys: Vec<String>, cx: &mut Context<Self>) {
        if let Some(first) = keys.first().cloned() {
            self.play_key(first, keys, cx);
        } else {
            self.status = "这里还没有可播放的歌曲".to_string();
            cx.notify();
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.current_key.is_none() {
            let keys = self
                .data
                .songs
                .iter()
                .map(|song| song.path.clone())
                .collect::<Vec<_>>();
            self.play_keys(keys, cx);
            return;
        }
        if self.playing {
            self.playing = false;
            self.paused = true;
            self.audio.pause();
        } else if self.paused {
            self.playing = true;
            self.paused = false;
            self.audio.resume();
        } else {
            self.toggle_play_from_start(cx);
        }
        cx.notify();
    }

    fn toggle_play_from_start(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.current_key.clone() {
            let queue = self.queue.clone();
            self.play_key(key, queue, cx);
        }
    }

    fn advance(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.queue.is_empty() {
            return;
        }
        let length = self.queue.len();
        let next = match self.play_mode {
            PlayMode::Shuffle => Some(self.next_random(length, self.queue_index)),
            PlayMode::Sequential => {
                if delta > 0 {
                    if self.queue_index + 1 < length {
                        Some(self.queue_index + 1)
                    } else {
                        None
                    }
                } else if self.queue_index > 0 {
                    Some(self.queue_index - 1)
                } else {
                    None
                }
            }
            _ => {
                if delta > 0 {
                    if self.queue_index + 1 < length {
                        Some(self.queue_index + 1)
                    } else {
                        Some(0)
                    }
                } else if self.queue_index > 0 {
                    Some(self.queue_index - 1)
                } else {
                    Some(length - 1)
                }
            }
        };
        match next {
            Some(index) => {
                let queue = self.queue.clone();
                self.queue_index = index;
                self.play_key(queue[index].clone(), queue, cx);
            }
            None => {
                self.audio.stop();
                self.playing = false;
                self.paused = false;
                self.position = self.duration;
                self.status = "播放列表已播完".to_string();
                cx.notify();
            }
        }
    }

    fn next_random(&mut self, length: usize, avoid: usize) -> usize {
        if length <= 1 {
            return 0;
        }
        self.shuffle_seed = self
            .shuffle_seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut index = ((self.shuffle_seed >> 33) as usize) % length;
        if index == avoid {
            index = (index + 1) % length;
        }
        index
    }

    fn on_finish(&mut self, cx: &mut Context<Self>) {
        // 视频页播完就停在最后一帧，不自动切下一首
        if self.page == Page::BiliVideo {
            self.playing = false;
            cx.notify();
            return;
        }
        if self.queue.is_empty() {
            return;
        }
        if self.play_mode == PlayMode::SingleLoop || self.play_mode == PlayMode::Shuffle {
            let queue = self.queue.clone();
            let index = if self.play_mode == PlayMode::SingleLoop {
                self.queue_index
            } else {
                self.next_random(queue.len(), self.queue_index)
            };
            self.queue_index = index;
            self.play_key(queue[index].clone(), queue, cx);
        } else {
            self.advance(1, cx);
        }
    }

    fn previous_track(&mut self, cx: &mut Context<Self>) {
        if self.position > 3.0 {
            self.seek_to(0.0, cx);
        } else {
            self.advance(-1, cx);
        }
    }

    fn remove_from_queue(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.current_key.as_deref() == Some(key) {
            self.status = "正在播放的歌曲不能从队列移除".to_string();
            cx.notify();
            return;
        }
        if let Some(index) = self.queue.iter().position(|item| item == key) {
            self.queue.remove(index);
            if index < self.queue_index && self.queue_index > 0 {
                self.queue_index -= 1;
            }
            self.status = "已从播放队列移除".to_string();
        }
        cx.notify();
    }

    fn seek_to(&mut self, seconds: f64, cx: &mut Context<Self>) {
        self.position = if self.duration > 0.0 {
            seconds.clamp(0.0, self.duration)
        } else {
            seconds.max(0.0)
        };
        self.audio.seek(self.position);
        cx.notify();
    }

    fn seek_to_lyric(&mut self, index: usize, seconds: f64, cx: &mut Context<Self>) {
        self.seek_to(seconds, cx);
        self.last_active_line = if self.center_lyric_line(index, cx) {
            Some(index)
        } else {
            None
        };
    }

    fn center_lyric_line(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if self.centered_lyric_offset(index).is_none() {
            // 还没有这一帧的布局（刚切歌、刚进播放页），下一轮 tick 再试。
            return false;
        }
        self.follow_lyric_center(index, cx);
        true
    }

    /// 列表前后各留几行空白，好让首尾歌词也能滚到中线。
    /// 字号越大行越高，行数就相应减少，避免超大字号时多出几千像素的空白。
    fn lyric_padding_rows(&self) -> usize {
        let line_h = (self.lyric_font + 6.0) * 1.45 + 10.0;
        ((900.0 / line_h.max(1.0)).ceil() as usize).clamp(6, LYRIC_SCROLL_PADDING_ROWS)
    }

    /// 第 `index` 行的中线落在列表视口中线时的滚动偏移。
    ///
    /// `bounds_for_item` 给的是「未叠加本容器滚动偏移」的内容坐标，
    /// 因此目标偏移就是 `视口中线 − 行中线`；再加一次当前 offset 会逐行越滚越远。
    fn centered_lyric_offset(&self, index: usize) -> Option<Pixels> {
        let item = index.saturating_add(self.lyric_padding_rows());
        let viewport = self.lyric_scroll.bounds();
        let line = self.lyric_scroll.bounds_for_item(item)?;
        let max_offset = self.lyric_scroll.max_offset().y;
        if viewport.size.height <= px(0.0) || line.size.height <= px(0.0) || max_offset <= px(0.0) {
            return None;
        }
        Some((viewport.center().y - line.center().y).clamp(-max_offset, px(0.0)))
    }

    /// 逐帧重新测量目标并做指数逼近。
    ///
    /// 只算一次不够：活跃行字号比别的行大 6px，换行时整列行高会回流，
    /// 而测量只能拿到上一帧的布局。这里每帧重新取目标，误差自然收敛到 0；
    /// 中途切歌、改字号、改窗口大小也会被下一个 tick 重新拉起。
    fn follow_lyric_center(&mut self, index: usize, cx: &mut Context<Self>) {
        self.lyric_scroll_generation = self.lyric_scroll_generation.wrapping_add(1);
        let generation = self.lyric_scroll_generation;
        // 按 60fps 帧长把时间常数换算成每帧的逼近系数，快而不回弹。
        let step = (1.0 - (-(LYRIC_SCROLL_FRAME_MS as f32 / 1000.0) / LYRIC_SCROLL_TAU).exp())
            .min(LYRIC_SCROLL_MAX_STEP);

        cx.spawn(async move |this, cx| {
            for _ in 0..LYRIC_SCROLL_MAX_FRAMES {
                cx.background_executor()
                    .timer(Duration::from_millis(LYRIC_SCROLL_FRAME_MS))
                    .await;

                let settled = this.update(cx, |this, cx| {
                    if this.lyric_scroll_generation != generation {
                        return None;
                    }
                    // 布局还没就绪就先等下一帧，下轮 tick 也会再触发一次。
                    let Some(target) = this.centered_lyric_offset(index) else {
                        return Some(false);
                    };
                    let handle = &this.lyric_scroll;
                    let current = handle.offset();
                    let delta = target - current.y;
                    let y = if f32::from(delta.abs()) <= LYRIC_SCROLL_SNAP_PX {
                        target
                    } else {
                        current.y + delta * step
                    };
                    if y != current.y {
                        handle.set_offset(point(current.x, y));
                        cx.notify();
                    }
                    Some(f32::from((target - y).abs()) <= LYRIC_SCROLL_SNAP_PX)
                });

                match settled {
                    Ok(Some(true)) | Ok(None) | Err(_) => break,
                    Ok(Some(false)) => {}
                }
            }
        })
        .detach();
    }

    /// 打断正在进行的自动滚动（切页、关闭自动滚动时调用）。
    fn cancel_lyric_scroll_animation(&mut self) {
        self.lyric_scroll_generation = self.lyric_scroll_generation.wrapping_add(1);
    }

    /// 30fps 的歌词时钟。主循环 200ms 一拍，逐字高亮会一跳一跳；
    /// 这里单独把播放位置追到 33ms，颜色推进才是连续的。
    /// 视频页用 16ms：画面是按播放位置从预读队列里取的，位置刷新多快画面就能多顺。
    fn start_lyric_pulse(&self, window: &Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let mut interval = 33u64;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(interval))
                    .await;
                let keep_going = this.update_in(cx, |this, _window, cx| {
                    interval = if this.page == Page::BiliVideo { 16 } else { 33 };
                    if !this.playing || this.paused {
                        return true;
                    }
                    if this.page != Page::Player && this.page != Page::BiliVideo {
                        return true;
                    }
                    // 视频页也靠这个脉冲刷新播放位置：画面是按位置从预读队列里取的，
                    // 位置只跟 200ms 主循环走的话，画面就会被拖成 5fps。
                    let position = this.audio.snapshot().live_position();
                    if (position - this.position).abs() > 0.0005 {
                        this.position = position;
                        // 视频页的重绘交给 pump_video（换帧/走秒时各一次）。
                        // 这里每次位置变化都 notify 等于按 60Hz 整页重建，会把
                        // 解码和纹理上传的 CPU 抢走，反而让画面掉帧。
                        if this.page != Page::BiliVideo {
                            cx.notify();
                        }
                    }
                    if this.page != Page::Player {
                        return true;
                    }
                    if this.lyrics.is_empty() || !this.lyrics.synced {
                        return true;
                    }
                    // 换行也在这里触发，比 200ms 主循环更快贴住声音。
                    if this.data.settings.lyric_auto_scroll {
                        if let Some(active) = this.lyrics.index_at(this.lyric_clock()) {
                            if this.last_active_line != Some(active) {
                                this.last_active_line = Some(active);
                                this.center_lyric_line(active, cx);
                            }
                        }
                    }
                    true
                });
                if !keep_going.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// 一行歌词：离中线越远越淡，活跃行按字/词连续擦亮。
    /// 所有颜色都从播放时钟推出来，所以随脉冲刷新就是平滑过渡。
    fn lyric_row(
        &self,
        index: usize,
        active: Option<usize>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let clock = self.lyric_clock();
        let line = &self.lyrics.lines[index];
        let is_active = active == Some(index);
        let next_time = self
            .lyrics
            .lines
            .get(index + 1)
            .map(|next| next.time)
            .unwrap_or(line.time + 4.0);

        // 离活跃行越远越淡，纵向拉开层次。
        let distance = active
            .map(|current| (index as i32 - current as i32).unsigned_abs())
            .unwrap_or(6);
        let depth = match distance {
            0 => 1.0,
            1 => 0.9,
            2 => 0.72,
            3 => 0.56,
            4 => 0.42,
            _ => 0.32,
        };

        // hot：这一行还亮着多少。上一行在句末后 0.45s 内渐隐，
        // 换行时是滑过去的，不是硬切。
        let hot = if is_active {
            1.0
        } else if active.is_some_and(|current| index < current) {
            (1.0 - (clock - next_time).max(0.0) / 0.45).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let hot = smoothstep01(hot as f32);

        let text_size = if is_active {
            self.lyric_font + 6.0
        } else {
            self.lyric_font
        };
        let line_height = if is_active {
            text_size * 1.45
        } else {
            self.lyric_font * 1.4
        };
        // idle：这一行没唱到的部分；lit：唱到之后的部分。
        // 活跃行从「淡白」擦到主题色；刚过去的那一行从亮白滑回暗灰。
        let (idle, lit) = if is_active {
            (mix_color(p.muted, p.text, 0.34), p.accent)
        } else {
            (p.muted, mix_color(p.muted, p.text, 0.85))
        };
        let faded = mix_color(idle, lit, hot);

        let time = (line.time - self.data.settings.lyric_offset).max(0.0);
        let has_sub = !line.sub.trim().is_empty();

        let body = if is_active {
            // 逐字/逐词擦亮：有逐字时间戳就用它，纯 LRC 按字宽比例铺时间。
            let spans: Vec<(String, f64, f64)> = if line.words.is_empty() {
                let span = (next_time - line.time).max(0.4);
                let duration = span.min((line.text.chars().count().max(1) as f64 * 0.3).clamp(0.9, 6.5));
                lyric_tokens(&line.text, line.time, duration)
            } else {
                line.words
                    .iter()
                    .map(|word| {
                        let end = if word.end_time > word.time + 0.02 {
                            word.end_time
                        } else {
                            (word.time + 0.2).min(next_time.max(word.time + 0.2))
                        };
                        (word.text.clone(), word.time, end)
                    })
                    .collect()
            };
            let children: Vec<AnyElement> = spans
                .into_iter()
                .map(|(text, from, to)| {
                    let progress = if to > from {
                        ((clock - from) / (to - from)).clamp(0.0, 1.0)
                    } else if clock >= from {
                        1.0
                    } else {
                        0.0
                    };
                    let color = mix_color(idle, lit, smoothstep01(progress as f32));
                    div()
                        .text_size(px(text_size))
                        .font_weight(FontWeight::BOLD)
                        .line_height(px(line_height))
                        .text_color(color)
                        .child(text)
                        .into_any_element()
                })
                .collect();
            div()
                .w_full()
                .flex()
                .items_center()
                .flex_wrap()
                .line_height(px(line_height))
                .children(children)
        } else {
            div()
                .w_full()
                .text_size(px(text_size))
                .font_weight(FontWeight::NORMAL)
                .line_height(px(line_height))
                .text_color(faded)
                .child(line.text.clone())
        };

        let hover_color = p.text;
        let mut row = div()
            .id(format!("lyric-line-{}", index))
            .w_full()
            .py(px(4.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .opacity(depth)
            .cursor_pointer()
            .hover(move |style| style.text_color(hover_color))
            .on_click(cx.listener(move |this, _, _, cx| this.seek_to_lyric(index, time, cx)))
            .child(body);
        if has_sub {
            let sub_size = (self.lyric_font * 0.8).max(12.0);
            row = row.child(
                div()
                    .w_full()
                    .text_size(px(sub_size))
                    .text_color(mix_color(p.muted, p.text, hot * 0.45))
                    .opacity(0.55 + 0.3 * hot)
                    .line_height(px(sub_size * 1.35))
                    .italic()
                    .child(line.sub.clone()),
            );
        }
        row.into_any_element()
    }

    fn toggle_like(&mut self, key: &str, cx: &mut Context<Self>) {
        let liked = self.data.toggle_like(key);
        self.data.save();
        self.status = if liked {
            "已加入我喜欢的音乐".to_string()
        } else {
            "已取消喜欢".to_string()
        };
        cx.notify();
    }

    fn unlike_all(&mut self, cx: &mut Context<Self>) {
        self.data.liked.clear();
        self.data.save();
        self.batch_mode = false;
        self.status = "已清空我喜欢的音乐".to_string();
        cx.notify();
    }

    fn add_to_playlist(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(playlist_id) = self.ensure_playlist(cx) else {
            return;
        };
        if self.data.add_to_playlist(&playlist_id, key) {
            self.data.save();
            let name = self
                .data
                .playlist(&playlist_id)
                .map(|playlist| playlist.name.clone())
                .unwrap_or_default();
            self.status = format!("已加入「{name}」");
        } else {
            self.status = "这首歌已经在歌单里了".to_string();
        }
        cx.notify();
    }

    fn ensure_playlist(&mut self, cx: &mut Context<Self>) -> Option<String> {
        if let Some(id) = self.selected_playlist.clone() {
            if self.data.playlist(&id).is_some() {
                return Some(id);
            }
        }
        if let Some(first) = self.data.playlists.first() {
            self.selected_playlist = Some(first.id.clone());
            return Some(first.id.clone());
        }
        let id = self.data.create_playlist("我的歌单");
        self.selected_playlist = Some(id.clone());
        self.data.save();
        cx.notify();
        Some(id)
    }

    fn create_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.playlist_input.read(cx).value().to_string();
        if name.trim().is_empty() {
            self.status = "先给歌单起个名字".to_string();
            cx.notify();
            return;
        }
        let id = self.data.create_playlist(&name);
        self.selected_playlist = Some(id);
        self.data.save();
        self.playlist_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.status = "歌单已创建".to_string();
        cx.notify();
    }

    fn quick_playlist(&mut self, cx: &mut Context<Self>) {
        let name = format!("我的歌单 {}", self.data.playlists.len() + 1);
        let id = self.data.create_playlist(&name);
        self.selected_playlist = Some(id);
        self.data.save();
        self.page = Page::Collections;
        self.status = "已新建歌单".to_string();
        cx.notify();
    }

    fn select_playlist(&mut self, id: String, cx: &mut Context<Self>) {
        self.selected_playlist = Some(id);
        self.page = Page::Collections;
        self.status.clear();
        cx.notify();
    }

    fn delete_playlist(&mut self, id: String, cx: &mut Context<Self>) {
        self.data.delete_playlist(&id);
        self.selected_playlist = self
            .data
            .playlists
            .first()
            .map(|playlist| playlist.id.clone());
        self.data.save();
        self.status = "歌单已删除".to_string();
        cx.notify();
    }

    fn remove_from_playlist(&mut self, playlist_id: String, key: &str, cx: &mut Context<Self>) {
        self.data.remove_from_playlist(&playlist_id, key);
        self.data.save();
        self.status = "已从歌单移除".to_string();
        cx.notify();
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await else {
                return;
            };
            let path = folder.path().to_string_lossy().to_string();
            if this
                .update(cx, |this, cx| {
                    this.data.settings.library_folder = path;
                    this.data.save();
                    this.scan_library(cx);
                })
                .is_err()
            {
                return;
            }
        })
        .detach();
    }

    fn pick_download_folder(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await else {
                return;
            };
            let path = folder.path().to_string_lossy().to_string();
            if this
                .update(cx, |this, cx| {
                    this.data.settings.download_dir = path;
                    this.data.save();
                    this.status = format!("下载目录已设为 {}", this.data.settings.download_dir);
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        })
        .detach();
    }

    fn clear_cache(&mut self, cx: &mut Context<Self>) {
        match crate::netease::clear_cache() {
            Ok(_) => {
                self.status = "缓存已清理".to_string();
            }
            Err(e) => {
                self.status = format!("清理缓存失败：{e}");
            }
        }
        cx.notify();
    }

    fn clear_covers(&mut self, cx: &mut Context<Self>) {
        match crate::netease::clear_covers() {
            Ok(_) => {
                self.status = "封面缓存已清理".to_string();
            }
            Err(e) => {
                self.status = format!("清理封面失败：{e}");
            }
        }
        cx.notify();
    }

    fn toggle_download_lrc(&mut self, cx: &mut Context<Self>) {
        self.data.settings.download_write_lrc = !self.data.settings.download_write_lrc;
        self.data.save();
        cx.notify();
    }

    fn scan_library(&mut self, cx: &mut Context<Self>) {
        let folder = self.data.settings.library_folder.clone();
        if folder.is_empty() {
            self.status = "还没有选择音乐文件夹".to_string();
            cx.notify();
            return;
        }
        self.status = "正在扫描本地音乐…".to_string();
        match data::scan_library(&folder) {
            Ok(songs) => {
                self.status = format!("扫描完成，共 {} 首歌曲", songs.len());
                self.data.songs = songs;
                self.data.save();
            }
            Err(error) => {
                self.status = format!("扫描失败：{error}");
            }
        }
        cx.notify();
    }

    fn clear_search_history(&mut self, cx: &mut Context<Self>) {
        self.data.settings.search_history.clear();
        self.data.save();
        cx.notify();
    }

    fn apply_search(&mut self, term: String, window: &mut Window, cx: &mut Context<Self>) {
        if term.trim().is_empty() {
            return;
        }
        self.search_query = term.clone();
        self.data.add_search_history(&term);
        self.data.save();
        self.search_input
            .update(cx, |state, cx| state.set_value(term.clone(), window, cx));
        if self.search_source.is_online() {
            self.start_search(term, cx);
        } else if self.search_source == SearchSource::Semantic {
            self.start_semantic_search(term, cx);
        }
        cx.notify();
    }

    fn set_search_source(&mut self, source: SearchSource, cx: &mut Context<Self>) {
        self.semantic_request_id = self.semantic_request_id.wrapping_add(1);
        self.semantic_loading = false;
        self.search_source = source;
        // 汽水 / B 站只有单曲结果，停在其它 Tab 会看到空提示
        if !source.is_netease() {
            self.search_tab = 0;
        }
        if source.is_online() {
            self.status = format!("{}：搜索在线歌曲", source.label());
            let query = self.search_query.trim().to_string();
            if !query.is_empty() {
                self.start_search(query, cx);
            }
        } else if source == SearchSource::Semantic {
            self.status = "描述你想听的氛围或场景，AI 将在本地曲库中匹配".to_string();
            self.search_error = None;
            self.semantic_results.clear();
            self.semantic_submitted = false;
            let query = self.search_query.trim().to_string();
            if !query.is_empty() {
                self.start_semantic_search(query, cx);
            }
        } else {
            self.search_error = None;
            self.semantic_results.clear();
            self.status.clear();
        }
        cx.notify();
    }

    fn cycle_rate(&mut self, cx: &mut Context<Self>) {
        self.rate_index = (self.rate_index + 1) % RATES.len();
        self.data.settings.rate_index = self.rate_index;
        self.data.save();
        self.audio.set_speed(RATES[self.rate_index].1);
        self.status = format!("播放倍速 {}", RATES[self.rate_index].0);
        cx.notify();
    }

    // ---------- B 站视频页 ----------

    fn open_bili_video(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(song) = self.song_by_key(&key).cloned() else {
            self.status = "找不到这个视频".to_string();
            cx.notify();
            return;
        };
        self.video = None;
        self.audio.stop();
        self.video_resume = false;
        self.lyrics = Lyrics::parse(&song.lyric);
        self.lyric_words.clear();
        self.lyric_ttml = false;
        self.last_active_line = None;
        self.cancel_lyric_scroll_animation();
        self.video_title = song.title.clone();
        self.video_author = song.artist.clone();
        self.video_loading = true;
        self.video_error.clear();
        self.position = 0.0;
        if song.duration > 0.0 {
            self.duration = song.duration;
        }
        self.current_key = Some(key.clone());
        self.queue = vec![key.clone()];
        self.queue_index = 0;
        self.playing = false;
        self.paused = false;
        self.set_page(Page::BiliVideo, cx);
        self.status = "正在加载视频…".to_string();

        let tx = self.cloud_tx.clone();
        let bvid = song.remote_id.clone();
        let video_key = key.clone();
        let quality = self.data.settings.bili_quality;
        self.cloud_loading += 1;
        std::thread::spawn(move || {
            let result = crate::bilibili::resolve_video(&bvid, quality);
            let _ = tx.send(CloudEvent::VideoReady {
                key: video_key,
                result,
            });
        });
        if song.lyric.trim().is_empty() {
            let tx = self.cloud_tx.clone();
            let bvid = song.remote_id;
            std::thread::spawn(move || {
                let result = crate::bilibili::subtitle_lyrics(&bvid);
                let _ = tx.send(CloudEvent::VideoLyrics { key, result });
            });
        }
        cx.notify();
    }

    fn close_bili_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.video = None;
        self.video_source = None;
        if let Some(old) = self.video_shown.take() {
            let _ = window.drop_image(old);
        }
        self.video_loading = false;
        self.video_error.clear();
        self.video_recovering = false;
        self.video_pumping = false;
        self.video_resume = false;
        self.video_quality_open = false;
        self.video_quality_actual = 0;
        if self.video_fullscreen {
            window.toggle_fullscreen();
            self.video_fullscreen = false;
        }
        self.set_page(Page::Search, cx);
    }

    /// 当前这首是不是 B 站视频（退出视频页后还留着声音在放）
    fn current_is_bili_video(&self) -> bool {
        self.song_by_key(self.current_key.as_deref().unwrap_or_default())
            .map(|song| song.path.starts_with("bilibili://"))
            .unwrap_or(false)
    }

    /// 从底部进度条的视频图标回到视频页：不重开音频，只把画面接回当前播放位置。
    fn return_to_bili_video(&mut self, cx: &mut Context<Self>) {
        if self.page == Page::BiliVideo || !self.current_is_bili_video() {
            return;
        }
        let Some(key) = self.current_key.clone() else {
            return;
        };
        let Some(song) = self.song_by_key(&key).cloned() else {
            return;
        };
        self.video = None;
        self.video_title = song.title.clone();
        self.video_author = song.artist.clone();
        self.video_loading = true;
        self.video_error.clear();
        self.video_resume = true;
        self.set_page(Page::BiliVideo, cx);
        self.status = "正在接回视频画面…".to_string();

        let tx = self.cloud_tx.clone();
        let bvid = song.remote_id.clone();
        let quality = self.data.settings.bili_quality;
        self.cloud_loading += 1;
        std::thread::spawn(move || {
            let result = crate::bilibili::resolve_video(&bvid, quality);
            let _ = tx.send(CloudEvent::VideoReady { key, result });
        });
        cx.notify();
    }

    /// 前进/后退，单位秒。
    fn seek_video_by(&mut self, delta: f64, cx: &mut Context<Self>) {
        if self.current_key.is_none() {
            return;
        }
        let target = (self.position + delta).clamp(0.0, self.duration.max(0.1));
        self.position = target;
        self.audio.seek(target);
        // 明确让画面也跳到目标位置：只靠音频时钟跳变的话，小幅回拖不会触发重定位
        if let Some(video) = self.video.as_ref() {
            video.seek(target);
        }
        self.video_frame_at = Instant::now();
        self.video_frame_pos = target;
        self.video_restarts = 0;
        cx.notify();
    }

    /// 切换清晰度：只重取画面，声音和播放位置都不动。
    fn set_bili_quality(&mut self, quality: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.video_quality_open = false;
        if self.data.settings.bili_quality == quality {
            cx.notify();
            return;
        }
        self.data.settings.bili_quality = quality;
        self.data.save();
        let Some(key) = self.current_key.clone() else {
            cx.notify();
            return;
        };
        let Some(song) = self.song_by_key(&key).cloned() else {
            cx.notify();
            return;
        };
        // 不在视频页就先只记住设置，下次进视频页自然按新档位取流
        if self.page != Page::BiliVideo || !song.path.starts_with("bilibili://") {
            cx.notify();
            return;
        }
        self.video = None;
        if let Some(old) = self.video_shown.take() {
            let _ = window.drop_image(old);
        }
        self.video_loading = true;
        self.video_error.clear();
        self.video_recovering = false;
        // 声音照旧，只把画面接到新清晰度上
        self.video_resume = true;
        self.cloud_loading += 1;
        self.status = format!(
            "正在切换到 {}…",
            crate::bilibili::quality_label(quality)
        );
        let tx = self.cloud_tx.clone();
        let bvid = song.remote_id.clone();
        std::thread::spawn(move || {
            let result = crate::bilibili::resolve_video(&bvid, quality);
            let _ = tx.send(CloudEvent::VideoReady { key, result });
        });
        cx.notify();
    }

    fn toggle_video_mute(&mut self, cx: &mut Context<Self>) {
        if self.video_muted {
            self.video_muted = false;
            let volume = self.data.settings.volume.max(0.05);
            self.audio.set_volume(volume);
            self.pending_volume_sync = Some(volume * 100.0);
        } else {
            self.video_muted = true;
            self.audio.set_volume(0.0);
            self.pending_volume_sync = Some(0.0);
        }
        cx.notify();
    }

    /// 视频页每帧驱动一次：画面和进度都跟着音频时钟走。
    fn pump_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::BiliVideo {
            self.video_pumping = false;
            // 页面上半路离开（Esc / 侧栏跳转）时也把最后一帧还回图集，
            // 顺手清掉拖动状态，避免指针残留把音量拖偏。
            if let Some(old) = self.video_shown.take() {
                let _ = window.drop_image(old);
            }
            self.video_scrubbing = false;
            self.video_volume_dragging = false;
            self.video_recovering = false;
            return;
        }
        // 显示时钟：播放位置每 16~40ms 才跳一格，直接拿它去取帧，画面会按格顿。
        // 两次更新之间用本地时间外推（最多领先 60ms），取帧才连得上。
        let now = Instant::now();
        if !self.playing || self.paused {
            // 暂停/未播放时锚点贴住当前位置：恢复播放的第一帧不会拿过期锚点算出一个
            // 跳变很大的时钟，画面也就不会先跳一格再退回。
            self.video_clock_base = self.position;
            self.video_clock_at = now;
        } else if (self.position - self.video_clock_base).abs() > 0.0005 {
            self.video_clock_base = self.position;
            self.video_clock_at = now;
        }
        let clock = if self.playing && !self.paused && !self.video_scrubbing {
            (self.video_clock_base + self.video_clock_at.elapsed().as_secs_f64())
                .min(self.position + 0.06)
        } else {
            self.position
        };
        let (error, alive, frame) = match self.video.as_ref() {
            // 预读队列里取「当前播放位置该显示的那一帧」，而不是拿队首——
            // 解码线程是往前跑着预读的，直接取最新一帧会让画面跑到声音前面。
            Some(video) => (video.error(), video.alive(), video.frame_at(clock)),
            None => (String::new(), false, None),
        };
        // 只在界面内容真的变了才 notify。这个回调本身就挂在每一帧上，
        // 继续用 cx.notify() 强制整页重建，等于让视频页白白按刷新率重排 + 全量重绘，
        // 抢走解码线程和纹理上传要的 CPU，反过来更容易掉帧。
        let mut redraw = false;
        if !error.is_empty() && self.video_error != error {
            self.video_error = error;
            redraw = true;
        }
        // 每帧换一张 RenderImage，旧的要主动从图集里摘掉，否则显存/内存一路涨。
        if let Some(frame) = frame {
            let fresh = self
                .video_shown
                .as_ref()
                .map(|shown| shown.id != frame.id)
                .unwrap_or(true);
            if fresh {
                if let Some(old) = self.video_shown.replace(frame) {
                    let _ = window.drop_image(old);
                }
                self.video_frame_at = now;
                self.video_frame_pos = self.position;
                // 新画面出来了，说明这一路读者是好的，重试次数清零
                self.video_restarts = 0;
                self.video_recovering = false;
                // 有帧在出就说明解码是好的，之前的报错（比如半路中断）不再成立
                self.video_error.clear();
                redraw = true;
            }
        }
        // 进度文字只精确到秒，整秒变化时重绘一次即可；换帧本身也会触发重绘。
        let second = self.position.floor() as i64;
        if second != self.video_second {
            self.video_second = second;
            redraw = true;
        }
        // 卡死自愈：时钟早跑过去一大截，画面却一直不换；或者解码线程干脆已经退出。
        // 这两种情况下声音都照旧在放，所以重开一路画面即可，不用重新缓冲音频。
        let near_end = self.duration > 0.0 && self.position > self.duration - 3.0;
        if self.video.is_some()
            && self.playing
            && !self.paused
            && !self.video_scrubbing
            && !near_end
            && self.video_restarts < 3
        {
            // 注意：必须先有过一帧才判卡顿。首帧要等 MF 初始化 + 缓冲，
            // 这段时间音频早跑出去几秒了，不加这个条件会在片头就误判成「卡住」。
            // 阈值也要留足：解码线程自己会在 3 秒时先做原地重对齐，
            // 这里只在「连重对齐都救不回来」时才换会话，避免打断正常缓冲。
            let stalled = self.video_shown.is_some()
                && self.video_frame_at.elapsed() > Duration::from_millis(4500)
                && self.position - self.video_frame_pos > 2.0;
            if stalled || (!alive && self.video_shown.is_some()) {
                self.restart_video(cx);
            }
        }
        // 三次都没接回来就别一直挂着「重新接流中…」，说清楚并给个可行操作
        if self.video_recovering && self.video_restarts >= 3 {
            self.video_recovering = false;
            if self.video_error.is_empty() {
                self.video_error = "画面接不回来了，拖动进度条可以重试".to_string();
            }
            redraw = true;
        }
        if redraw {
            cx.notify();
        }
        cx.on_next_frame(window, |this, window, cx| this.pump_video(window, cx));
    }

    /// 挂上一路画面解码器。声音已经在放时也可以中途接回来，位置由音频时钟带着走。
    fn attach_video(&mut self, source: crate::video::VideoSource) {
        self.video_source = Some(source.clone());
        self.video = Some(crate::video::VideoSession::open(source, self.audio.state()));
        self.video_error.clear();
        self.video_frame_at = Instant::now();
        self.video_frame_pos = self.position;
        self.video_restarts = 0;
        self.video_recovering = false;
    }

    /// 画面卡住时重开一路解码器：只重解码画面，声音接着放。
    ///
    /// 这里不写 `status`——那是一行常驻文字，写进去之后正常播放也不会被清掉，
    /// 用户会以为一直卡着。改成画面上的临时提示，接到新帧就消失。
    fn restart_video(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.video_source.clone() else {
            return;
        };
        // 同一段时间里只重开一次，避免「接不上—立刻再重开」的抖动
        if self
            .video_restart_guard
            .map(|at| at.elapsed() < Duration::from_secs(3))
            .unwrap_or(false)
        {
            return;
        }
        self.video_restart_guard = Some(Instant::now());
        let attempts = self.video_restarts.wrapping_add(1);
        self.attach_video(source);
        self.video_restarts = attempts;
        self.video_recovering = true;
        cx.notify();
    }

    /// 视频页底部的进度条 / 音量条（自绘）。
    ///
    /// 这一条压在视频画面里，元素级的命中测试收不到指针，所以改成窗口级鼠标
    /// 监听：由 canvas 的 hitbox 记下实际像素范围，再按横坐标算比例。
    fn video_bar(
        &self,
        kind: VideoBarKind,
        fraction: f32,
        accent: Rgba,
        track: Rgba,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filled = fraction.clamp(0.0, 1.0);
        let view = cx.entity().downgrade();
        let pressed = view.clone();
        let moved = view.clone();
        let released = view.clone();

        div()
            .w_full()
            .h(px(18.0))
            .relative()
            .flex()
            .items_center()
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .right(px(0.0))
                    .h(px(3.0))
                    .rounded_full()
                    .bg(track),
            )
            .child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .w(relative(filled))
                    .h(px(3.0))
                    .rounded_full()
                    .bg(accent),
            )
            .child(
                div()
                    .absolute()
                    .left(relative(filled))
                    .ml(px(-5.0))
                    .size(px(10.0))
                    .rounded_full()
                    .bg(accent),
            )
            .child(
                canvas(
                    |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                    move |hitbox, _, window, cx| {
                        let area = hitbox;
                        let pressed = pressed.clone();
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                            if !phase.bubble()
                                || event.button != MouseButton::Left
                                || !area.contains(&event.position)
                            {
                                return;
                            }
                            let ratio = Self::bar_ratio(area, event.position.x);
                            pressed
                                .update(cx, |this, cx| this.video_bar_press(kind, ratio, cx))
                                .ok();
                        });
                        let moved = moved.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if !phase.bubble() || event.pressed_button != Some(MouseButton::Left) {
                                return;
                            }
                            let ratio = Self::bar_ratio(area, event.position.x);
                            moved
                                .update(cx, |this, cx| this.video_bar_drag(kind, ratio, cx))
                                .ok();
                        });
                        let released = released.clone();
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                            if !phase.bubble() || event.button != MouseButton::Left {
                                return;
                            }
                            released
                                .update(cx, |this, cx| this.video_bar_release(kind, cx))
                                .ok();
                        });
                    },
                )
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .size_full(),
            )
            .into_any_element()
    }

    fn video_bar_press(&mut self, kind: VideoBarKind, ratio: f32, cx: &mut Context<Self>) {
        match kind {
            VideoBarKind::Seek => {
                self.video_scrubbing = true;
                self.video_scrub = ratio as f64 * self.duration;
                cx.notify();
            }
            VideoBarKind::Volume => {
                if ratio > 0.0 {
                    self.video_muted = false;
                }
                self.video_volume_dragging = true;
                self.video_bar_drag(VideoBarKind::Volume, ratio, cx);
            }
        }
    }

    fn video_bar_drag(&mut self, kind: VideoBarKind, ratio: f32, cx: &mut Context<Self>) {
        match kind {
            VideoBarKind::Seek => {
                if self.video_scrubbing {
                    self.video_scrub = ratio as f64 * self.duration;
                    cx.notify();
                }
            }
            VideoBarKind::Volume => {
                if !self.video_volume_dragging {
                    return;
                }
                // 拖动过程中只改内存和音量，松手再落盘，避免每次移动都写状态文件
                let volume = ratio.clamp(0.0, 1.0);
                self.data.settings.volume = volume;
                self.audio.set_volume(volume);
                self.pending_volume_sync = Some(volume * 100.0);
                cx.notify();
            }
        }
    }

    fn video_bar_release(&mut self, kind: VideoBarKind, cx: &mut Context<Self>) {
        match kind {
            VideoBarKind::Seek => self.finish_video_scrub(cx),
            VideoBarKind::Volume => {
                if !self.video_volume_dragging {
                    return;
                }
                self.video_volume_dragging = false;
                self.data.save();
                self.pending_volume_sync = None;
                cx.notify();
            }
        }
    }

    /// 松手：把拖动时预览到的位置真正交给播放器。
    fn finish_video_scrub(&mut self, cx: &mut Context<Self>) {
        if !self.video_scrubbing {
            return;
        }
        self.video_scrubbing = false;
        let target = self.video_scrub.clamp(0.0, self.duration.max(0.0));
        self.position = target;
        self.audio.seek(target);
        // 按新位置重新计数，免得刚拖完就被判成「画面卡住」
        self.video_frame_at = Instant::now();
        self.video_frame_pos = target;
        self.video_restarts = 0;
        // 上一路解码线程要是已经崩了，拖动进度条正好是重试的机会
        if self
            .video
            .as_ref()
            .map(|video| !video.alive())
            .unwrap_or(false)
        {
            self.restart_video(cx);
        }
        // 重开之后再下发定位，保证新的一路读者也直接落到目标位置
        if let Some(video) = self.video.as_ref() {
            video.seek(target);
        }
        cx.notify();
    }

    /// 指针横坐标换算成 0..1 的比例。
    fn bar_ratio(area: Bounds<Pixels>, x: Pixels) -> f32 {
        let width = f32::from(area.size.width).max(1.0);
        ((f32::from(x) - f32::from(area.origin.x)) / width).clamp(0.0, 1.0)
    }


    fn set_lyric_offset(&mut self, delta: f64, cx: &mut Context<Self>) {
        self.data.settings.lyric_offset =
            (self.data.settings.lyric_offset + delta).clamp(-30.0, 30.0);
        self.data.save();
        self.status = format!(
            "歌词偏移 {:+.1}s（正数表示歌词提前）",
            self.data.settings.lyric_offset
        );
        cx.notify();
    }

    fn reset_lyric_offset(&mut self, cx: &mut Context<Self>) {
        self.data.settings.lyric_offset = 0.0;
        self.data.save();
        self.status = "歌词偏移已重置".to_string();
        cx.notify();
    }

    fn toggle_lyric_auto_scroll(&mut self, cx: &mut Context<Self>) {
        self.data.settings.lyric_auto_scroll = !self.data.settings.lyric_auto_scroll;
        self.last_active_line = None;
        self.data.save();
        cx.notify();
    }

    fn lyric_clock(&self) -> f64 {
        (self.position + self.data.settings.lyric_offset).max(0.0)
    }

    fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        self.quality = (self.quality + 1) % QUALITIES.len();
        self.status = format!("音质：{}", QUALITIES[self.quality]);
        cx.notify();
    }

    fn toggle_mute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.data.settings.volume;
        let target = if current > 0.001 {
            self.last_volume = current;
            0.0
        } else if self.last_volume > 0.001 {
            self.last_volume
        } else {
            0.72
        };
        self.set_volume(target * 100.0, cx);
        self.volume_slider
            .update(cx, |state, cx| state.set_value(target * 100.0, window, cx));
    }

    fn set_lyric_font(&mut self, delta: f32, cx: &mut Context<Self>) {
        // 步长随字号放大：从 22 一路点到 128 不用按几十下。
        let direction = if delta < 0.0 { -1.0 } else { 1.0 };
        let step = (self.lyric_font * 0.06).clamp(1.0, 8.0);
        let next = (self.lyric_font + direction * step).clamp(LYRIC_FONT_MIN, LYRIC_FONT_MAX);
        if (next - self.lyric_font).abs() < 0.01 {
            return;
        }
        self.lyric_font = next;
        self.data.settings.lyric_font = next;
        self.data.save();
        // 字号变了整列行高都会变，重新对中当前行。
        self.last_active_line = None;
        cx.notify();
    }

    fn sync_likes(&mut self, cx: &mut Context<Self>) {
        let keys = self
            .data
            .songs
            .iter()
            .take(10)
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        let mut added = 0;
        for key in keys {
            if !self.data.liked.contains(&key) {
                self.data.toggle_like(&key);
                added += 1;
            }
        }
        self.data.save();
        self.status = format!("已同步 {added} 首红心");
        cx.notify();
    }

    fn private_fm(&mut self, cx: &mut Context<Self>) {
        let mut keys = self
            .data
            .songs
            .iter()
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        if keys.is_empty() {
            self.status = "先扫描本地音乐再开启私人 FM".to_string();
            cx.notify();
            return;
        }
        let shift = self.data.recent.len() % keys.len();
        keys.rotate_left(shift);
        self.play_keys(keys, cx);
        self.status = "私人 FM 开始播放".to_string();
        cx.notify();
    }

    fn refresh_recommend(&mut self, cx: &mut Context<Self>) {
        self.home_rec_offset = self.home_rec_offset.wrapping_add(1);
        self.status = "已换一批推荐".to_string();
        cx.notify();
    }

    fn current_song(&self) -> Option<&Song> {
        self.current_key.as_deref().and_then(|key| self.song_by_key(key))
    }

    fn recommendations(&self) -> Vec<Recommendation> {
        let mut rows = Vec::new();
        for (artist, songs) in self.data.artists() {
            if songs.len() >= 2 {
                rows.push(Recommendation {
                    title: artist,
                    subtitle: format!("{} 首歌曲 · 按歌手聚合", songs.len()),
                    songs,
                });
            }
        }
        for (album, songs) in self.data.albums() {
            if songs.len() >= 2 && rows.len() < 16 {
                rows.push(Recommendation {
                    title: album,
                    subtitle: format!("{} 首歌曲 · 按专辑聚合", songs.len()),
                    songs,
                });
            }
        }
        if rows.is_empty() {
            rows.push(Recommendation {
                title: "本地精选".to_string(),
                subtitle: format!("{} 首歌曲 · 从你的曲库开始", self.data.songs.len()),
                songs: self
                    .data
                    .songs
                    .iter()
                    .map(|song| song.path.clone())
                    .collect(),
            });
        }
        rows
    }

    fn rotated_recommendations(&self) -> Vec<Recommendation> {
        let mut recs = self.recommendations();
        if !recs.is_empty() {
            let offset = self.home_rec_offset % recs.len();
            recs.rotate_left(offset);
        }
        recs
    }

    fn filtered_local(&self) -> Vec<&Song> {
        let query = self.local_query.trim().to_lowercase();
        let mut songs = self
            .data
            .songs
            .iter()
            .filter(|song| {
                query.is_empty()
                    || song.title.to_lowercase().contains(&query)
                    || song.artist.to_lowercase().contains(&query)
                    || song.album.to_lowercase().contains(&query)
            })
            .collect::<Vec<_>>();
        match self.local_sort {
            1 => songs.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
            2 => songs.sort_by(|a, b| a.artist.to_lowercase().cmp(&b.artist.to_lowercase())),
            _ => {}
        }
        songs
    }

    fn format_position(&self) -> String {
        let value = if self.scrubbing {
            self.scrub_position
        } else {
            self.position
        };
        data::format_time(value)
    }

    fn weekly_counts(&self) -> [u32; 7] {
        let mut counts = [0u32; 7];
        let today = chrono::Local::now().date_naive();
        for row in &self.data.recent {
            let Some(time) = chrono::Local.timestamp_opt(row.at, 0).single() else {
                continue;
            };
            let diff = (today - time.date_naive()).num_days();
            if (0..7).contains(&diff) {
                counts[(6 - diff) as usize] += 1;
            }
        }
        counts
    }

    fn top_artist(&self) -> Option<String> {
        let today = chrono::Local::now().date_naive();
        let mut counts = BTreeMap::<String, usize>::new();
        for row in &self.data.recent {
            let Some(time) = chrono::Local.timestamp_opt(row.at, 0).single() else {
                continue;
            };
            let diff = (today - time.date_naive()).num_days();
            if !(0..7).contains(&diff) {
                continue;
            }
            if let Some(song) = self.data.song(&row.path).or(row.song.as_ref()) {
                *counts.entry(song.artist.clone()).or_default() += 1;
            }
        }
        counts
            .into_iter()
            .max_by_key(|(_, count)| *count)
            .map(|(artist, _)| artist)
    }

    fn cover(&self, song: Option<&Song>, size: f32) -> AnyElement {
        if let Some(cover) = song.and_then(|song| song.cover.as_ref()) {
            // 用 PathBuf 让 GPUI 走 Resource::Path 加载本地文件，而不是 Embedded 资源。
            let path = PathBuf::from(cover);
            return img(path)
                .w(px(size))
                .h(px(size))
                .rounded(px(10.0))
                .object_fit(ObjectFit::Cover)
                .into_any_element();
        }
        let color = song
            .map(|song| cover_color(&song.path))
            .unwrap_or_else(|| rgb(0x1B2230));
        let initial = song
            .and_then(|song| song.title.chars().next())
            .map(|ch| ch.to_string())
            .unwrap_or_else(|| "♪".to_string());
        div()
            .w(px(size))
            .h(px(size))
            .rounded(px(10.0))
            .bg(color)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((size * 0.30).max(13.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(rgba(0xFFFFFFD1))
            .child(initial)
            .into_any_element()
    }

    /// 播放栏圆形封面：同图放大的柔光晕（播放时柔和呼吸脉动）。
    fn bar_cover(&self, song: Option<&Song>, size: f32) -> AnyElement {
        if let Some(cover) = song.and_then(|s| s.cover.as_ref()) {
            let path = PathBuf::from(cover);
            // 光晕层：同图放大 + 低透明度，铺在封面下层；播放时做柔和呼吸
            let glow = img(path.clone())
                .w(px(size * 1.18))
                .h(px(size * 1.18))
                .rounded_full()
                .object_fit(ObjectFit::Cover)
                .opacity(0.42);
            let glow_el: AnyElement = if self.playing {
                glow.with_animation(
                    "bar-cover-glow",
                    Animation::new(Duration::from_secs(3)).repeat(),
                    |el, t| {
                        // 0.28 ~ 0.62 之间正弦呼吸
                        let v = (t * std::f32::consts::TAU).sin() * 0.17 + 0.45;
                        el.opacity(v)
                    },
                )
                .into_any_element()
            } else {
                glow.into_any_element()
            };
            let base = img(path)
                .w(px(size))
                .h(px(size))
                .rounded_full()
                .object_fit(ObjectFit::Cover);
            return div()
                .w(px(size))
                .h(px(size))
                .flex_shrink_0()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .w(px(size))
                        .h(px(size))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(glow_el),
                )
                .child(base)
                .into_any_element();
        }
        self.cover(song, size)
    }

    fn empty_tip(&self, title: &str, hint: &str) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .py(px(46.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .w(px(46.0))
                    .h(px(46.0))
                    .rounded_full()
                    .bg(p.card)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph(IconName::Music, 20.0, p.soft)),
            )
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(title.to_string()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child(hint.to_string()),
            )
            .into_any_element()
    }

    fn empty_state(&self, title: &str, hint: &str, cx: &mut Context<Self>) -> AnyElement {
        let base = self.empty_tip(title, hint);
        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(12.0))
            .child(base)
            .child(
                Button::new("empty-scan")
                    .primary()
                    .small()
                    .label("选择音乐文件夹")
                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
            )
            .into_any_element()
    }

    /// 带图标的空状态：对齐原版 .page-empty（图标 + 标题 + 提示）。
    fn empty_icon(&self, icon_name: IconName, title: &str, hint: &str) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .py(px(54.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(9.0))
            .child(
                div()
                    .w(px(54.0))
                    .h(px(54.0))
                    .rounded_full()
                    .bg(p.card)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph(icon_name, 22.0, p.soft)),
            )
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(title.to_string()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child(hint.to_string()),
            )
            .into_any_element()
    }

    /// 原版 #liked-count / #collection-count：圆角小标签。
    fn count_badge(&self, label: String) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(9.0))
            .bg(rgba(0xFFFFFF14))
            .text_size(px(10.5))
            .text_color(p.muted)
            .child(label)
            .into_any_element()
    }

    fn page_head(&self, title: &str, subtitle: &str, right: AnyElement) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .flex()
            .items_end()
            .justify_between()
            .gap(px(18.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_size(px(23.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child(title.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(subtitle.to_string()),
                    ),
            )
            .child(right)
            .into_any_element()
    }

    fn section_head(&self, title: &str, actions: Vec<AnyElement>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(title.to_string()),
            )
            .child(div().flex().items_center().gap(px(4.0)).children(actions))
            .into_any_element()
    }

    fn link_button(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .text_size(px(11.0))
            .text_color(p.muted)
            .hover(move |style| style.bg(rgba(0xFFFFFF10)).text_color(p.accent))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(label.to_string())
            .into_any_element()
    }

    fn icon_action(
        &self,
        id: impl Into<ElementId>,
        icon_name: IconName,
        color: Rgba,
        hover_bg: Rgba,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .w(px(30.0))
            .h(px(30.0))
            .flex_shrink_0()
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                action(this, cx);
            }))
            .child(glyph(icon_name, 15.0, color))
            .into_any_element()
    }

    /// 播放栏右侧按钮：原版 .p-right > button 是 35x35、圆角 10、底色 0.08。
    fn bar_icon(
        &self,
        id: impl Into<ElementId>,
        icon_name: IconName,
        color: Rgba,
        hover_bg: Rgba,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .w(px(35.0))
            .h(px(35.0))
            .flex_shrink_0()
            .rounded(px(10.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .bg(rgba(0xFFFFFF08))
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                action(this, cx);
            }))
            .child(glyph(icon_name, 18.0, color))
            .into_any_element()
    }

    fn ph_button(
        &self,
        id: impl Into<ElementId>,
        icon_name: IconName,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .w(px(30.0))
            .h(px(30.0))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .bg(p.card)
            .border(px(1.0))
            .border_color(p.border)
            .hover(move |style| style.bg(p.accent_dim))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(glyph(icon_name, 14.0, p.muted))
            .into_any_element()
    }

    fn chip(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        active: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .text_size(px(11.5))
            .font_weight(if active {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(if active { p.accent } else { p.muted })
            .bg(if active {
                p.accent_dim
            } else {
                rgba(0x00000000)
            })
            .border(px(1.0))
            .border_color(if active { p.accent_dim } else { p.border })
            .hover(move |style| style.bg(rgba(0xFFFFFF10)))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(label.to_string())
            .into_any_element()
    }

    fn window_button(
        &self,
        id: &'static str,
        icon_name: IconName,
        area: WindowControlArea,
        danger: bool,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let hover_bg = if danger {
            rgba(0xE5484D40)
        } else {
            rgba(0xFFFFFF14)
        };
        let color = if danger {
            rgba(0xFFFFFFD9)
        } else {
            p.muted
        };
        div()
            .id(id)
            .w(px(42.0))
            .h(px(30.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .window_control_area(area)
            .hover(move |style| style.bg(hover_bg))
            .child(glyph(icon_name, 13.0, color))
            .into_any_element()
    }

    fn window_close_button(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("win-close")
            .w(px(42.0))
            .h(px(30.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(rgba(0xE5484D40)))
            .on_click(cx.listener(|_, _, _, _| crate::tray::hide_main_window()))
            .child(glyph(IconName::X, 13.0, rgba(0xFFFFFFD9)))
            .into_any_element()
    }

    fn topbar(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let _ = window;
        div()
            .w_full()
            .h(px(44.0))
            .flex_shrink_0()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .bg(p.panel_strong)
            .border_b(px(1.0))
            .border_color(p.border)
            .child(
                div()
                    .id("titlebar-brand")
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .pl(px(4.0))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        img(APP_ICON)
                            .w(px(26.0))
                            .h(px(26.0))
                            .rounded(px(8.0))
                            .object_fit(ObjectFit::Cover),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("ML Player"),
                    )
                    .child(
                        div()
                            .px(px(5.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(p.accent_dim)
                            .text_size(px(8.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.accent)
                            .child("LITE"),
                    ),
            )
            .child(
                div()
                    .id("titlebar-space")
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .id("top-search")
                            .w(px(34.0))
                            .h(px(28.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                            .on_click(cx.listener(|this, _, _, cx| this.set_page(Page::Search, cx)))
                            .child(glyph(IconName::Search, 15.0, p.muted)),
                    )
                    .child(
                        // 顶栏登录/头像入口
                        div()
                            .id("top-login")
                            .h(px(28.0))
                            .px(px(9.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ne_login_open = true;
                                if this.data.settings.ne_cookie.trim().is_empty() {
                                    this.ne_start_qr_login(cx);
                                }
                                cx.notify();
                            }))
                            .child(glyph(
                                IconName::User,
                                15.0,
                                if self.data.settings.ne_cookie.trim().is_empty() {
                                    p.muted
                                } else {
                                    p.accent
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.soft)
                                    .child(if self.data.settings.ne_cookie.trim().is_empty() {
                                        "登录".to_string()
                                    } else if self.data.settings.ne_nickname.trim().is_empty() {
                                        "网易云".to_string()
                                    } else {
                                        self.data.settings.ne_nickname.clone()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("top-fullscreen")
                            .w(px(34.0))
                            .h(px(28.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                            .on_click(cx.listener(|_, _, window, _| window.toggle_fullscreen()))
                            .child(glyph(IconName::Expand, 15.0, p.muted)),
                    )
                    .child(
                        div()
                            .id("top-settings")
                            .w(px(34.0))
                            .h(px(28.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_page(Page::Settings, cx)),
                            )
                            .child(glyph(IconName::Settings, 15.0, p.muted)),
                    ),
            )
            .child(div().w(px(1.0)).h(px(16.0)).bg(p.border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(self.window_button(
                        "win-min",
                        IconName::Minus,
                        WindowControlArea::Min,
                        false,
                    ))
                    .child(self.window_button(
                        "win-max",
                        IconName::Square,
                        WindowControlArea::Max,
                        false,
                    ))
                    .child(self.window_close_button(cx)),
            )
            .into_any_element()
    }

    fn nav_row(&self, page: Page, icon_name: IconName, label: &str, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let active = self.page == page;
        div()
            .id(format!("nav-{:?}", page))
            .w_full()
            .h(px(42.0))
            .px(px(12.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .bg(if active {
                p.accent_dim
            } else {
                rgba(0x00000000)
            })
            .border(px(1.0))
            .border_color(if active {
                rgba(0xFFCF8B30)
            } else {
                rgba(0x00000000)
            })
            .hover(move |style| {
                style.bg(if active {
                    p.accent_dim
                } else {
                    rgba(0xFFFFFF0F)
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| this.set_page(page, cx)))
            .child(glyph(
                icon_name,
                18.0,
                if active { p.accent } else { p.muted },
            ))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if active { p.accent } else { p.text })
                    .child(label.to_string()),
            )
            .into_any_element()
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let logged_in = !self.data.settings.ne_cookie.trim().is_empty();
        let cloud_active_id = if self.page == Page::Discover {
            self.cloud_open.as_ref().map(|(id, _)| id.clone())
        } else {
            None
        };
        let mut nav: Vec<AnyElement> = vec![
            self.nav_row(Page::Home, IconName::House, "首页", cx),
            self.nav_row(Page::Liked, IconName::Heart, "我喜欢的音乐", cx),
            self.nav_row(Page::Collections, IconName::Library, "收藏", cx),
            self.nav_row(Page::Local, IconName::FolderOpen, "本地音乐", cx),
            self.nav_row(Page::Discover, IconName::List, "歌单", cx),
            self.nav_row(Page::Wall, IconName::ListMusic, "音乐墙", cx),
        ];

        // ---- 本地歌单 ----
        let add_button = div()
            .id("quick-playlist")
            .w(px(22.0))
            .h(px(22.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF12)))
            .on_click(cx.listener(|this, _, _, cx| this.quick_playlist(cx)))
            .child(glyph(IconName::Plus, 12.0, p.muted))
            .into_any_element();
        nav.push(self.side_section("歌单", Some(add_button)));
        for playlist in self.data.playlists.iter().take(6) {
            let active = self.page == Page::Collections
                && self.selected_playlist.as_deref() == Some(playlist.id.as_str());
            let id = playlist.id.clone();
            nav.push(self.side_row(
                format!("side-pl-{}", playlist.id),
                IconName::ListMusic,
                playlist.name.clone(),
                None,
                active,
                move |this, cx| this.select_playlist(id.clone(), cx),
                cx,
            ));
        }

        // ---- 网易云账号（同步结果） ----
        if logged_in {
            let sync_button = div()
                .id("side-ne-sync")
                .w(px(22.0))
                .h(px(22.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(rgba(0xFFFFFF12)))
                .on_click(cx.listener(|this, _, _, cx| this.ne_sync_account_data(cx)))
                .child(glyph(IconName::RotateCw, 11.0, p.muted))
                .into_any_element();
            nav.push(self.side_section("网易云", Some(sync_button)));

            let history_active = cloud_active_id.as_deref() == Some("__ne_history");
            nav.push(self.side_row(
                "side-ne-history".to_string(),
                IconName::Clock,
                "听歌记录".to_string(),
                if self.ne_play_history.is_empty() {
                    None
                } else {
                    Some(self.ne_play_history.len().to_string())
                },
                history_active,
                |this, cx| {
                    let songs = this.ne_play_history.clone();
                    this.open_ne_account_list("__ne_history", "听歌记录", songs, cx);
                },
                cx,
            ));

            let liked_active = cloud_active_id.as_deref() == Some("__ne_liked");
            nav.push(self.side_row(
                "side-ne-liked".to_string(),
                IconName::Heart,
                "红心收藏".to_string(),
                if self.ne_liked_tracks.is_empty() {
                    None
                } else {
                    Some(self.ne_liked_tracks.len().to_string())
                },
                liked_active,
                |this, cx| {
                    let songs = this.ne_liked_tracks.clone();
                    this.open_ne_account_list("__ne_liked", "红心收藏", songs, cx);
                },
                cx,
            ));

            if self.ne_user_playlists.is_empty() {
                nav.push(self.side_row(
                    "side-ne-sync-row".to_string(),
                    IconName::ListMusic,
                    if self.ne_account_syncing {
                        "正在同步歌单…".to_string()
                    } else {
                        "同步我的歌单".to_string()
                    },
                    None,
                    false,
                    |this, cx| this.ne_sync_account_data(cx),
                    cx,
                ));
            } else {
                for playlist in self.ne_user_playlists.iter().take(8) {
                    let id = playlist.id.clone();
                    let name = playlist.name.clone();
                    let active = cloud_active_id.as_deref() == Some(playlist.id.as_str());
                    nav.push(self.side_row(
                        format!("side-ne-pl-{}", playlist.id),
                        IconName::ListMusic,
                        playlist.name.clone(),
                        Some(playlist.count.to_string()),
                        active,
                        move |this, cx| this.open_ne_user_playlist(id.clone(), name.clone(), cx),
                        cx,
                    ));
                }
            }
        } else {
            nav.push(self.side_section("网易云", None));
            nav.push(self.side_row(
                "side-ne-login".to_string(),
                IconName::User,
                "扫码登录".to_string(),
                None,
                false,
                |this, cx| {
                    this.ne_login_open = true;
                    if this.data.settings.ne_cookie.trim().is_empty() {
                        this.ne_start_qr_login(cx);
                    }
                    cx.notify();
                },
                cx,
            ));
        }

        div()
            .w(px(180.0))
            .h_full()
            .flex_shrink_0()
            .px(px(10.0))
            .py(px(14.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .bg(p.panel)
            .border_r(px(1.0))
            .border_color(p.border)
            .child(
                div()
                    .id("sidebar-scroll")
                    .w_full()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .overflow_y_scroll()
                    .children(nav),
            )
            .child(
                div()
                    .id("sidebar-toggle")
                    .w_full()
                    .h(px(34.0))
                    .px(px(12.0))
                    .rounded(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF0F)))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                    .child(glyph(IconName::PanelLeftClose, 14.0, p.soft))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.soft)
                            .child("收起侧栏"),
                    ),
            )
            .into_any_element()
    }

    /// 侧栏分组标题，右侧可选一个操作按钮。
    fn side_section(&self, title: &str, action: Option<AnyElement>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .pt(px(12.0))
            .pb(px(2.0))
            .px(px(10.0))
            .child(
                div()
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.soft)
                    .child(title.to_string()),
            )
            .children(action)
            .into_any_element()
    }

    /// 侧栏单行（本地歌单 / 网易云歌单与入口共用）。
    fn side_row(
        &self,
        row_id: String,
        icon_name: IconName,
        label: String,
        trailing: Option<String>,
        active: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut row = div()
            .id(row_id)
            .w_full()
            .h(px(34.0))
            .flex_shrink_0()
            .px(px(12.0))
            .rounded(px(10.0))
            .flex()
            .items_center()
            .gap(px(9.0))
            .cursor_pointer()
            .bg(if active {
                p.accent_dim
            } else {
                rgba(0x00000000)
            })
            .hover(move |style| {
                style.bg(if active {
                    p.accent_dim
                } else {
                    rgba(0xFFFFFF0C)
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
            .child(glyph(
                icon_name,
                13.0,
                if active { p.accent } else { p.soft },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(if active { p.accent } else { p.muted })
                    .child(label),
            );
        if let Some(text) = trailing {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(9.5))
                    .text_color(p.soft)
                    .child(text),
            );
        }
        row.into_any_element()
    }

    /// 打开网易云同步结果里的「听歌记录 / 红心收藏」（复用发现页的云歌单列表）。
    fn open_ne_account_list(
        &mut self,
        id: &str,
        name: &str,
        songs: Vec<Song>,
        cx: &mut Context<Self>,
    ) {
        self.discover_tab = 1;
        self.set_page(Page::Discover, cx);
        self.cloud_songs = songs;
        self.cloud_open = Some((id.to_string(), name.to_string()));
        if self.cloud_songs.is_empty() && !self.ne_account_syncing {
            self.ne_sync_account_data(cx);
        }
        cx.notify();
    }

    fn song_row(
        &self,
        song: &Song,
        index: usize,
        queue: Vec<String>,
        mode: RowMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let active = self.current_key.as_deref() == Some(song.path.as_str());
        let playing = active && self.playing && !self.paused;
        let liked = self.data.liked.contains(&song.path);
        let key_for_play = song.path.clone();
        let queue_for_play = queue.clone();
        // B 站的结果点一下先问一句：看视频还是只听音频
        let bili_row = song.source == "bilibili";
        let key_for_like = song.path.clone();
        let key_for_add = song.path.clone();
        let playlist_mode = mode.clone();
        let row_id = format!("song-row-{}-{}", song.path, index);
        let group = format!("song-group-{}-{}", song.path, index);
        let row_bg = if active { p.accent_dim } else { p.card };
        let row_border = if active { p.accent_dim } else { p.border };

        let index_cell = if active {
            div()
                .w(px(26.0))
                .h(px(26.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(glyph(
                    if playing {
                        IconName::AudioLines
                    } else {
                        IconName::Pause
                    },
                    14.0,
                    p.accent,
                ))
                .into_any_element()
        } else {
            let group_name = group.clone();
            div()
                .relative()
                .w(px(26.0))
                .h(px(26.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.soft)
                        .group_hover(group_name.clone(), |style| style.opacity(0.0))
                        .child(format!("{:02}", index + 1)),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .opacity(0.0)
                        .group_hover(group_name, move |style| style.opacity(1.0))
                        .child(glyph(IconName::Play, 13.0, p.text)),
                )
                .into_any_element()
        };

        let mut row = div()
            .id(row_id)
            .group(group)
            .w_full()
            .h(px(52.0))
            .px(px(10.0))
            .rounded(px(10.0))
            .bg(row_bg)
            .border(px(1.0))
            .border_color(row_border)
            .flex()
            .items_center()
            .gap(px(12.0))
            .cursor_pointer()
            .hover(move |style| {
                style.bg(if active {
                    p.accent_dim
                } else {
                    rgba(0xFFFFFF0D)
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                if bili_row {
                    this.open_bili_video(key_for_play.clone(), cx);
                } else {
                    this.play_key(key_for_play.clone(), queue_for_play.clone(), cx);
                }
            }))
            .child(index_cell)
            .child(self.cover(Some(song), 38.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                FontWeight::BOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if active { p.accent } else { p.text })
                            .overflow_hidden()
                            .child(song.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.muted)
                            .overflow_hidden()
                            .child(format!(
                                "{} · {}",
                                song.artist,
                                if song.album.is_empty() {
                                    "本地音乐"
                                } else {
                                    song.album.as_str()
                                }
                            )),
                    ),
            )
            .child(
                div()
                    .w(px(48.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.soft)
                            .child(song.duration_text()),
                    ),
            )
            .child(self.icon_action(
                format!("song-like-{}", index),
                IconName::Heart,
                if liked { p.like } else { p.soft },
                rgba(0xFFFFFF14),
                cx,
                move |this, cx| this.toggle_like(&key_for_like, cx),
            ))
            .child(self.icon_action(
                format!("song-add-{}", index),
                IconName::Plus,
                p.soft,
                rgba(0xFFFFFF14),
                cx,
                move |this, cx| this.add_to_playlist(&key_for_add, cx),
            ));
        // 网易云歌曲增加下载按钮
        if song.path.starts_with("netease://") {
            let song_for_download = song.clone();
            row = row.child(self.icon_action(
                format!("song-download-{}", index),
                IconName::Download,
                p.accent,
                rgba(0x48849626),
                cx,
                move |this, cx| this.download_cloud_song(&song_for_download, cx),
            ));
        }
        match playlist_mode {
            RowMode::Playlist(id) => {
                let remove_id = id.clone();
                let remove_key = song.path.clone();
                row = row.child(self.icon_action(
                    format!("song-remove-{}", index),
                    IconName::Trash,
                    p.soft,
                    rgba(0xE5484D26),
                    cx,
                    move |this, cx| this.remove_from_playlist(remove_id.clone(), &remove_key, cx),
                ));
            }
            RowMode::Queue => {
                let remove_key = song.path.clone();
                row = row.child(self.icon_action(
                    format!("song-dequeue-{}", index),
                    IconName::X,
                    p.soft,
                    rgba(0xFFFFFF14),
                    cx,
                    move |this, cx| this.remove_from_queue(&remove_key, cx),
                ));
            }
            RowMode::Normal => {}
        }
        row.into_any_element()
    }

    fn song_rows(
        &self,
        songs: Vec<&Song>,
        mode: RowMode,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let queue = songs
            .iter()
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        songs
            .into_iter()
            .enumerate()
            .map(|(index, song)| self.song_row(song, index, queue.clone(), mode.clone(), cx))
            .collect()
    }

    fn song_list(&self, songs: Vec<&Song>, mode: RowMode, cx: &mut Context<Self>) -> AnyElement {
        if songs.is_empty() {
            return self.empty_tip("这里还没有歌曲", "选择音乐文件夹，扫描本地曲库");
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .children(self.song_rows(songs, mode, cx))
            .into_any_element()
    }

    fn song_tile(
        &self,
        song: &Song,
        id: String,
        queue: Vec<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let active = self.current_key.as_deref() == Some(song.path.as_str());
        let playing = active && self.playing && !self.paused;
        let key = song.path.clone();
        let group = format!("{}-group", id);
        let hover_group = group.clone();
        div()
            .id(id)
            .group(group)
            .w(px(152.0))
            .p(px(9.0))
            .rounded(px(14.0))
            .bg(if active { p.accent_dim } else { p.card })
            .border(px(1.0))
            .border_color(if active { p.accent_dim } else { p.border })
            .flex()
            .flex_col()
            .gap(px(7.0))
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF11)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.play_key(key.clone(), queue.clone(), cx)
            }))
            .child(
                div()
                    .relative()
                    .child(self.cover(Some(song), 134.0))
                    .child(if active {
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .w(px(134.0))
                            .h(px(134.0))
                            .rounded(px(10.0))
                            .bg(rgba(0x000000A6))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(glyph(
                                if playing {
                                    IconName::AudioLines
                                } else {
                                    IconName::Pause
                                },
                                30.0,
                                p.accent,
                            ))
                            .into_any_element()
                    } else {
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .w(px(134.0))
                            .h(px(134.0))
                            .rounded(px(10.0))
                            .bg(rgba(0x0000008C))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(hover_group, |style| style.opacity(1.0))
                            .child(glyph(IconName::CirclePlay, 32.0, rgba(0xFFFFFFFF)))
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if active { p.accent } else { p.text })
                    .overflow_hidden()
                    .child(song.title.clone()),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(p.muted)
                    .overflow_hidden()
                    .child(song.artist.clone()),
            )
            .into_any_element()
    }

    fn rec_tile(
        &self,
        rec: &Recommendation,
        id: String,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let cover_size = width - 20.0;
        let first = rec.songs.first().and_then(|key| self.data.song(key));
        let songs = rec.songs.clone();
        let group = format!("{}-group", id);
        let hover_group = group.clone();
        div()
            .id(id)
            .group(group)
            .w(px(width))
            .p(px(10.0))
            .rounded(px(14.0))
            .bg(p.card)
            .border(px(1.0))
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF11)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(first) = songs.first() {
                    let queue = songs.clone();
                    this.play_key(first.clone(), queue, cx);
                }
            }))
            .child(
                div()
                    .relative()
                    .child(self.cover(first, cover_size))
                    .child(
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .w(px(cover_size))
                            .h(px(cover_size))
                            .rounded(px(10.0))
                            .bg(rgba(0x0000008C))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(hover_group, |style| style.opacity(1.0))
                            .child(glyph(IconName::CirclePlay, 36.0, rgba(0xFFFFFFFF))),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .overflow_hidden()
                    .child(rec.title.clone()),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(p.muted)
                    .overflow_hidden()
                    .child(rec.subtitle.clone()),
            )
            .into_any_element()
    }

    fn metric(&self, label: &str, value: String, hint: &str) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .flex_1()
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(p.card)
            .border(px(1.0))
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(px(20.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(value),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(p.muted)
                    .child(label.to_string()),
            )
            .child(
                div()
                    .text_size(px(9.0))
                    .text_color(p.soft)
                    .child(hint.to_string()),
            )
            .into_any_element()
    }

    fn render_home_section_head(&self, title: &str, actions: Vec<AnyElement>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(17.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(title.to_string()),
            )
            .child(div().flex().items_center().gap(px(4.0)).children(actions))
            .into_any_element()
    }

    fn render_home_quick_card(
        &self,
        id: &str,
        tag: &str,
        title: &str,
        desc: &str,
        icon: IconName,
        from: u32,
        to: u32,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        div()
            .id(id.to_string())
            .flex_1()
            .min_w(px(0.0))
            .h(px(116.0))
            .p(px(15.0))
            .rounded(px(16.0))
            .border(px(1.0))
            .border_color(rgba(0xFFFFFF1A))
            .bg(linear_gradient(
                120.0,
                linear_color_stop(rgba(from), 0.0),
                linear_color_stop(rgba(to), 1.0),
            ))
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .cursor_pointer()
            .hover(move |style| style.border_color(rgba(0xFFFFFF3D)))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(
                div()
                    .absolute()
                    .top(px(-48.0))
                    .right(px(-30.0))
                    .w(px(132.0))
                    .h(px(132.0))
                    .rounded_full()
                    .bg(rgba(0xFFFFFF14)),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgba(0xFFFFFFC7))
                            .child(tag.to_string()),
                    )
                    .child(
                        div()
                            .w(px(28.0))
                            .h(px(28.0))
                            .rounded_full()
                            .bg(rgba(0xFFFFFF1F))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(glyph(icon, 14.0, rgba(0xFFFFFFFF))),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgba(0xFFFFFFFF))
                            .overflow_hidden()
                            .child(title.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgba(0xFFFFFFB8))
                            .overflow_hidden()
                            .child(desc.to_string()),
                    ),
            )
            .into_any_element()
    }

    fn render_home_song_card(
        &self,
        song: &Song,
        id: String,
        queue: Vec<String>,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let key = song.path.clone();
        let group = format!("{}-group", id);
        let hover_group = group.clone();
        div()
            .id(id)
            .group(group)
            .w(px(width))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.play_key(key.clone(), queue.clone(), cx)
            }))
            .child(
                div()
                    .relative()
                    .w(px(width))
                    .h(px(width))
                    .child(self.cover(Some(song), width))
                    .child(
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .w(px(width))
                            .h(px(width))
                            .rounded(px(10.0))
                            .bg(rgba(0x00000059))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(hover_group, |style| style.opacity(1.0))
                            .child(glyph(IconName::CirclePlay, 26.0, rgba(0xFFFFFFFF))),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .overflow_hidden()
                    .child(song.title.clone()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .overflow_hidden()
                    .child(song.artist.clone()),
            )
            .into_any_element()
    }

    fn render_home_greeting(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let now = chrono::Local::now();
        let hour = now.hour();
        let (greet, greet_sub) = if hour < 12 {
            ("早上好", "用一首歌开启今天。")
        } else if hour < 18 {
            ("下午好", "给工作加点背景音。")
        } else {
            ("晚上好", "把灯调暗一点，让房间只剩音乐。")
        };
        let nickname = self.data.settings.ne_nickname.trim();
        let title = if nickname.is_empty() {
            greet.to_string()
        } else {
            format!("{}，{}", greet, nickname)
        };
        let weekday = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
            [now.weekday().num_days_from_monday() as usize];
        let date_text = format!(
            "{}年{}月{}日 · 星期{}",
            now.year(),
            now.month(),
            now.day(),
            weekday.trim_start_matches('周')
        );
        div()
            .w_full()
            .flex()
            .items_end()
            .justify_between()
            .gap(px(16.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(26.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted)
                            .child(greet_sub.to_string()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.soft)
                            .child(date_text),
                    )
                    .child(
                        Button::new("home-greeting-play")
                            .ghost()
                            .small()
                            .label("播放全部")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let keys = this
                                    .data
                                    .songs
                                    .iter()
                                    .map(|song| song.path.clone())
                                    .collect::<Vec<_>>();
                                this.play_keys(keys, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_home_carousel(&self, cx: &mut Context<Self>) -> AnyElement {
        let daily = self.render_home_quick_card(
            "home-quick-daily",
            "每日精选",
            "每日推荐",
            "根据你的口味，每天更新",
            IconName::Sparkles,
            0x3B1D63FF,
            0x6D28D9FF,
            cx,
            |this, cx| {
                if this.ne_daily_tracks.is_empty() {
                    if this.data.settings.ne_cookie.trim().is_empty() {
                        this.settings_tab = 8;
                        this.set_page(Page::Settings, cx);
                    } else {
                        this.ne_load_daily_recommend(cx);
                    }
                } else {
                    let songs = this.ne_daily_tracks.clone();
                    let keys = songs
                        .iter()
                        .map(|song| song.path.clone())
                        .collect::<Vec<_>>();
                    for song in songs {
                        if !this.cloud_songs.iter().any(|item| item.path == song.path) {
                            this.cloud_songs.push(song);
                        }
                    }
                    this.play_keys(keys, cx);
                }
            },
        );
        let fm = self.render_home_quick_card(
            "home-quick-fm",
            "无限漫游",
            "私人 FM",
            "永不重复的个人电台",
            IconName::Radio,
            0x14532DFF,
            0x0F766EFF,
            cx,
            |this, cx| {
                if !this.ne_fm_tracks.is_empty() {
                    let songs = this.ne_fm_tracks.clone();
                    let keys = songs
                        .iter()
                        .map(|song| song.path.clone())
                        .collect::<Vec<_>>();
                    for song in songs {
                        if !this.cloud_songs.iter().any(|item| item.path == song.path) {
                            this.cloud_songs.push(song);
                        }
                    }
                    this.play_keys(keys, cx);
                } else if !this.data.settings.ne_cookie.trim().is_empty() {
                    this.ne_load_personal_fm(cx);
                } else {
                    this.private_fm(cx);
                }
            },
        );
        let liked = self.render_home_quick_card(
            "home-quick-liked",
            "红心收藏",
            "我喜欢的音乐",
            "你标记过的每一首",
            IconName::Heart,
            0x4C1D33FF,
            0xBE185DFF,
            cx,
            |this, cx| this.set_page(Page::Liked, cx),
        );
        let recent = self.render_home_quick_card(
            "home-quick-recent",
            "继续聆听",
            "最近播放",
            "接着上次听到的地方",
            IconName::Clock,
            0x164E63FF,
            0x0E7490FF,
            cx,
            |this, cx| this.set_page(Page::Wall, cx),
        );
        let local = self.render_home_quick_card(
            "home-quick-local",
            "本地曲库",
            "本地音乐",
            "扫描并整理你的收藏",
            IconName::FolderOpen,
            0x3A2A10FF,
            0xA16207FF,
            cx,
            |this, cx| this.set_page(Page::Local, cx),
        );
        div()
            .w_full()
            .flex()
            .gap(px(12.0))
            .children(vec![daily, fm, liked, recent, local])
            .into_any_element()
    }

    fn render_home_recent(&self, cx: &mut Context<Self>) -> AnyElement {
        let recent = self.data.recent_songs(10);
        let queue = recent
            .iter()
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        let cards = recent
            .iter()
            .take(8)
            .enumerate()
            .map(|(index, song)| {
                self.render_home_song_card(
                    song,
                    format!("home-recent-{}", index),
                    queue.clone(),
                    104.0,
                    cx,
                )
            })
            .collect::<Vec<_>>();
        let body: AnyElement = if cards.is_empty() {
            self.empty_tip("还没有最近播放", "先去本地音乐里挑一首吧")
        } else {
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .gap(px(14.0))
                .children(cards)
                .into_any_element()
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.render_home_section_head(
                "最近播放",
                vec![self.link_button("home-recent-all", "查看全部", cx, |this, cx| {
                    this.set_page(Page::Wall, cx)
                })],
            ))
            .child(body)
            .into_any_element()
    }

    fn render_home_stats(&self, cx: &mut Context<Self>) -> AnyElement {
        let weekly_plays: u32 = self.weekly_counts().iter().sum();
        let recent_songs = self.data.recent_songs(1000).len();
        let top_artist = self.top_artist().unwrap_or_else(|| "暂无".to_string());
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.render_home_section_head(
                "听歌统计",
                vec![
                    self.link_button("home-stats-open", "查看报告", cx, |this, cx| {
                        this.settings_tab = 3;
                        this.set_page(Page::Settings, cx);
                    }),
                ],
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .gap(px(10.0))
                    .child(self.metric(
                        "本周播放",
                        format!("{weekly_plays} 次"),
                        "近 7 天",
                    ))
                    .child(self.metric(
                        "最近听过",
                        format!("{recent_songs} 首"),
                        "不重复曲目",
                    ))
                    .child(self.metric("常听歌手", top_artist, "近 7 天"))
                    .child(self.metric(
                        "本地曲库",
                        format!("{} 首", self.data.songs.len()),
                        "已扫描歌曲",
                    )),
            )
            .into_any_element()
    }

    fn render_home_daily(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let tracks = &self.ne_daily_tracks;
        let queue = tracks
            .iter()
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        let mut rows = Vec::new();
        for (index, song) in tracks.iter().enumerate() {
            let active = self.current_key.as_deref() == Some(song.path.as_str());
            let key = song.path.clone();
            let song_clone = song.clone();
            let row_queue = queue.clone();
            rows.push(
                div()
                    .id(format!("home-daily-{}", index))
                    .w_full()
                    .h(px(54.0))
                    .px(px(10.0))
                    .rounded(px(10.0))
                    .bg(if active {
                        p.accent_dim
                    } else {
                        rgba(0xFFFFFF05)
                    })
                    .border(px(1.0))
                    .border_color(if active {
                        p.accent_dim
                    } else {
                        rgba(0xFFFFFF08)
                    })
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF0F)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.cloud_songs.iter().any(|item| item.path == key) {
                            this.cloud_songs.push(song_clone.clone());
                        }
                        this.play_key(key.clone(), row_queue.clone(), cx);
                    }))
                    .child(
                        div()
                            .w(px(22.0))
                            .flex()
                            .justify_center()
                            .text_size(px(12.0))
                            .text_color(if active { p.accent } else { p.soft })
                            .child(format!("{}", index + 1)),
                    )
                    .child(self.cover(Some(song), 38.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if active { p.accent } else { p.text })
                                    .overflow_hidden()
                                    .child(song.title.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .overflow_hidden()
                                    .child(if song.artist.is_empty() {
                                        "未知歌手".to_string()
                                    } else {
                                        song.artist.clone()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .w(px(46.0))
                            .flex()
                            .justify_end()
                            .text_size(px(11.0))
                            .text_color(p.soft)
                            .child(song.duration_text()),
                    )
                    .child(glyph(
                        IconName::CirclePlay,
                        17.0,
                        if active { p.accent } else { p.soft },
                    ))
                    .into_any_element(),
            );
        }
        let logged = !self.data.settings.ne_cookie.trim().is_empty();
        let actions = vec![
            self.link_button("home-daily-sync", "同步红心", cx, |this, cx| {
                this.sync_likes(cx)
            }),
            self.link_button("home-daily-fm", "私人 FM", cx, |this, cx| {
                if this.data.settings.ne_cookie.trim().is_empty() {
                    this.private_fm(cx);
                } else {
                    this.ne_load_personal_fm(cx);
                }
            }),
            self.link_button("home-daily-play", "播放全部", cx, |this, cx| {
                let songs = this.ne_daily_tracks.clone();
                let keys = songs
                    .iter()
                    .map(|song| song.path.clone())
                    .collect::<Vec<_>>();
                for song in songs {
                    if !this.cloud_songs.iter().any(|item| item.path == song.path) {
                        this.cloud_songs.push(song);
                    }
                }
                this.play_keys(keys, cx);
            }),
            self.link_button(
                "home-daily-refresh",
                if logged { "刷新" } else { "登录" },
                cx,
                |this, cx| {
                    if this.data.settings.ne_cookie.trim().is_empty() {
                        this.settings_tab = 8;
                        this.set_page(Page::Settings, cx);
                    } else {
                        this.ne_load_daily_recommend(cx);
                    }
                },
            ),
        ];
        let body: AnyElement = if rows.is_empty() {
            self.empty_tip("登录网易云查看每日推荐", "登录后每天为你更新 30 首新歌")
        } else {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(rows)
                .into_any_element()
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.render_home_section_head("每日推荐", actions))
            .child(body)
            .into_any_element()
    }

    fn render_home_playlists(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let playlists = self.data.playlists.clone();
        let recs = self.rotated_recommendations();
        let mut cards = Vec::new();
        if !playlists.is_empty() {
            for (index, playlist) in playlists.iter().take(8).enumerate() {
                let first = playlist.songs.first().and_then(|key| self.data.song(key));
                let pid = playlist.id.clone();
                let name = playlist.name.clone();
                let count = playlist.songs.len();
                cards.push(
                    div()
                        .id(format!("home-playlist-{}", index))
                        .w(px(180.0))
                        .p(px(10.0))
                        .rounded(px(14.0))
                        .bg(p.card)
                        .border(px(1.0))
                        .border_color(p.border)
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(0xFFFFFF11)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_playlist = Some(pid.clone());
                            this.set_page(Page::Collections, cx);
                        }))
                        .child(self.cover(first, 160.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text)
                                .overflow_hidden()
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(p.muted)
                                .child(format!("{} 首歌曲", count)),
                        )
                        .into_any_element(),
                );
            }
        } else {
            cards = recs
                .iter()
                .take(6)
                .enumerate()
                .map(|(index, rec)| {
                    self.rec_tile(rec, format!("home-rec-{}", index), 180.0, cx)
                })
                .collect::<Vec<_>>();
        }
        let body: AnyElement = if cards.is_empty() {
            self.empty_tip("还没有推荐歌单", "扫描本地音乐后会自动生成推荐")
        } else {
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .gap(px(12.0))
                .children(cards)
                .into_any_element()
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.render_home_section_head(
                "推荐歌单",
                vec![
                    self.link_button("home-discover", "发现", cx, |this, cx| {
                        this.set_page(Page::Discover, cx)
                    }),
                    self.ph_button("home-refresh", IconName::RotateCw, cx, |this, cx| {
                        this.refresh_recommend(cx)
                    }),
                ],
            ))
            .child(body)
            .into_any_element()
    }

    fn render_home(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(26.0))
            .child(self.render_home_greeting(cx))
            .child(self.render_home_carousel(cx))
            .child(self.render_home_recent(cx))
            .child(self.render_home_stats(cx))
            .child(self.render_home_daily(cx))
            .child(self.render_home_playlists(cx))
            .into_any_element()
    }

    fn render_wall(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let recent_keys = self
            .data
            .recent_songs(1000)
            .into_iter()
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        let from_history = !recent_keys.is_empty();
        let keys = if from_history {
            recent_keys
        } else {
            self.data
                .songs
                .iter()
                .map(|song| song.path.clone())
                .collect::<Vec<_>>()
        };
        let style = self.data.settings.wall_style.min(2);
        let current = self.current_key.clone();
        let selection = current
            .as_ref()
            .filter(|key| keys.iter().any(|song_key| song_key == *key))
            .map(|key| (key.clone(), style));
        let should_center = selection.is_some()
            && self.wall_auto_scroll_selection.as_ref() != selection.as_ref();
        let mut vertical_anchor = None;
        let mut horizontal_anchor = None;
        if should_center {
            if let Some(selection) = selection {
                let anchor = ScrollAnchor::for_handle(self.wall_scroll.clone());
                anchor.scroll_to(window, cx);
                vertical_anchor = Some(anchor);
                if style == 2 {
                    let anchor = ScrollAnchor::for_handle(self.wall_film_scroll.clone());
                    anchor.scroll_to(window, cx);
                    horizontal_anchor = Some(anchor);
                }
                self.wall_auto_scroll_selection = Some(selection);
            }
        }
        let viewport_height = self.wall_scroll.bounds().size.height;
        let viewport_width = self.wall_scroll.bounds().size.width;
        let songs = keys
            .iter()
            .filter_map(|key| self.song_by_key(key))
            .collect::<Vec<_>>();
        let count = songs.len();

        let mut chips = Vec::new();
        for (index, label) in ["马赛克", "海报", "胶片"].iter().enumerate() {
            let active = style as usize == index;
            chips.push(
                div()
                    .id(format!("wall-chip-{index}"))
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .text_color(if active { p.accent } else { p.muted })
                    .bg(if active { p.accent_dim } else { rgba(0xFFFFFF08) })
                    .border(px(1.0))
                    .border_color(if active { p.accent_dim } else { p.border })
                    .hover(move |style| style.bg(rgba(0xFFFFFF16)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_wall_style(index as u8, cx)
                    }))
                    .child((*label).to_string())
                    .into_any_element(),
            );
        }

        let head = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(glyph(IconName::List, 17.0, p.accent))
                    .child(
                        div()
                            .text_size(px(17.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("音乐墙"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(if from_history {
                                format!("{count} 首 · 最近播放")
                            } else {
                                format!("{count} 首 · 本地曲库")
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .children(chips)
                    .child(self.setting_action_button(
                        "wall-play-all",
                        "播放全部",
                        cx,
                        {
                            let queue = keys.clone();
                            move |this, cx| this.play_keys(queue.clone(), cx)
                        },
                    )),
            );

        let body = if songs.is_empty() {
            self.empty_tip(
                "还没有可展示的封面",
                "先在「本地音乐」选择曲库文件夹，或开始播放一首歌",
            )
        } else {
            match style {
                1 => self.wall_posters(
                    &songs,
                    &keys,
                    &current,
                    vertical_anchor.as_ref(),
                    viewport_height,
                    cx,
                ),
                2 => self.wall_film(
                    &songs,
                    &keys,
                    &current,
                    vertical_anchor.as_ref(),
                    horizontal_anchor.as_ref(),
                    viewport_height,
                    viewport_width,
                    cx,
                ),
                _ => self.wall_mosaic(
                    &songs,
                    &keys,
                    &current,
                    vertical_anchor.as_ref(),
                    viewport_height,
                    cx,
                ),
            }
        };
        let body = div()
            .id(format!("wall-transition-{}", self.wall_style_generation))
            .w_full()
            .child(body)
            .with_animation(
                format!("wall-fade-{}", self.wall_style_generation),
                Animation::new(Duration::from_millis(220))
                    .with_easing(|t| 1.0 - (1.0 - t).powi(3))
                    .with_max_fps(30.0),
                |element, progress| element.opacity(0.82 + 0.18 * progress),
            )
            .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(head)
            .child(body)
            .into_any_element()
    }

    /// 马赛克封面墙：密排方形封面，点击播放。
    fn wall_mosaic(
        &self,
        songs: &[&Song],
        queue: &[String],
        current: &Option<String>,
        scroll_anchor: Option<&ScrollAnchor>,
        viewport_height: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut tiles = Vec::new();
        for (index, song) in songs.iter().enumerate() {
            let active = current.as_deref() == Some(song.path.as_str());
            let key = song.path.clone();
            let row = queue.to_vec();
            let size = [116.0, 144.0, 188.0, 128.0, 160.0, 116.0, 136.0, 176.0]
                [index % 8];
            let mut cover = div()
                .relative()
                .w(px(size))
                .h(px(size))
                .child(self.cover(Some(song), size))
                .child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .w(px(size))
                        .h(px(size))
                        .rounded(px(10.0))
                        .border(px(if active { 2.0 } else { 1.0 }))
                        .border_color(if active {
                            p.accent
                        } else {
                            rgba(0xFFFFFF12)
                        }),
                );
            if active {
                if let Some(anchor) = scroll_anchor {
                    cover = cover.child(
                        div()
                            .id(format!("wall-mosaic-anchor-{index}"))
                            .absolute()
                            .top(px(size / 2.0) - viewport_height / 2.0)
                            .left(px(0.0))
                            .w(px(0.0))
                            .h(px(0.0))
                            .anchor_scroll(Some(anchor.clone())),
                    );
                }
            }
            tiles.push(
                div()
                    .id(format!("mosaic-tile-{index}"))
                    .w(px(size))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.play_key(key.clone(), row.clone(), cx)
                    }))
                    .child(cover)
            );
        }
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .children(tiles)
            .into_any_element()
    }

    /// 海报墙：竖版海报横向滚动，悬停显示歌名。
    fn wall_posters(
        &self,
        songs: &[&Song],
        queue: &[String],
        current: &Option<String>,
        scroll_anchor: Option<&ScrollAnchor>,
        viewport_height: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut cards = Vec::new();
        for (index, song) in songs.iter().enumerate() {
            let active = current.as_deref() == Some(song.path.as_str());
            let key = song.path.clone();
            let row = queue.to_vec();
            let mut poster = div()
                .relative()
                .w(px(152.0))
                .h(px(204.0))
                .child(if let Some(cover) = song.cover.clone() {
                    img(PathBuf::from(cover))
                        .w(px(152.0))
                        .h(px(204.0))
                        .rounded(px(12.0))
                        .object_fit(ObjectFit::Cover)
                        .into_any_element()
                } else {
                    div()
                        .w(px(152.0))
                        .h(px(204.0))
                        .rounded(px(12.0))
                        .bg(cover_color(&song.path))
                        .into_any_element()
                })
                .child(
                    div()
                        .absolute()
                        .bottom(px(0.0))
                        .left(px(0.0))
                        .w(px(152.0))
                        .px(px(9.0))
                        .pt(px(22.0))
                        .pb(px(8.0))
                        .rounded_b(px(12.0))
                        .bg(rgba(0x00000099))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgba(0xFFFFFFEC))
                                .child(ellipsis(&song.title, 11)),
                        )
                        .child(
                            div()
                                .text_size(px(9.0))
                                .text_color(rgba(0xFFFFFFA8))
                                .child(ellipsis(&song.artist, 13)),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .w(px(152.0))
                        .h(px(204.0))
                        .rounded(px(12.0))
                        .border(px(if active { 2.0 } else { 1.0 }))
                        .border_color(if active {
                            p.accent
                        } else {
                            rgba(0xFFFFFF10)
                        }),
                );
            if active {
                if let Some(anchor) = scroll_anchor {
                    poster = poster.child(
                        div()
                            .id(format!("wall-poster-anchor-{index}"))
                            .absolute()
                            .top(px(102.0) - viewport_height / 2.0)
                            .left(px(0.0))
                            .w(px(0.0))
                            .h(px(0.0))
                            .anchor_scroll(Some(anchor.clone())),
                    );
                }
            }
            cards.push(
                div()
                    .id(format!("poster-card-{index}"))
                    .w(px(152.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.play_key(key.clone(), row.clone(), cx)
                    }))
                    .child(poster),
            );
        }
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(14.0))
            .children(cards)
            .into_any_element()
    }

    /// 胶片墙：胶片帧横向排列，上下带齿孔装饰。
    fn wall_film(
        &self,
        songs: &[&Song],
        queue: &[String],
        current: &Option<String>,
        vertical_anchor: Option<&ScrollAnchor>,
        horizontal_anchor: Option<&ScrollAnchor>,
        viewport_height: Pixels,
        viewport_width: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut frames = Vec::new();
        for (index, song) in songs.iter().enumerate() {
            let active = current.as_deref() == Some(song.path.as_str());
            let key = song.path.clone();
            let row = queue.to_vec();
            let mut cover = div()
                .relative()
                .w(px(174.0))
                .h(px(144.0))
                .flex()
                .items_center()
                .justify_center()
                .child(self.cover(Some(song), 138.0));
            if active {
                if let Some(anchor) = vertical_anchor {
                    cover = cover.child(
                        div()
                            .id(format!("wall-film-v-anchor-{index}"))
                            .absolute()
                            .top(px(72.0) - viewport_height / 2.0)
                            .left(px(0.0))
                            .w(px(0.0))
                            .h(px(0.0))
                            .anchor_scroll(Some(anchor.clone())),
                    );
                }
                if let Some(anchor) = horizontal_anchor {
                    cover = cover.child(
                        div()
                            .id(format!("wall-film-h-anchor-{index}"))
                            .absolute()
                            .top(px(0.0))
                            .left(px(87.0) - viewport_width / 2.0)
                            .w(px(0.0))
                            .h(px(0.0))
                            .anchor_scroll(Some(anchor.clone())),
                    );
                }
            }
            frames.push(
                div()
                    .id(format!("film-frame-{index}"))
                    .w(px(190.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgba(0xFFFFFF08))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.play_key(key.clone(), row.clone(), cx)
                    }))
                    .child(cover)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(if active { p.accent } else { p.soft })
                                    .child(ellipsis(&song.title, 9)),
                            )
                            .child(
                                div()
                                    .text_size(px(8.5))
                                    .text_color(p.muted)
                                    .child(format!("{:02}", index + 1)),
                            ),
                    ),
            );
        }
        let holes = || {
            div()
                .w_full()
                .flex()
                .gap(px(12.0))
                .children(
                    (0..56)
                        .map(|_| {
                            div()
                                .w(px(10.0))
                                .h(px(8.0))
                                .flex_shrink_0()
                                .rounded(px(2.0))
                                .bg(rgba(0xFFFFFF16))
                                .into_any_element()
                        })
                        .collect::<Vec<_>>(),
                )
                .into_any_element()
        };
        div()
            .id("film-wall")
            .w_full()
            .p(px(10.0))
            .rounded(px(14.0))
            .bg(rgba(0x0B0C12F2))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(holes())
            .child(
                div()
                    .id("film-strip")
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .overflow_x_scroll()
                    .track_scroll(&self.wall_film_scroll)
                    .children(frames),
            )
            .child(holes())
            .into_any_element()
    }

    /// 搜索页分段切换：原版 .search-mode-switch / .search-mode-btn。
    fn segment_button(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        active: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .px(px(15.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .text_size(px(11.5))
            .text_color(if active { p.text } else { p.muted })
            .bg(if active {
                rgba(0xFFFFFF24)
            } else {
                rgba(0x00000000)
            })
            .hover(move |style| style.bg(rgba(0xFFFFFF12)))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(label.to_string())
            .into_any_element()
    }

    /// 圆角胶囊标签页：原版 .search-tab / .discover-tab。
    fn tab_pill(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        active: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .px(px(16.0))
            .py(px(6.0))
            .rounded_full()
            .cursor_pointer()
            .text_size(px(11.5))
            .text_color(if active { p.text } else { p.muted })
            .bg(if active {
                rgba(0xFFFFFF24)
            } else {
                rgba(0x00000000)
            })
            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(label.to_string())
            .into_any_element()
    }

    /// 在线歌单封面占位：原版封面为网络大图，轻量版用色块 + 首字兜底。
    fn cloud_artwork(&self, seed: &str, label: &str, size: f32) -> AnyElement {
        let color = cover_color(seed);
        let initial = label
            .chars()
            .next()
            .map(|ch| ch.to_string())
            .unwrap_or_else(|| "♪".to_string());
        div()
            .w(px(size))
            .h(px(size))
            .rounded(px(10.0))
            .bg(color)
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((size * 0.30).max(13.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(rgba(0xFFFFFFD1))
            .child(initial)
            .into_any_element()
    }

    /// 发现页「推荐歌单」卡：复刻原版 .toplist-card。
    fn discover_rec_card(
        &self,
        rec: &Recommendation,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let first = rec.songs.first().and_then(|key| self.data.song(key));
        let songs = rec.songs.clone();
        let count = rec.songs.len();
        let group = format!("discover-rec-{}-group", index);
        let hover_group = group.clone();
        let mut lines = Vec::new();
        let mut line_no = 0;
        for key in rec.songs.iter().take(3) {
            if let Some(song) = self.data.song(key) {
                line_no += 1;
                lines.push(
                    div()
                        .w_full()
                        .text_size(px(9.5))
                        .text_color(p.muted)
                        .overflow_hidden()
                        .child(format!("{line_no}. {}", song.title))
                        .into_any_element(),
                );
            }
        }
        div()
            .id(format!("discover-rec-{}", index))
            .group(group)
            .w(px(180.0))
            .rounded(px(14.0))
            .overflow_hidden()
            .bg(p.card)
            .border(px(1.0))
            .border_color(p.border)
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF12)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(key) = songs.first() {
                    let queue = songs.clone();
                    this.play_key(key.clone(), queue, cx);
                }
            }))
            .child(
                div()
                    .relative()
                    .child(self.cover(first, 180.0))
                    .child(
                        div()
                            .absolute()
                            .top(px(8.0))
                            .right(px(8.0))
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(rgba(0x00000073))
                            .text_size(px(9.0))
                            .text_color(rgba(0xFFFFFFD9))
                            .child(format!("{} 首", count)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .w(px(180.0))
                            .h(px(180.0))
                            .rounded(px(10.0))
                            .bg(rgba(0x0000008C))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(hover_group, |style| style.opacity(1.0))
                            .child(glyph(IconName::CirclePlay, 34.0, rgba(0xFFFFFFFF))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .w_full()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .overflow_hidden()
                            .child(rec.title.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_size(px(9.5))
                            .text_color(p.muted)
                            .overflow_hidden()
                            .child(rec.subtitle.clone()),
                    )
                    .children(lines),
            )
            .into_any_element()
    }

    /// 发现页「排行榜」卡：复刻原版 .toplist-card（封面 + 播放量 + 名称 + 更新频率）。
    fn discover_toplist_card(
        &self,
        playlist: &crate::netease::CloudPlaylist,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let name = playlist.name.clone();
        let count = playlist.count;
        let play_count = playlist.play_count;
        let freq = playlist.update_frequency.clone();
        let open_id = playlist.id.clone();
        let open_name = name.clone();
        let mut lines = Vec::new();
        if count > 0 {
            lines.push(
                div()
                    .w_full()
                    .text_size(px(9.5))
                    .text_color(p.muted)
                    .overflow_hidden()
                    .child(format!("{count} 首歌曲"))
                    .into_any_element(),
            );
        }
        if play_count > 0 {
            lines.push(
                div()
                    .w_full()
                    .text_size(px(9.5))
                    .text_color(p.muted)
                    .overflow_hidden()
                    .child(format!("{} 次播放", format_play_count(play_count)))
                    .into_any_element(),
            );
        }
        div()
            .id(format!("discover-toplist-{}", index))
            .w(px(180.0))
            .rounded(px(14.0))
            .overflow_hidden()
            .bg(p.card)
            .border(px(1.0))
            .border_color(p.border)
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF12)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_cloud_playlist(open_id.clone(), open_name.clone(), cx);
            }))
            .child(
                div()
                    .relative()
                    .child(self.cloud_artwork(&name, &name, 180.0))
                    .child(
                        div()
                            .absolute()
                            .top(px(8.0))
                            .right(px(8.0))
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(rgba(0x00000073))
                            .text_size(px(9.0))
                            .text_color(rgba(0xFFFFFFD9))
                            .child(format!("▶ {}", format_play_count(play_count))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .w_full()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .overflow_hidden()
                            .child(name),
                    )
                    .children(lines)
                    .child(if freq.is_empty() {
                        div().into_any_element()
                    } else {
                        div()
                            .mt(px(2.0))
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(p.accent_dim)
                            .text_size(px(9.0))
                            .text_color(p.accent)
                            .child(freq)
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }

    fn render_search(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let query = self.search_query.trim().to_string();
        let songs = if self.search_source == SearchSource::Semantic {
            self.semantic_results
                .iter()
                .filter_map(|key| self.data.song(key))
                .collect::<Vec<_>>()
        } else {
            self.data.search_songs(&query)
        };
        let is_semantic = self.search_source == SearchSource::Semantic;
        let is_cloud = self.search_source.is_netease();
        let is_online = self.search_source.is_online();

        // ---- 搜索历史 chips（非网易云模式） ----
        let mut history_chips = Vec::new();
        for (index, term) in self.data.settings.search_history.iter().take(10).enumerate() {
            let term_click = term.clone();
            history_chips.push(
                div()
                    .id(format!("search-history-{}", index))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(7.0))
                    .bg(p.card)
                    .border(px(1.0))
                    .border_color(p.border)
                    .text_size(px(10.5))
                    .text_color(p.muted)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF11)).text_color(p.accent))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_search(term_click.clone(), window, cx)
                    }))
                    .child(term.clone())
                    .into_any_element(),
            );
        }

        // ---- 网易云热搜 chips ----
        let mut hot_chips = Vec::new();
        for (index, term) in self.cloud_hot.iter().take(15).enumerate() {
            let term_click = term.clone();
            hot_chips.push(
                div()
                    .id(format!("search-hot-{}", index))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(7.0))
                    .bg(p.accent_dim)
                    .text_size(px(10.5))
                    .text_color(p.accent)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF1A)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_search(term_click.clone(), window, cx)
                    }))
                    .child(term.clone())
                    .into_any_element(),
            );
        }

        // ---- 搜索建议列表 ----
        let mut suggest_items = Vec::new();
        if is_cloud && !self.cloud_suggest.is_empty() {
            for (index, term) in self.cloud_suggest.iter().take(8).enumerate() {
                let term_click = term.clone();
                suggest_items.push(
                    div()
                        .id(format!("search-suggest-{}", index))
                        .w_full()
                        .px(px(10.0))
                        .py(px(6.0))
                        .text_size(px(11.5))
                        .text_color(p.text)
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(0xFFFFFF0D)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_search(term_click.clone(), window, cx)
                        }))
                        .child(term.clone())
                        .into_any_element(),
                );
            }
        }

        // ---- 本地歌单搜索卡片 ----
        let playlists = self.data.search_playlists(&query);
        let mut playlist_cards = Vec::new();
        for (index, playlist) in playlists.iter().take(12).enumerate() {
            let id = playlist.id.clone();
            let name = playlist.name.clone();
            let count = playlist.songs.len();
            let open_id = id.clone();
            playlist_cards.push(
                div()
                    .id(format!("search-playlist-{}", index))
                    .w(px(220.0))
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(p.card)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .hover(move |style| style.bg(rgba(0xFFFFFF0F)))
                    .child(
                        div()
                            .w(px(34.0))
                            .h(px(34.0))
                            .rounded(px(10.0))
                            .bg(p.accent_dim)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(glyph(IconName::Library, 17.0, p.accent)),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.muted)
                            .child(format!("{} 首歌曲", count)),
                    )
                    .child(
                        Button::new(format!("search-open-playlist-{}", index))
                            .ghost()
                            .xsmall()
                            .label("打开歌单")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_playlist(open_id.clone(), cx)
                            })),
                    )
                    .into_any_element(),
            );
        }

        // ---- 网易云在线歌单搜索卡片 ----
        let mut cloud_playlist_cards = Vec::new();
        for (index, pl) in self.cloud_playlists.iter().take(15).enumerate() {
            let id = pl.id.clone();
            let name = pl.name.clone();
            let count = pl.count;
            let open_id = id.clone();
            let open_name = name.clone();
            cloud_playlist_cards.push(
                div()
                    .id(format!("search-cloud-playlist-{}", index))
                    .w(px(220.0))
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(p.card)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .hover(move |style| style.bg(rgba(0xFFFFFF0F)))
                    .child(
                        div()
                            .w(px(34.0))
                            .h(px(34.0))
                            .rounded(px(10.0))
                            .bg(p.accent_dim)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(glyph(IconName::Library, 17.0, p.accent)),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .overflow_hidden()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.muted)
                            .child(format!("{} 首歌曲", count)),
                    )
                    .child(
                        Button::new(format!("search-open-cloud-pl-{}", index))
                            .ghost()
                            .xsmall()
                            .label("打开歌单")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_cloud_playlist(open_id.clone(), open_name.clone(), cx)
                            })),
                    )
                    .into_any_element(),
            );
        }

        // ---- MV 封面网格 ----
        let mut mv_cards = Vec::new();
        for (index, mv) in self.cloud_mvs.iter().take(18).enumerate() {
            let cover_bg = if mv.cover.trim().is_empty() {
                p.accent_dim
            } else {
                p.card
            };
            let child = if mv.cover.trim().is_empty() {
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph(IconName::Play, 22.0, p.accent))
                    .into_any_element()
            } else {
                img(mv.cover.clone())
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            };
            mv_cards.push(
                div()
                    .id(format!("search-mv-{}", index))
                    .w(px(160.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .hover(move |style| style.bg(rgba(0xFFFFFF08)))
                    .child(
                        div()
                            .w(px(160.0))
                            .h(px(90.0))
                            .rounded(px(10.0))
                            .bg(cover_bg)
                            .overflow_hidden()
                            .child(child),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .overflow_hidden()
                            .child(mv.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(p.muted)
                            .overflow_hidden()
                            .child(mv.artist.clone()),
                    )
                    .into_any_element(),
            );
        }

        // ---- body：根据搜索模式 + Tab 切换 ----
        let (body, result_hint) = if is_semantic {
            if query.is_empty() {
                (
                    self.empty_tip(
                        "描述你想听的歌",
                        "例如：适合夜晚开车、轻松一点的英文歌",
                    ),
                    String::new(),
                )
            } else if self.semantic_loading {
                (
                    self.empty_tip(
                        "AI 正在匹配本地曲库…",
                        "搜索描述和曲目元数据会发送到已配置的 API",
                    ),
                    String::new(),
                )
            } else if let Some(error) = &self.search_error {
                (
                    self.empty_tip("语义搜索失败", error),
                    String::new(),
                )
            } else if !self.semantic_submitted {
                (
                    self.empty_tip("准备语义搜索", "按回车或点击「搜索」开始匹配"),
                    String::new(),
                )
            } else if songs.is_empty() {
                (
                    self.empty_tip("没有匹配的歌曲", "换一种场景或氛围描述试试"),
                    String::new(),
                )
            } else {
                let count = songs.len();
                (
                    self.song_list(songs, RowMode::Normal, cx),
                    format!("{count} 首"),
                )
            }
        } else if is_cloud {
            match self.search_tab {
                1 => {
                    if query.is_empty() {
                        (
                            self.empty_tip("搜索网易云歌单", "输入关键词查找在线歌单"),
                            String::new(),
                        )
                    } else if self.cloud_loading > 0 {
                        (
                            self.empty_tip("正在搜索网易云歌单…", "请稍候"),
                            String::new(),
                        )
                    } else if cloud_playlist_cards.is_empty() {
                        (
                            self.empty_tip("没有找到在线歌单", "换个关键词试试，或检查网络"),
                            String::new(),
                        )
                    } else {
                        let n = self.cloud_playlists.len();
                        (
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .gap(px(12.0))
                                .children(cloud_playlist_cards)
                                .into_any_element(),
                            format!("{n} 个歌单"),
                        )
                    }
                }
                2 => {
                    if query.is_empty() {
                        (
                            self.empty_tip("搜索网易云 MV", "输入关键词查找在线 MV"),
                            String::new(),
                        )
                    } else if self.cloud_loading > 0 {
                        (
                            self.empty_tip("正在搜索网易云 MV…", "请稍候"),
                            String::new(),
                        )
                    } else if mv_cards.is_empty() {
                        (
                            self.empty_tip("没有找到 MV", "换个关键词试试，或检查网络"),
                            String::new(),
                        )
                    } else {
                        let n = self.cloud_mvs.len();
                        (
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .gap(px(12.0))
                                .children(mv_cards)
                                .into_any_element(),
                            format!("{n} 个 MV"),
                        )
                    }
                }
                _ => {
                    // 单曲（默认）
                    if query.is_empty() {
                        (
                            self.empty_tip("搜索网易云音乐", "输入歌名、歌手或专辑，联网搜索在线歌曲"),
                            String::new(),
                        )
                    } else if self.cloud_loading > 0 {
                        (
                            self.empty_tip("正在搜索网易云音乐…", "请稍候"),
                            String::new(),
                        )
                    } else if self.cloud_songs.is_empty() {
                        (
                            self.empty_tip("没有找到网易云歌曲", "换个关键词试试，或检查网络"),
                            String::new(),
                        )
                    } else {
                        let n = self.cloud_songs.len();
                        (
                            self.song_list(self.cloud_songs.iter().collect(), RowMode::Normal, cx),
                            format!("{n} 首"),
                        )
                    }
                }
            }
        } else if is_online {
            // 汽水音乐 / B 站只产出单曲结果
            let label = self.search_source.label();
            if self.search_tab != 0 {
                (
                    self.empty_tip(&format!("{label}只有单曲结果"), "切回「单曲」继续"),
                    String::new(),
                )
            } else if query.is_empty() {
                (
                    self.empty_tip(&format!("搜索{label}"), self.search_source.hint()),
                    String::new(),
                )
            } else if self.cloud_loading > 0 {
                (
                    self.empty_tip(&format!("正在搜索{label}…"), "请稍候"),
                    String::new(),
                )
            } else if let Some(error) = &self.search_error {
                (
                    self.empty_tip(&format!("{label}搜索失败"), error),
                    String::new(),
                )
            } else if self.cloud_songs.is_empty() {
                (
                    self.empty_tip(&format!("没有找到{label}结果"), "换个关键词试试，或检查网络"),
                    String::new(),
                )
            } else {
                let n = self.cloud_songs.len();
                (
                    self.song_list(self.cloud_songs.iter().collect(), RowMode::Normal, cx),
                    format!("{n} 首"),
                )
            }
        } else {
            match self.search_tab {
                1 => {
                    if query.is_empty() {
                        (
                            self.empty_tip("搜索歌单", "输入关键词查找本地歌单"),
                            String::new(),
                        )
                    } else if playlist_cards.is_empty() {
                        (
                            self.empty_tip("没有匹配的歌单", "换个关键词试试"),
                            String::new(),
                        )
                    } else {
                        (
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .gap(px(12.0))
                                .children(playlist_cards)
                                .into_any_element(),
                            format!("{} 个歌单", playlists.len()),
                        )
                    }
                }
                2 => (
                    self.empty_tip("MV 播放需要在线能力", "轻量版只保留本地音乐播放"),
                    String::new(),
                ),
                _ => {
                    if query.is_empty() {
                        (
                            self.empty_tip("输入关键词开始搜索", "支持歌曲名、歌手、专辑和歌单名称"),
                            String::new(),
                        )
                    } else {
                        let n = songs.len();
                        (
                            self.song_list(songs, RowMode::Normal, cx),
                            format!("{n} 首"),
                        )
                    }
                }
            }
        };

        // ---- 网易云模式：Tab 切换触发对应搜索 ----
        let trigger_search_on_tab_switch = |this: &mut Self, cx: &mut Context<Self>| {
            let q = this.search_query.trim().to_string();
            if q.is_empty() {
                cx.notify();
                return;
            }
            match this.search_tab {
                1 => this.start_cloud_playlist_search(q, cx),
                2 => this.start_cloud_mv_search(q, cx),
                _ => this.start_search(q, cx),
            }
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(1000.0))
                                    .h(px(48.0))
                                    .px(px(16.0))
                                    .rounded(px(10.0))
                                    .bg(rgba(0xFFFFFF14))
                                    .border(px(1.0))
                                    .border_color(rgba(0xFFFFFF1F))
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(glyph(IconName::Search, 17.0, p.muted))
                                    .child(
                                        Input::new(&self.search_input)
                                            .appearance(false)
                                            .flex_1(),
                                    )
                                    .child(
                                        Button::new("search-go")
                                            .ghost()
                                            .small()
                                            .label("搜索")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let term = this.search_query.trim().to_string();
                                                this.apply_search(term, window, cx);
                                            })),
                                    ),
                            ),
                    )
                    // --- 搜索来源切换：本地 / AI / 网易云 / 汽水 / B 站 ---
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.0))
                                    .p(px(3.0))
                                    .rounded(px(10.0))
                                    .bg(rgba(0xFFFFFF0E))
                                    .border(px(1.0))
                                    .border_color(rgba(0xFFFFFF17))
                                    .children(SearchSource::ALL.iter().map(|source| {
                                        let source = *source;
                                        self.segment_button(
                                            source.id(),
                                            source.label(),
                                            self.search_source == source,
                                            cx,
                                            move |this, cx| this.set_search_source(source, cx),
                                        )
                                    })),
                            ),
                    )
                    // --- 搜索建议下拉（网易云模式） ---
                    .child(if is_cloud && !suggest_items.is_empty() {
                        div()
                            .w_full()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .border(px(1.0))
                            .border_color(p.border)
                            .rounded(px(8.0))
                            .children(suggest_items)
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    })
                    // --- 网易云模式显示热搜 / 本地模式显示搜索历史 ---
                    .child(if is_cloud {
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted)
                                            .child("网易云热搜"),
                                    )
                                    .child(self.link_button(
                                        "search-hot-refresh",
                                        "刷新",
                                        cx,
                                        |this, cx| {
                                            this.cloud_hot.clear();
                                            this.load_hot_search(cx);
                                        },
                                    )),
                            )
                            .child(if hot_chips.is_empty() {
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.soft)
                                    .child("热搜加载中…")
                                    .into_any_element()
                            } else {
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(6.0))
                                    .children(hot_chips)
                                    .into_any_element()
                            })
                    } else {
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted)
                                            .child("搜索历史"),
                                    )
                                    .child(self.link_button(
                                        "search-history-clear",
                                        "清空",
                                        cx,
                                        |this, cx| this.clear_search_history(cx),
                                    )),
                            )
                            .child(if history_chips.is_empty() {
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.soft)
                                    .child("还没有搜索记录")
                                    .into_any_element()
                            } else {
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(6.0))
                                    .children(history_chips)
                                    .into_any_element()
                            })
                    }),
            )
            .child(self.page_head(
                "搜索结果",
                if is_semantic {
                    "AI 根据听歌场景和氛围，在本地曲库中进行匹配"
                } else {
                    "输入关键词，按来源搜索本地曲库、网易云、汽水音乐或 B 站"
                },
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(result_hint),
                    )
                    .into_any_element(),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.tab_pill(
                        "search-tab-song".to_string(),
                        "单曲",
                        self.search_tab == 0,
                        cx,
                        move |this, cx| {
                            this.search_tab = 0;
                            if is_cloud {
                                trigger_search_on_tab_switch(this, cx);
                            } else {
                                cx.notify();
                            }
                        },
                    ))
                    .child(self.tab_pill(
                        "search-tab-playlist".to_string(),
                        "歌单",
                        self.search_tab == 1,
                        cx,
                        move |this, cx| {
                            this.search_tab = 1;
                            if is_cloud {
                                trigger_search_on_tab_switch(this, cx);
                            } else {
                                cx.notify();
                            }
                        },
                    ))
                    .child(self.tab_pill(
                        "search-tab-mv".to_string(),
                        "MV",
                        self.search_tab == 2,
                        cx,
                        move |this, cx| {
                            this.search_tab = 2;
                            if is_cloud {
                                trigger_search_on_tab_switch(this, cx);
                            } else {
                                cx.notify();
                            }
                        },
                    )),
            )
            .child(body)
            .into_any_element()
    }

    fn render_liked(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let songs = self.data.liked_songs();
        let count = songs.len();
        let batch_bar = if self.batch_mode {
            div()
                .w_full()
                .p(px(12.0))
                .rounded(px(12.0))
                .bg(p.accent_dim)
                .border(px(1.0))
                .border_color(p.accent_dim)
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.accent)
                        .child("批量管理已开启，可一键清空喜欢的音乐"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            Button::new("liked-unlike-all")
                                .ghost()
                                .xsmall()
                                .label("全部取消喜欢")
                                .on_click(cx.listener(|this, _, _, cx| this.unlike_all(cx))),
                        )
                        .child(
                            Button::new("liked-batch-exit")
                                .ghost()
                                .xsmall()
                                .label("退出批量")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.batch_mode = false;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(self.page_head(
                "我喜欢的音乐",
                "点歌曲卡片上的爱心会收藏到这里",
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(self.ph_button("liked-batch", IconName::ListChecks, cx, |this, cx| {
                        this.batch_mode = !this.batch_mode;
                        cx.notify();
                    }))
                    .child(self.count_badge(format!("{} 首", count)))
                    .into_any_element(),
            ))
            .child(batch_bar)
            .child(if songs.is_empty() {
                self.empty_icon(IconName::Heart, "还没有喜欢的歌曲", "点击红心收藏")
            } else {
                self.song_list(songs, RowMode::Normal, cx)
            })
            .into_any_element()
    }

    fn render_local(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let songs = self.filtered_local();
        let total = self.data.songs.len();
        let count = songs.len();
        let subtitle = if self.data.settings.library_folder.is_empty() {
            format!("共 {} 首", count)
        } else {
            format!("{} · {} 首", self.data.settings.library_folder, count)
        };
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(
                div()
                    .w(px(210.0))
                    .h(px(36.0))
                    .px(px(10.0))
                    .rounded(px(10.0))
                    .bg(rgba(0xFFFFFF0E))
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .child(glyph(IconName::Search, 14.0, p.muted))
                    .child(Input::new(&self.local_input).appearance(false).flex_1()),
            )
            .child(self.chip(
                "local-sort-default".to_string(),
                "默认顺序",
                self.local_sort == 0,
                cx,
                |this, cx| {
                    this.local_sort = 0;
                    cx.notify();
                },
            ))
            .child(self.chip(
                "local-sort-name".to_string(),
                "按歌名",
                self.local_sort == 1,
                cx,
                |this, cx| {
                    this.local_sort = 1;
                    cx.notify();
                },
            ))
            .child(self.chip(
                "local-sort-artist".to_string(),
                "按歌手",
                self.local_sort == 2,
                cx,
                |this, cx| {
                    this.local_sort = 2;
                    cx.notify();
                },
            ))
            .child(
                Button::new("local-pick")
                    .ghost()
                    .small()
                    .label("选择文件夹")
                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
            )
            .child(
                Button::new("local-refresh")
                    .ghost()
                    .small()
                    .label("刷新")
                    .on_click(cx.listener(|this, _, _, cx| this.scan_library(cx))),
            )
            .into_any_element();
        let body: AnyElement = if total == 0 {
            self.empty_state("还没有本地音乐", "点击「选择文件夹」开始扫描", cx)
        } else if count == 0 {
            self.empty_icon(IconName::Search, "没有匹配的歌曲", "换个关键词试试")
        } else {
            // 原版本地列表：序号 / 标题（含专辑） / 时长
            let head = div()
                .w_full()
                .px(px(10.0))
                .pb(px(2.0))
                .flex()
                .items_center()
                .gap(px(12.0))
                .text_size(px(9.5))
                .text_color(p.soft)
                .child(div().w(px(26.0)).flex_shrink_0().child("#"))
                .child(div().w(px(38.0)).flex_shrink_0())
                .child(div().flex_1().min_w(px(0.0)).child("标题 / 专辑"))
                .child(div().w(px(48.0)).flex_shrink_0().flex().justify_end().child("时长"))
                .child(div().w(px(72.0)).flex_shrink_0())
                .into_any_element();
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(head)
                .child(self.song_list(songs, RowMode::Normal, cx))
                .into_any_element()
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(self.page_head("本地音乐", &subtitle, controls))
            .child(body)
            .into_any_element()
    }

    fn render_collections(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let selected = self
            .selected_playlist
            .as_deref()
            .and_then(|id| self.data.playlist(id));

        let body: AnyElement = if self.data.playlists.is_empty() {
            self.empty_icon(IconName::Library, "还没有歌单", "点左下角「+」新建一个歌单")
        } else if let Some(playlist) = selected {
            let id_for_delete = playlist.id.clone();
            let id_for_play = playlist.id.clone();
            let first = playlist
                .songs
                .first()
                .and_then(|key| self.data.song(key));
            let count = playlist.songs.len();
            let can_play = count > 0;
            let songs = playlist
                .songs
                .iter()
                .filter_map(|key| self.data.song(key))
                .collect::<Vec<_>>();
            // 歌单详情头部：原版 .collection-hero
            let hero = div()
                .w_full()
                .p(px(18.0))
                .rounded(px(14.0))
                .bg(p.panel_strong)
                .border(px(1.0))
                .border_color(p.border)
                .flex()
                .items_center()
                .gap(px(16.0))
                .child(self.cover(first, 96.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .text_size(px(20.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text)
                                .overflow_hidden()
                                .child(playlist.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(p.muted)
                                .child("本地歌单 · 收藏你的心动旋律"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.soft)
                                .child(format!("{} 首歌曲", count)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(6.0))
                        .child(self.ph_button(
                            "collection-batch",
                            IconName::ListChecks,
                            cx,
                            |this, cx| {
                                this.batch_mode = !this.batch_mode;
                                cx.notify();
                            },
                        ))
                        .child(
                            Button::new("collection-play")
                                .primary()
                                .small()
                                .label("播放全部")
                                .disabled(!can_play)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let keys = this
                                        .data
                                        .playlist_songs(&id_for_play)
                                        .iter()
                                        .map(|song| song.path.clone())
                                        .collect::<Vec<_>>();
                                    this.play_keys(keys, cx);
                                })),
                        )
                        .child(self.ph_button(
                            "collection-delete",
                            IconName::Trash,
                            cx,
                            move |this, cx| this.delete_playlist(id_for_delete.clone(), cx),
                        )),
                );
            let list: AnyElement = if songs.is_empty() {
                self.empty_icon(
                    IconName::Music,
                    "歌单里还没有歌曲",
                    "在歌曲行点「+」把喜欢的歌加进来",
                )
            } else {
                self.song_list(songs, RowMode::Playlist(playlist.id.clone()), cx)
            };
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(self.link_button(
                    "collection-back",
                    "← 返回歌单列表",
                    cx,
                    |this, cx| {
                        this.selected_playlist = None;
                        cx.notify();
                    },
                ))
                .child(hero)
                .child(list)
                .into_any_element()
        } else {
            // 歌单集合：封面 + 名称 + 歌曲数 的网格卡片
            let cards = self
                .data
                .playlists
                .iter()
                .enumerate()
                .map(|(index, playlist)| {
                    let first = playlist
                        .songs
                        .first()
                        .and_then(|key| self.data.song(key));
                    let id = playlist.id.clone();
                    let name = playlist.name.clone();
                    let count = playlist.songs.len();
                    div()
                        .id(format!("collection-card-{}", index))
                        .w(px(180.0))
                        .p(px(10.0))
                        .rounded(px(14.0))
                        .bg(p.card)
                        .border(px(1.0))
                        .border_color(p.border)
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(0xFFFFFF11)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_playlist(id.clone(), cx)
                        }))
                        .child(self.cover(first, 160.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text)
                                .overflow_hidden()
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(p.muted)
                                .child(format!("{} 首歌曲", count)),
                        )
                        .into_any_element()
                })
                .collect::<Vec<_>>();
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .gap(px(12.0))
                .children(cards)
                .into_any_element()
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(self.page_head(
                "收藏",
                "管理你的本地歌单和收藏歌曲",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(180.0)).child(Input::new(&self.playlist_input).w_full()))
                    .child(
                        Button::new("collection-create")
                            .primary()
                            .small()
                            .label("新建歌单")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_playlist(window, cx)
                            })),
                    )
                    .child(self.count_badge(format!("{} 个歌单", self.data.playlists.len())))
                    .into_any_element(),
            ))
            .child(body)
            .into_any_element()
    }

    fn render_discover(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let recs = self.rotated_recommendations();
        let tabs = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(self.tab_pill(
                "discover-tab-recommend".to_string(),
                "推荐歌单",
                self.discover_tab == 0,
                cx,
                |this, cx| {
                    this.discover_tab = 0;
                    cx.notify();
                },
            ))
            .child(self.tab_pill(
                "discover-tab-toplist".to_string(),
                "排行榜",
                self.discover_tab == 1,
                cx,
                |this, cx| {
                    this.discover_tab = 1;
                    if this.cloud_playlists.is_empty() && this.cloud_loading == 0 {
                        this.load_cloud_toplists(cx);
                    }
                    cx.notify();
                },
            ));

        let body = if self.discover_tab == 0 {
            let cards = recs
                .iter()
                .take(12)
                .enumerate()
                .map(|(index, rec)| self.discover_rec_card(rec, index, cx))
                .collect::<Vec<_>>();
            if cards.is_empty() {
                self.empty_tip("暂无推荐", "扫描本地音乐后自动生成推荐")
            } else {
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .gap(px(16.0))
                    .children(cards)
                    .into_any_element()
            }
        } else {
            if let Some((_, name)) = self.cloud_open.clone() {
                let row_count = self.cloud_songs.len();
                let keys = self
                    .cloud_songs
                    .iter()
                    .map(|song| song.path.clone())
                    .collect::<Vec<_>>();
                let head = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(self.link_button(
                                "discover-cloud-back",
                                "返回",
                                cx,
                                |this, cx| {
                                    this.cloud_open = None;
                                    this.cloud_songs.clear();
                                    cx.notify();
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text)
                                    .child(name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.muted)
                                    .child(format!("{row_count} 首")),
                            ),
                    )
                    .child(
                        Button::new("discover-cloud-play-all")
                            .primary()
                            .small()
                            .label("播放全部")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.play_keys(keys.clone(), cx);
                            })),
                    )
                    .into_any_element();
                let list = if self.cloud_songs.is_empty() {
                    if self.cloud_loading > 0 {
                        self.empty_tip("正在加载歌单…", "请稍候")
                    } else {
                        self.empty_tip("歌单为空", "换一个榜单试试")
                    }
                } else {
                    self.song_list(self.cloud_songs.iter().collect(), RowMode::Normal, cx)
                };
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(head)
                    .child(list)
                    .into_any_element()
            } else if self.cloud_playlists.is_empty() {
                if self.cloud_loading > 0 {
                    self.empty_tip("正在加载网易云榜单…", "请稍候")
                } else {
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(12.0))
                        .child(self.empty_tip("网易云榜单尚未加载", "联网获取飙升榜、热歌榜等榜单"))
                        .child(
                            Button::new("discover-cloud-load")
                                .primary()
                                .small()
                                .label("加载网易云榜单")
                                .on_click(cx.listener(|this, _, _, cx| this.load_cloud_toplists(cx))),
                        )
                        .into_any_element()
                }
            } else {
                let cards = self
                    .cloud_playlists
                    .iter()
                    .take(24)
                    .enumerate()
                    .map(|(index, playlist)| self.discover_toplist_card(playlist, index, cx))
                    .collect::<Vec<_>>();
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .gap(px(16.0))
                    .children(cards)
                    .into_any_element()
            }
        };

        let (title, subtitle) = if self.discover_tab == 0 {
            ("推荐歌单", "根据你的曲库口味推荐")
        } else {
            ("排行榜", "网易云音乐官方榜单")
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(self.page_head(
                title,
                subtitle,
                self.ph_button("discover-refresh", IconName::RotateCw, cx, |this, cx| {
                    this.refresh_recommend(cx)
                }),
            ))
            .child(tabs)
            .child(body)
            .into_any_element()
    }

    /// B 站视频页：黑底大画面 + 一条控件栏，操作对齐系统自带播放器。
    fn render_bili_video(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        // 实际档位优先：请求 4K 但账号只给 720P 时，按钮上要显示真实值
        let quality_now = if self.video_quality_actual > 0 {
            self.video_quality_actual
        } else {
            self.data.settings.bili_quality
        };
        let time = if self.video_scrubbing {
            self.video_scrub
        } else {
            self.position
        };
        let frame = self.video_shown.clone();

        let stage: AnyElement = if let Some(frame) = frame {
            img(ImageSource::Render(frame))
                .w_full()
                .h_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            let (text, color) = if !self.video_error.is_empty() {
                (self.video_error.clone(), p.like)
            } else if self.video_loading {
                ("正在加载视频…".to_string(), p.muted)
            } else {
                ("正在缓冲第一帧…".to_string(), p.muted)
            };
            div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(color)
                .child(text)
                .into_any_element()
        };

        // 画面还留着最后一帧、解码线程却已经停了时，也要把原因显示出来，
        // 否则用户只能看到「画面卡住、声音正常」，完全不知道发生了什么。
        // 重接画面只闪一条很轻的临时提示，接到新帧就自动消失。
        let pill = |message: String, color: Rgba, border: Rgba| -> AnyElement {
            div()
                .absolute()
                .left(px(0.0))
                .right(px(0.0))
                .top(px(72.0))
                .flex()
                .justify_center()
                .child(
                    div()
                        .max_w(px(560.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border)
                        .px(px(14.0))
                        .py(px(8.0))
                        .bg(rgba(0x2A0A0FE6))
                        .text_size(px(12.0))
                        .text_color(color)
                        .child(message),
                )
                .into_any_element()
        };
        let notice = if !self.video_error.is_empty() {
            Some(pill(self.video_error.clone(), p.like, rgba(0xFF6B8126)))
        } else if self.video_recovering {
            Some(pill(
                "画面重新接流中…".to_string(),
                p.muted,
                rgba(0xFFFFFF1A),
            ))
        } else {
            None
        };

        // F9 打开的诊断信息：卡顿时看「预读几帧、领先多少」就能判断是网络断粮
        // 还是显示端的问题。
        let stats = self.video_stats.then(|| {
            let (queued, tail) = self
                .video
                .as_ref()
                .map(|video| video.stats())
                .unwrap_or((0, None));
            let ahead = tail.map(|timestamp| timestamp - self.position).unwrap_or(0.0);
            // 代理侧的水位：请求数多说明解码器在反复问上游，已传字节跟上不上进度
            let proxy = match self.video_source.as_ref() {
                Some(crate::video::VideoSource::Stream(proxy)) => {
                    let (connections, requests, bytes) = proxy.counters();
                    format!(
                        " · 已传 {:.1}MB · 网络 {:.1}MB · 请求 {} · 连接 {}",
                        bytes as f64 / (1024.0 * 1024.0),
                        proxy.buffered() as f64 / (1024.0 * 1024.0),
                        requests,
                        connections
                    )
                }
                _ => String::new(),
            };
            div()
                .absolute()
                .left(px(20.0))
                .bottom(px(76.0))
                .text_size(px(10.0))
                .text_color(p.muted)
                .child(format!(
                    "预读 {queued} 帧 · 领先 {ahead:.2}s · 位置 {:.2}s · 重接 {} 次 · {}{proxy}",
                    self.position,
                    self.video_restarts,
                    crate::bilibili::quality_label(quality_now)
                ))
                .into_any_element()
        });

        let control = |id: String,
                       content: AnyElement,
                       cx: &mut Context<Self>,
                       action: Box<dyn Fn(&mut Self, &mut Window, &mut Context<Self>)>|
         -> AnyElement {
            div()
                .id(id)
                .w(px(34.0))
                .h(px(34.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(rgba(0xFFFFFF1A)))
                .on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
                .child(content)
                .into_any_element()
        };

        let top = div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .w_full()
            .px(px(20.0))
            .py(px(14.0))
            .flex()
            .items_center()
            .gap(px(12.0))
            .bg(rgba(0x08090FD9))
            .child(control(
                "video-back".to_string(),
                glyph(IconName::ChevronLeft, 20.0, p.text),
                cx,
                Box::new(|this, window, cx| this.close_bili_video(window, cx)),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child(self.video_title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(10.0))
                            .text_color(p.muted)
                            .child(if self.video_author.is_empty() {
                                "B站".to_string()
                            } else {
                                self.video_author.clone()
                            }),
                    ),
            );

        // 实际档位优先：请求 4K 但账号只给 720P 时，按钮上要显示真实值
        let quality_now = if self.video_quality_actual > 0 {
            self.video_quality_actual
        } else {
            self.data.settings.bili_quality
        };

        let play_icon = if self.playing && !self.paused {
            IconName::Pause
        } else {
            IconName::Play
        };
        let mute_icon = if self.video_muted || self.data.settings.volume <= 0.001 {
            IconName::VolumeX
        } else {
            IconName::Volume2
        };

        let bar = div()
            .absolute()
            .bottom(px(0.0))
            .left(px(0.0))
            .w_full()
            .px(px(20.0))
            .pt(px(8.0))
            .pb(px(12.0))
            .bg(rgba(0x08090FE0))
            .border_t(px(1.0))
            .border_color(rgba(0xFFFFFF14))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(self.video_bar(
                VideoBarKind::Seek,
                if self.duration > 0.0 {
                    (time / self.duration) as f32
                } else {
                    0.0
                },
                p.accent,
                rgba(0xFFFFFF33),
                cx,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(format!(
                                "{} / {}",
                                data::format_time(time),
                                data::format_time(self.duration)
                            )),
                    )
                    .child(control(
                        "video-back10".to_string(),
                        glyph(IconName::RotateCcw, 17.0, p.soft),
                        cx,
                        Box::new(|this, _, cx| this.seek_video_by(-10.0, cx)),
                    ))
                    .child(
                        div()
                            // 图标随状态切换，id 也一起换，避免复用同一元素时新旧图标叠在一起
                            .id(if self.playing && !self.paused {
                                "video-toggle-playing"
                            } else {
                                "video-toggle-paused"
                            })
                            .w(px(42.0))
                            .h(px(42.0))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .bg(p.accent_dim)
                            .hover(move |style| style.bg(rgba(0xFFFFFF26)))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_play(cx)),
                            )
                            .child(glyph(play_icon, 24.0, p.text)),
                    )
                    .child(control(
                        "video-forward10".to_string(),
                        glyph(IconName::RotateCw, 17.0, p.soft),
                        cx,
                        Box::new(|this, _, cx| this.seek_video_by(10.0, cx)),
                    ))
                    .child(div().flex_1())
                    .child(control(
                        "video-mute".to_string(),
                        glyph(mute_icon, 17.0, p.soft),
                        cx,
                        Box::new(|this, _, cx| this.toggle_video_mute(cx)),
                    ))
                    .child(
                        div().w(px(84.0)).child(self.video_bar(
                            VideoBarKind::Volume,
                            self.data.settings.volume,
                            p.accent,
                            rgba(0xFFFFFF33),
                            cx,
                        )),
                    )
                    .child(
                        div()
                            .id("video-rate")
                            .h(px(28.0))
                            .px(px(9.0))
                            .rounded(px(8.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(11.0))
                            .text_color(p.soft)
                            .hover(move |style| style.bg(rgba(0xFFFFFF1A)))
                            .on_click(cx.listener(|this, _, _, cx| this.cycle_rate(cx)))
                            .child(RATES[self.rate_index].0.to_string()),
                    )
                    .child(
                        // 清晰度：胶囊按钮，点开是向上弹的档位菜单
                        div()
                            .id("video-quality")
                            .h(px(28.0))
                            .px(px(9.0))
                            .rounded(px(8.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(11.0))
                            .text_color(if self.data.settings.bili_quality != quality_now {
                                p.accent
                            } else {
                                p.soft
                            })
                            .hover(move |style| style.bg(rgba(0xFFFFFF1A)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.video_quality_open = !this.video_quality_open;
                                cx.notify();
                            }))
                            .child(crate::bilibili::quality_label(quality_now)),
                    )
                    .child(control(
                        "video-fullscreen".to_string(),
                        glyph(
                            if self.video_fullscreen {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            },
                            17.0,
                            p.soft,
                        ),
                        cx,
                        Box::new(|this, window, cx| {
                            window.toggle_fullscreen();
                            this.video_fullscreen = window.is_fullscreen();
                            cx.notify();
                        }),
                    )),
            );

        // 清晰度菜单：先铺一层全屏透明层（点外面即关），菜单再叠在它上面
        let quality_backdrop = self.video_quality_open.then(|| {
            div()
                .id("quality-backdrop")
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .w_full()
                .h_full()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.video_quality_open = false;
                    cx.notify();
                }))
                .into_any_element()
        });
        let quality_menu = self.video_quality_open.then(|| {
            let current = self.data.settings.bili_quality;
            let accent = p.accent;
            let rows = crate::bilibili::QUALITIES.iter().map(|(qn, label)| {
                let qn = *qn;
                let active = qn == current;
                div()
                    .id(format!("quality-item-{qn}"))
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF1A)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_bili_quality(qn, window, cx)
                    }))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if active { accent } else { p.soft })
                            .child(label.to_string()),
                    )
                    .children(active.then(|| div().w(px(5.0)).h(px(5.0)).rounded_full().bg(accent)))
                    .into_any_element()
            });
            div()
                .absolute()
                .right(px(56.0))
                .bottom(px(72.0))
                .w(px(126.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgba(0xFFFFFF1A))
                .bg(rgba(0x14161FF5))
                .p(px(6.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .children(rows)
                .into_any_element()
        });

        let _ = window;
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .w_full()
            .h_full()
            .bg(rgba(0x05060A))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(stage)
                            .children(notice)
                            .children(stats),
                    )
            )
            .child(top)
            .child(bar)
            .children(quality_backdrop)
            .children(quality_menu)
            .into_any_element()
    }

    fn render_player(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let song = self.current_song();
        let active_line = self.lyrics.index_at(self.lyric_clock());
        let lyric_offset = self.data.settings.lyric_offset;
        // 原版 .lyric-toolbar：右侧垂直悬浮胶囊（36x36 按钮、圆角 14、半透明底）。
        let tool_button = |id: &'static str,
                           content: AnyElement,
                           cx: &mut Context<Self>,
                           action: Box<dyn Fn(&mut Self, &mut Context<Self>)>|
         -> AnyElement {
            div()
                .id(id)
                .w(px(36.0))
                .h(px(36.0))
                .rounded(px(10.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(rgba(0xFFFFFF26)))
                .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
                .child(content)
                .into_any_element()
        };
        let toolbar = div()
            .absolute()
            .top(px(0.0))
            .bottom(px(0.0))
            .right(px(20.0))
            .w(px(48.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(48.0))
                    .py(px(10.0))
                    .rounded(px(14.0))
                    .bg(rgba(0x0000004D))
                    .border(px(1.0))
                    .border_color(rgba(0xFFFFFF1A))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .id("lrc-smaller")
                                    .w(px(36.0))
                                    .h(px(36.0))
                                    .rounded(px(10.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(14.0))
                                    .text_color(p.soft)
                                    .hover(move |style| style.bg(rgba(0xFFFFFF26)))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.set_lyric_font(-2.0, cx)),
                                    )
                                    .child("A-"),
                            )
                            .child(
                                div()
                                    .id("lrc-bigger")
                                    .w(px(36.0))
                                    .h(px(36.0))
                                    .rounded(px(10.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(14.0))
                                    .text_color(p.soft)
                                    .hover(move |style| style.bg(rgba(0xFFFFFF26)))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.set_lyric_font(2.0, cx)),
                                    )
                                    .child("A+"),
                            ),
                    )
                    .child(div().w(px(20.0)).h(px(1.0)).bg(rgba(0xFFFFFF26)))
                    .child(tool_button(
                        "lrc-font",
                        glyph(IconName::Type, 18.0, p.soft),
                        cx,
                        Box::new(|this, cx| {
                            this.status = "字体切换：轻量版使用系统字体".to_string();
                            cx.notify();
                        }),
                    ))
                    .child(tool_button(
                        "lrc-more",
                        glyph(IconName::Ellipsis, 18.0, p.soft),
                        cx,
                        Box::new(|this, cx| {
                            this.lyric_menu = !this.lyric_menu;
                            cx.notify();
                        }),
                    ))
                    .child(div().w(px(20.0)).h(px(1.0)).bg(rgba(0xFFFFFF26)))
                    .child(tool_button(
                        "lrc-close",
                        glyph(IconName::X, 18.0, p.soft),
                        cx,
                        Box::new(|this, cx| this.set_page(Page::Home, cx)),
                    )),
            );

        // 原版 .lp-left：宽 42% / 最大 420px，封面 + 歌名 + 歌手，间距 18px。
        let left = div()
            .w(px(400.0))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(18.0))
            .child(
                // 原版 #lp-cover：圆形大唱片；光晕呼吸沿用 bar_cover。
                div()
                    .relative()
                    .w(px(300.0))
                    .h(px(300.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(self.bar_cover(song, 300.0)),
            )
            .child(
                div()
                    .max_w(px(360.0))
                    .truncate()
                    .text_size(px(22.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(
                        song.map(|song| song.title.clone())
                            .unwrap_or_else(|| "暂无播放".to_string()),
                    ),
            )
            .child(
                div()
                    .max_w(px(360.0))
                    .truncate()
                    .text_size(px(14.0))
                    .text_color(p.muted)
                    .child(
                        song.map(|song| song.artist.clone())
                            .unwrap_or_else(|| "从曲库选择一首歌".to_string()),
                    ),
            );

        // ===== 歌词列表：全量渲染 + 前后 padding 让活跃行可居中 =====
        let mut lines = Vec::new();
        if self.lyrics.is_empty() {
            lines.push(
                div()
                    .w_full()
                    .py(px(8.0))
                    .text_size(px(13.0))
                    .text_color(p.muted)
                    .child("暂无歌词，安静地听一会儿")
                    .into_any_element(),
            );
        } else if self.lyrics.synced {
            // 同步歌词：前后留白足够容纳较高视口下的居中滚动。
            let line_h = (self.lyric_font + 6.0) * 1.45 + 10.0; // py(5)*2 + line_height
            let padding_rows = self.lyric_padding_rows();
            for _ in 0..padding_rows {
                lines.push(
                    div()
                        .w_full()
                        .h(px(line_h))
                        .into_any_element(),
                );
            }
            for index in 0..self.lyrics.lines.len() {
                lines.push(self.lyric_row(index, active_line, &p, cx));
            }
            for _ in 0..padding_rows {
                lines.push(
                    div()
                        .w_full()
                        .h(px(line_h))
                        .into_any_element(),
                );
            }
        } else {
            // 纯文本歌词：不需要滚动，直接列出。
            for (_index, line) in self.lyrics.lines.iter().enumerate() {
                let item = div()
                    .w_full()
                    .py(px(4.0))
                    .text_size(px(self.lyric_font))
                    .text_color(p.muted)
                    .line_height(px(self.lyric_font * 1.4));
                lines.push(item.child(line.text.clone()).into_any_element());
            }
        }
        let mut right = div()
            .id("lyric-lines")
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .flex()
            .flex_col()
            .gap(px(1.0))
            .pr(px(72.0))
            .overflow_y_scroll()
            .track_scroll(&self.lyric_scroll)
            .children(lines);
        if self.lyrics.is_empty() {
            // 原版 #lyric-lines.empty：无歌词时整体垂直居中。
            right = right.justify_center();
        } else if !self.lyrics.synced {
            right = right.justify_start().py(px(12.0));
        }

        let menu = if self.lyric_menu {
            div()
                .absolute()
                .top(px(120.0))
                .right(px(84.0))
                .w(px(310.0))
                .p(px(14.0))
                .rounded(px(12.0))
                .bg(p.panel_strong)
                .border(px(1.0))
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text)
                                .child("歌词设置"),
                        )
                        .child(
                            div()
                                .id("lyric-menu-close")
                                .w(px(24.0))
                                .h(px(24.0))
                                .rounded(px(6.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(0xFFFFFF12)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.lyric_menu = false;
                                    cx.notify();
                                }))
                                .child(glyph(IconName::X, 12.0, p.soft)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child(format!("字号 {:.0} px", self.lyric_font)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Button::new("lyric-menu-smaller")
                                        .ghost()
                                        .xsmall()
                                        .label("A-")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_lyric_font(-2.0, cx)
                                        })),
                                )
                                .child(
                                    Button::new("lyric-menu-bigger")
                                        .ghost()
                                        .xsmall()
                                        .label("A+")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_lyric_font(2.0, cx)
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child(format!("偏移 {:+.1}s", lyric_offset)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Button::new("lyric-menu-earlier")
                                        .ghost()
                                        .xsmall()
                                        .label("提前")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_lyric_offset(0.2, cx)
                                        })),
                                )
                                .child(
                                    Button::new("lyric-menu-later")
                                        .ghost()
                                        .xsmall()
                                        .label("延后")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_lyric_offset(-0.2, cx)
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child("自动跟随当前歌词"),
                        )
                        .child(
                            Button::new("lyric-menu-follow")
                                .ghost()
                                .xsmall()
                                .label(if self.data.settings.lyric_auto_scroll {
                                    "已开启"
                                } else {
                                    "已关闭"
                                })
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.toggle_lyric_auto_scroll(cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_end()
                        .child(
                            Button::new("lyric-menu-reset")
                                .ghost()
                                .xsmall()
                                .label("重置偏移")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_lyric_offset(cx)
                                })),
                        ),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .w_full()
            .flex_1()
            .min_h(px(0.0))
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                // 原版 .lyric-bg 的模糊色块：用半透明大圆近似。
                div()
                    .absolute()
                    .top(px(-180.0))
                    .left(px(-120.0))
                    .w(px(560.0))
                    .h(px(560.0))
                    .rounded_full()
                    .bg(p.accent_dim)
                    .opacity(0.55),
            )
            .child(
                div()
                    .absolute()
                    .top(px(-60.0))
                    .right(px(-160.0))
                    .w(px(480.0))
                    .h(px(480.0))
                    .rounded_full()
                    .bg(rgba(0x4ECDC414)),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(-220.0))
                    .left(px(120.0))
                    .w(px(460.0))
                    .h(px(460.0))
                    .rounded_full()
                    .bg(rgba(0xA855F710)),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(-200.0))
                    .right(px(-120.0))
                    .w(px(520.0))
                    .h(px(520.0))
                    .rounded_full()
                    .bg(p.like)
                    .opacity(0.06),
            )
            .child(toolbar)
            .child(menu)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(40.0))
                    .pl(px(40.0))
                    .child(left)
                    .child(right),
            )
            .into_any_element()
    }

    fn settings_appearance(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);

        // 当前配色：复刻现有 ACCENTS 主题色选择器，保留真实切换能力。
        let mut swatches = Vec::new();
        for (index, (color, name)) in ACCENTS.iter().enumerate() {
            let active = self.data.settings.accent == index;
            swatches.push(
                div()
                    .id(format!("accent-swatch-{}", index))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.set_accent(index, cx)))
                    .child(
                        div()
                            .w(px(28.0))
                            .h(px(28.0))
                            .rounded_full()
                            .bg(rgb(*color))
                            .border(px(if active { 2.0 } else { 0.0 }))
                            .border_color(p.text)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if active {
                                glyph(IconName::Check, 13.0, rgb(0x14100A))
                            } else {
                                div().into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(if active { p.accent } else { p.muted })
                            .child(name.to_string()),
                    ),
            );
        }

        // 样式预设：点击即应用对应主题色。
        let mut presets = Vec::new();
        for (index, (_, name)) in ACCENTS.iter().enumerate() {
            let active = self.data.settings.accent == index;
            presets.push(
                div()
                    .id(format!("accent-preset-{}", index))
                    .h(px(26.0))
                    .px(px(12.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(if active {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active { p.accent } else { p.soft })
                    .bg(if active {
                        p.accent_dim
                    } else {
                        rgba(0xFFFFFF08)
                    })
                    .border(px(1.0))
                    .border_color(if active { p.accent_dim } else { p.border })
                    .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_accent(index, cx)))
                    .child(name.to_string())
                    .into_any_element(),
            );
        }

        let has_bg = !self.data.settings.bg_source.is_empty();
        let bg_preview: AnyElement = if !self.data.settings.bg_image.is_empty() {
            img(PathBuf::from(&self.data.settings.bg_image))
                .w(px(90.0))
                .h(px(50.0))
                .rounded(px(8.0))
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        } else {
            div()
                .w(px(90.0))
                .h(px(50.0))
                .rounded(px(8.0))
                .bg(rgba(0xFFFFFF0C))
                .border(px(1.0))
                .border_color(p.border)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.5))
                .text_color(p.muted)
                .child("未设置")
                .into_any_element()
        };
        let blur_text = format!("{:.0} px", self.data.settings.bg_blur * 26.0);
        let mask_text = format!("{:.0}%", self.data.settings.bg_mask * 100.0);
        let gray_text = format!("{:.0}%", self.data.settings.bg_gray * 100.0);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.setting_card(
                "界面语言",
                "英文词典尚未随本版迁移，当前固定简体中文",
                self.setting_select("app-language", "简体中文", cx),
            ))
            .child(self.setting_card(
                "背景图片",
                "选择本地图片，后台预处理完成后立即应用并缓存",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(bg_preview)
                    .child(self.setting_action_button("app-bg-pick", "选择图片", cx, |this, cx| {
                        this.pick_background(cx)
                    }))
                    .child(self.setting_action_button(
                        "app-bg-reset",
                        if has_bg { "恢复默认" } else { "已用默认" },
                        cx,
                        |this, cx| this.clear_background(cx),
                    ))
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "音乐墙样式",
                "播放列表页的封面墙布局：密排封面 / 竖版海报 / 胶片帧",
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .children(
                        ["马赛克封面墙", "海报墙", "胶片墙"]
                            .iter()
                            .enumerate()
                            .map(|(index, label)| {
                                let active = self.data.settings.wall_style as usize == index;
                                div()
                                    .id(format!("wall-style-{index}"))
                                    .h(px(28.0))
                                    .px(px(11.0))
                                    .rounded(px(7.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(11.0))
                                    .text_color(if active { p.accent } else { p.soft })
                                    .bg(if active { p.accent_dim } else { rgba(0xFFFFFF0E) })
                                    .border(px(1.0))
                                    .border_color(if active { p.accent_dim } else { p.border })
                                    .hover(move |style| style.bg(rgba(0xFFFFFF1A)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_wall_style(index as u8, cx)
                                    }))
                                    .child((*label).to_string())
                                    .into_any_element()
                            })
                            .collect::<Vec<_>>(),
                    )
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "音乐墙背景",
                "仅播放列表页使用的独立背景图，未设置时跟随全局背景",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.setting_action_button(
                        "app-wall-bg-pick",
                        "选择图片",
                        cx,
                        |this, cx| this.pick_wall_background(cx),
                    ))
                    .child(self.setting_action_button(
                        "app-wall-bg-clear",
                        "清除",
                        cx,
                        |this, cx| this.clear_wall_background(cx),
                    ))
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(p.muted)
                            .child(if self.data.settings.wall_bg.is_empty() {
                                "跟随全局背景"
                            } else {
                                "已单独设置"
                            }),
                    )
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "背景模糊",
                "对背景图做高斯模糊，松手后重新生成缓存",
                self.setting_live_slider(&self.bg_blur_slider, blur_text),
            ))
            .child(self.setting_card(
                "背景遮罩",
                "在背景上叠一层暗色遮罩，提升文字与封面可读性",
                self.setting_live_slider(&self.bg_mask_slider, mask_text),
            ))
            .child(self.setting_card(
                "背景灰度",
                "降低背景色彩饱和度（100% 为完全黑白）",
                self.setting_live_slider(&self.bg_gray_slider, gray_text),
            ))
            .child(self.setting_card(
                "当前配色",
                "封面颜色主题预览",
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.0))
                    .children(swatches)
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "样式预设",
                "保存的配色方案，点击应用即锁定使用",
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .children(presets)
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "配置备份",
                "导出/导入外观、歌词与播放设置（不含登录信息）",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.setting_action_button("app-export", "导出配置", cx, |this, cx| {
                        this.export_settings(cx)
                    }))
                    .child(self.setting_action_button("app-import", "导入配置", cx, |this, cx| {
                        this.import_settings(cx)
                    }))
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "侧栏",
                "控制左侧导航栏的显示与隐藏",
                self.toggle(self.sidebar_open, "settings-sidebar", cx, |this, cx| {
                    this.toggle_sidebar(cx)
                }),
            ))
            .into_any_element()
    }

    fn settings_playback(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut fx_rows = Vec::new();
        for (label, ratio, value) in [
            ("高通", 0.0f32, "20 Hz"),
            ("低通", 1.0f32, "20 kHz"),
            ("驱动", 0.0f32, "0%"),
            ("降 bit", 0.0f32, "0%"),
            ("空间", 0.0f32, "0%"),
            ("宽度", 0.43f32, "100%"),
            ("压缩", 0.0f32, "0%"),
        ] {
            fx_rows.push(self.setting_slider_row(label, ratio, value));
        }

        let fx_control = div()
            .w(px(300.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(self.setting_toggle_stub(false, "fx-toggle", cx))
                    .child(self.setting_select("fx-preset", "原声", cx))
                    .child(self.setting_stub_button("fx-reset", "重置音效", cx)),
            )
            .children(fx_rows)
            .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.setting_card(
                "音频输出设备",
                "默认跟随系统输出自动切换，插入耳机/新扬声器会尽量从当前位置接上；也可固定某台设备",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.setting_select("audio-output", "系统默认设备（自动跟随）", cx))
                    .child(self.setting_stub_button("audio-refresh", "重新检测", cx))
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "音效链",
                "在 EQ 后串联高通、低通、驱动、降 bit、空间与压缩；用于磁带、电台等质感",
                fx_control,
            ))
            .child(self.setting_card(
                "记忆播放",
                "记住每首歌的播放进度，下次播放时从上次位置继续",
                self.toggle(
                    self.data.settings.resume_play,
                    "memory-play",
                    cx,
                    |this, cx| {
                        let on = !this.data.settings.resume_play;
                        this.set_resume_play(on, cx)
                    },
                ),
            ))
            .child(self.setting_card(
                "歌曲淡入淡出",
                "切歌、暂停和继续播放时平滑过渡音量，避免突兀的爆音",
                self.toggle(self.data.settings.fade, "fade-toggle", cx, |this, cx| {
                    let on = !this.data.settings.fade;
                    this.set_fade(on, cx)
                }),
            ))
            .into_any_element()
    }

    fn settings_lyrics(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);

        let font_control = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                Button::new("settings-lyric-smaller")
                    .ghost()
                    .small()
                    .label("A-")
                    .on_click(cx.listener(|this, _, _, cx| this.set_lyric_font(-2.0, cx))),
            )
            .child(
                div()
                    .min_w(px(54.0))
                    .flex()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(p.accent)
                    .child(format!("{:.0} px", self.lyric_font)),
            )
            .child(
                Button::new("settings-lyric-bigger")
                    .ghost()
                    .small()
                    .label("A+")
                    .on_click(cx.listener(|this, _, _, cx| this.set_lyric_font(2.0, cx))),
            )
            .into_any_element();

        let mut align_controls = Vec::new();
        for (id, label, active) in [
            ("lyric-align-left", "左对齐", false),
            ("lyric-align-center", "居中", true),
            ("lyric-align-right", "右对齐", false),
        ] {
            align_controls.push(self.chip(id, label, active, cx, |this, cx| this.unsupported(cx)));
        }

        let offset_ms = self.data.settings.lyric_offset * 1000.0;
        let offset_control = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("settings-lyric-earlier")
                    .ghost()
                    .small()
                    .label("提前")
                    .on_click(cx.listener(|this, _, _, cx| this.set_lyric_offset(0.1, cx))),
            )
            .child(
                div()
                    .min_w(px(68.0))
                    .flex()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(p.accent)
                    .child(format!("{offset_ms:+.0} ms")),
            )
            .child(
                Button::new("settings-lyric-later")
                    .ghost()
                    .small()
                    .label("延后")
                    .on_click(cx.listener(|this, _, _, cx| this.set_lyric_offset(-0.1, cx))),
            )
            .child(
                Button::new("settings-lyric-reset")
                    .ghost()
                    .small()
                    .label("重置")
                    .on_click(cx.listener(|this, _, _, cx| this.reset_lyric_offset(cx))),
            )
            .into_any_element();

        let source_control = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(self.setting_select("lyric-source", "自动（本地优先）", cx))
            .child(self.setting_stub_button("lyric-ttml", "导入 TTML", cx))
            .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.setting_group_title("字体与排版"))
            .child(self.setting_card(
                "歌词字号缩放",
                "作用于所有歌词样式",
                font_control,
            ))
            .child(self.setting_card(
                "歌词行间距",
                "控制流光/普通歌词每一行之间的垂直间距（同步桌面歌词）",
                self.setting_value_slider(0.18, "30 px"),
            ))
            .child(self.setting_card(
                "歌词对齐",
                "普通歌词的水平对齐方式",
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .children(align_controls)
                    .into_any_element(),
            ))
            .child(self.setting_card(
                "歌词字重",
                "控制普通歌词的字体粗细",
                self.setting_value_slider(0.40, "500"),
            ))
            .child(self.setting_group_title("歌词时序"))
            .child(self.setting_card(
                "歌词时间偏移",
                "正值让歌词延后出现，负值提前，单位毫秒",
                offset_control,
            ))
            .child(self.setting_group_title("歌词来源"))
            .child(self.setting_card(
                "逐字歌词源",
                "AMLL TTML PB 支持词级 begin/end、翻译、罗马音与背景和声",
                source_control,
            ))
            .child(self.setting_group_title("歌词过滤"))
            .child(self.setting_card(
                "过滤歌词信息行",
                "自动隐藏“作词/作曲/制作人”等非歌词行",
                self.setting_toggle_stub(false, "lyric-filter", cx),
            ))
            .child(self.setting_card(
                "开头署名处理",
                "仅处理开头连续的 staff credits 块，不会误伤正文里的冒号",
                self.setting_select("lyric-staff-policy", "智能", cx),
            ))
            .child(self.setting_group_title("歌词样式"))
            .child(self.setting_card(
                "视觉动效强度",
                "控制视觉歌词的辉光、模糊与入场动画幅度",
                self.setting_value_slider(0.45, "1.00×"),
            ))
            .child(self.setting_card(
                "流光歌词发光",
                "逐字流光扫过时的辉光效果",
                self.setting_toggle_stub(false, "flow-glow", cx),
            ))
            .child(self.setting_group_title("其他"))
            .child(self.setting_card(
                "自动跟随",
                "播放时自动滚动到当前歌词",
                self.toggle(
                    self.data.settings.lyric_auto_scroll,
                    "lyric-follow",
                    cx,
                    |this, cx| this.toggle_lyric_auto_scroll(cx),
                ),
            ))
            .into_any_element()
    }

    fn settings_eq(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let gains = eq_from_vec(&self.data.settings.eq);

        // Preset buttons
        let presets: &[(&str, &str)] = &[
            ("Flat", "flat"),
            ("Rock", "rock"),
            ("Pop", "pop"),
            ("Jazz", "jazz"),
            ("Classical", "classical"),
        ];
        let mut preset_btns: Vec<AnyElement> = presets
            .iter()
            .map(|(label, key)| {
                div()
                    .id(format!("eq-preset-{}", key))
                    .h(px(28.0))
                    .px(px(12.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .text_color(p.text)
                    .bg(rgba(0xFFFFFF0C))
                    .hover(move |style| style.bg(p.accent_dim))
                    .on_click({
                        let key = *key;
                        cx.listener(move |this, _, window, cx| this.apply_eq_preset(key, window, cx))
                    })
                    .child(label.to_string())
                    .into_any_element()
            })
            .collect();
        preset_btns.push(
            div()
                .id("eq-reset")
                .h(px(28.0))
                .px(px(12.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(11.0))
                .text_color(p.muted)
                .hover(move |style| style.bg(rgba(0xFFFFFF14)).text_color(p.text))
                .on_click(cx.listener(|this, _, window, cx| this.reset_eq(window, cx)))
                .child("重置")
                .into_any_element(),
        );

        // 10 EQ band rows
        let mut bands: Vec<AnyElement> = Vec::new();
        for (i, label) in EQ_LABELS.iter().enumerate() {
            let current = gains[i];
            let sign = if current >= 0.0 { "+" } else { "" };
            bands.push(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .w(px(40.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.muted)
                            .child(*label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Slider::new(&self.eq_sliders[i]).bg(p.accent).text_color(p.accent)),
                    )
                    .child(
                        div()
                            .w(px(45.0))
                            .text_size(px(10.0))
                            .text_color(if current.abs() > 0.05 {
                                p.accent
                            } else {
                                p.muted
                            })
                            .flex()
                            .justify_center()
                            .child(format!("{}{:.1}", sign, current)),
                    )
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap(px(8.0))
                    .children(preset_btns),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(bands),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(p.muted)
                    .child("EQ 均衡器 · 拖动滑条实时生效 · 范围 -12dB ~ +12dB"),
            )
            .into_any_element()
    }

    fn settings_download(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);

        let cache_bytes = crate::netease::cache_size();
        let covers_bytes = crate::netease::covers_size();
        let cache_text = crate::netease::format_bytes(cache_bytes);
        let covers_text = crate::netease::format_bytes(covers_bytes);

        let download_dir = if self.data.settings.download_dir.trim().is_empty() {
            crate::netease::cache_dir().to_string_lossy().to_string()
        } else {
            self.data.settings.download_dir.clone()
        };

        let row = |title: &str, hint: &str, action: AnyElement| -> AnyElement {
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text)
                                .child(title.to_string()),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(p.muted)
                                .child(hint.to_string()),
                        ),
                )
                .child(action)
                .into_any_element()
        };

        let dir_row = row(
            "下载目录",
            &format!(
                "{}",
                if self.data.settings.download_dir.trim().is_empty() {
                    "(未设置，将使用缓存目录)".to_string()
                } else {
                    download_dir.clone()
                }
            ),
            Button::new("dl-pick-folder")
                .ghost()
                .small()
                .label("选择")
                .on_click(cx.listener(|this, _, _, cx| this.pick_download_folder(cx)))
                .into_any_element(),
        );

        let lrc_row = row(
            "自动保存歌词",
            "下载音乐时自动保存同名的 .lrc 歌词文件",
            Button::new("dl-lrc-toggle")
                .ghost()
                .small()
                .label(if self.data.settings.download_write_lrc {
                    "已开启"
                } else {
                    "已关闭"
                })
                .on_click(cx.listener(|this, _, _, cx| this.toggle_download_lrc(cx)))
                .into_any_element(),
        );

        let cache_row = row(
            "网易云音频缓存",
            &format!("占用 {}", cache_text),
            Button::new("dl-clear-cache")
                .ghost()
                .small()
                .label("清理缓存")
                .on_click(cx.listener(|this, _, _, cx| this.clear_cache(cx)))
                .into_any_element(),
        );

        let covers_row = row(
            "封面缓存",
            &format!("占用 {}", covers_text),
            Button::new("dl-clear-covers")
                .ghost()
                .small()
                .label("清理封面")
                .on_click(cx.listener(|this, _, _, cx| this.clear_covers(cx)))
                .into_any_element(),
        );

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child("下载设置"),
            )
            .child(dir_row)
            .child(lrc_row)
            .child(div().w_full().h(px(1.0)).bg(p.border))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child("缓存管理"),
            )
            .child(cache_row)
            .child(covers_row)
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(p.muted)
                    .child(format!(
                        "数据目录：{}",
                        crate::data::state_path()
                            .parent()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default()
                    )),
            )
            .into_any_element()
    }

    fn ne_account_track_buttons(
        &self,
        tracks: &[Song],
        id_prefix: &str,
        empty_text: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if tracks.is_empty() {
            return div()
                .text_size(px(11.0))
                .text_color(palette(self.data.settings.accent).muted)
                .child(if self.ne_account_syncing {
                    "正在同步…".to_string()
                } else {
                    empty_text.to_string()
                })
                .into_any_element();
        }

        let queue = tracks
            .iter()
            .map(|song| song.path.clone())
            .collect::<Vec<_>>();
        let buttons = tracks
            .iter()
            .take(20)
            .enumerate()
            .map(|(index, song)| {
                let key = song.path.clone();
                let queue = queue.clone();
                Button::new(format!("{id_prefix}-{index}"))
                    .ghost()
                    .small()
                    .label(format!("{} · {}", song.title, song.artist))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.play_key(key.clone(), queue.clone(), cx)
                    }))
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(px(6.0))
            .children(buttons)
            .into_any_element()
    }

    fn settings_ne(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let cookie = &self.data.settings.ne_cookie;
        let logged_in = !cookie.is_empty();
        let nickname = &self.data.settings.ne_nickname;
        let user_id = &self.data.settings.ne_user_id;

        let mut content = div().flex().flex_col().gap(px(16.0)).w_full();

        // 标题区
        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child("网易云账号"),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.muted)
                        .child("扫码登录后可使用每日推荐、私人 FM 等个性化功能"),
                ),
        );

        if logged_in {
            // 已登录状态
            content = content.child(
                div()
                    .w_full()
                    .p(px(16.0))
                    .rounded(px(12.0))
                    .bg(p.accent_dim)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .w(px(40.0))
                                    .h(px(40.0))
                                    .rounded_full()
                                    .bg(p.accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(glyph(IconName::User, 18.0, rgb(0x14100A))),
                            )
                            .flex_1()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text)
                                    .child(nickname.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.muted)
                                    .child(format!("UID: {user_id}")),
                            ),
                    )
                    .child(
                        Button::new("ne-account-sync")
                            .ghost()
                            .small()
                            .label(if self.ne_account_syncing {
                                "正在同步…"
                            } else {
                                "同步歌单和记录"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ne_sync_account_data(cx)
                            })),
                    )
                    .child(
                        Button::new("ne-logout")
                            .ghost()
                            .label("退出登录")
                            .on_click(cx.listener(|this, _, _, cx| this.ne_logout(cx))),
                    ),
            );
        } else {
            // 未登录状态 — 显示二维码
            let mut qr_block = div()
                .w_full()
                .p(px(16.0))
                .rounded(px(12.0))
                .bg(p.card)
                .border(px(1.0))
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(12.0))
                .items_center();

            if !self.ne_qr_matrix.is_empty() {
                let n = self.ne_qr_matrix.len();
                let total = 200.0;
                let inset = 8.0;
                let cell = (total - inset * 2.0) / n as f32;
                let mut rows: Vec<AnyElement> = Vec::with_capacity(n);
                for row_bits in &self.ne_qr_matrix {
                    let mut cells: Vec<AnyElement> = Vec::with_capacity(n);
                    for &bit in row_bits {
                        let color = if bit { rgb(0x101010) } else { rgb(0xFFFFFF) };
                        cells.push(
                            div()
                                .w(px(cell))
                                .h(px(cell))
                                .flex_shrink_0()
                                .bg(color)
                                .into_any_element(),
                        );
                    }
                    rows.push(div().flex().flex_shrink_0().children(cells).into_any_element());
                }
                qr_block = qr_block.child(
                    div()
                        .p(px(inset))
                        .bg(rgb(0xFFFFFF))
                        .rounded(px(8.0))
                        .flex()
                        .flex_col()
                        .children(rows),
                );
            }

            let status_text = if self.ne_qr_polling {
                self.ne_qr_status.clone()
            } else if !self.ne_qr_status.is_empty() {
                self.ne_qr_status.clone()
            } else {
                "点击下方按钮生成二维码登录".to_string()
            };

            qr_block = qr_block.child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child(status_text),
            );

            let button_label = if self.ne_qr_polling {
                "重新生成二维码"
            } else {
                "生成二维码登录"
            };

            qr_block = qr_block.child(
                Button::new("ne-qr-btn")
                    .primary()
                    .small()
                    .label(button_label)
                    .on_click(cx.listener(|this, _, _, cx| this.ne_start_qr_login(cx))),
            );

            if !self.ne_qr_matrix.is_empty() && !self.ne_qr_polling && self.ne_qr_status != "二维码已过期，请点击重新生成".to_string() {
                qr_block = qr_block.child(
                    Button::new("ne-qr-poll")
                        .ghost()
                        .small()
                        .label("开始扫码")
                        .on_click(cx.listener(|this, _, _, cx| this.ne_begin_polling(cx))),
                );
            }

            content = content.child(qr_block);
        }

        if logged_in {
            let sync_summary = if self.ne_account_syncing {
                "正在同步歌单、听歌记录和红心收藏…".to_string()
            } else if !self.ne_account_error.is_empty() {
                format!("部分数据同步失败：{}", self.ne_account_error)
            } else if self.ne_user_playlists.is_empty()
                && self.ne_play_history.is_empty()
                && self.ne_liked_tracks.is_empty()
            {
                if self.ne_account_synced {
                    "账号中暂无歌单、听歌记录或红心收藏。".to_string()
                } else {
                    "登录后会自动同步；也可以点击上方按钮重试。".to_string()
                }
            } else {
                format!(
                    "已同步 {} 个歌单、{} 首听歌记录和 {} 首红心收藏",
                    self.ne_user_playlists.len(),
                    self.ne_play_history.len(),
                    self.ne_liked_tracks.len()
                )
            };
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(if self.ne_account_error.is_empty() {
                        p.muted
                    } else {
                        rgb(0xE5484D)
                    })
                    .child(sync_summary),
            );

            let playlists = if self.ne_user_playlists.is_empty() {
                div()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child(if self.ne_account_syncing {
                        "正在同步…"
                    } else {
                        "暂无歌单"
                    })
                    .into_any_element()
            } else {
                let buttons = self
                    .ne_user_playlists
                    .iter()
                    .take(40)
                    .enumerate()
                    .map(|(index, playlist)| {
                        let id = playlist.id.clone();
                        let name = playlist.name.clone();
                        Button::new(format!("ne-user-playlist-{index}"))
                            .ghost()
                            .small()
                            .label(format!("{} · {} 首", playlist.name, playlist.count))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_ne_user_playlist(id.clone(), name.clone(), cx)
                            }))
                            .into_any_element()
                    })
                    .collect::<Vec<_>>();
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .children(buttons)
                    .into_any_element()
            };
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("我的歌单"),
                    )
                    .child(playlists),
            );

            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("听歌记录（近一周优先）"),
                    )
                    .child(self.ne_account_track_buttons(
                        &self.ne_play_history,
                        "ne-history",
                        "暂无听歌记录",
                        cx,
                    )),
            );

            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("红心收藏"),
                    )
                    .child(self.ne_account_track_buttons(
                        &self.ne_liked_tracks,
                        "ne-liked",
                        "暂无红心收藏",
                        cx,
                    )),
            );
        }

        content.into_any_element()
    }

    fn settings_about(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        img(APP_ICON)
                            .w(px(46.0))
                            .h(px(46.0))
                            .rounded(px(12.0))
                            .object_fit(ObjectFit::Cover),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text)
                                    .child("ML Player · GPUI Lite"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.muted)
                                    .child("0.2.0 · 本地曲库 · rodio 播放 · LRC 歌词"),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .gap(px(10.0))
                    .child(self.metric(
                        "曲库",
                        format!("{}", self.data.songs.len()),
                        "首歌曲",
                    ))
                    .child(self.metric(
                        "喜欢",
                        format!("{}", self.data.liked.len()),
                        "首收藏",
                    ))
                    .child(self.metric(
                        "歌单",
                        format!("{}", self.data.playlists.len()),
                        "个歌单",
                    ))
                    .child(self.metric(
                        "时长",
                        format!("{}", self.data.total_minutes()),
                        "分钟",
                    )),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("本地曲库"),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.muted)
                            .overflow_hidden()
                            .child(if self.data.settings.library_folder.is_empty() {
                                "尚未选择文件夹".to_string()
                            } else {
                                self.data.settings.library_folder.clone()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("settings-pick")
                                    .primary()
                                    .small()
                                    .label("选择文件夹")
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
                            )
                            .child(
                                Button::new("settings-scan")
                                    .ghost()
                                    .small()
                                    .label("重新扫描")
                                    .on_click(cx.listener(|this, _, _, cx| this.scan_library(cx))),
                            ),
                    ),
            )
            .child(
                div()
                    .text_size(px(9.5))
                    .text_color(p.soft)
                    .child(format!(
                        "数据位置：{}",
                        data::state_path().to_string_lossy()
                    )),
            )
            .into_any_element()
    }

    fn render_settings(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        // 录音热键时把焦点交给根节点，才能收到按键
        if self.recording_hotkey.is_some() {
            _window.focus(&self.focus_handle, cx);
        }
        // 原版设置页 10 个 tab：外观/性能/播放/歌词/个性化/插件库/AI工具/快捷键/账户/关于
        let tabs: [(&str, IconName); 10] = [
            ("外观", IconName::Palette),
            ("性能", IconName::Cpu),
            ("播放", IconName::Disc3),
            ("歌词", IconName::Captions),
            ("个性化", IconName::WandSparkles),
            ("插件库", IconName::Puzzle),
            ("AI工具", IconName::Sparkles),
            ("快捷键", IconName::Keyboard),
            ("账户", IconName::User),
            ("关于", IconName::Info),
        ];
        let current = self.settings_tab.min(tabs.len() - 1);
        let title = tabs[current].0;

        let mut nav = Vec::new();
        for (index, (label, icon)) in tabs.iter().enumerate() {
            let active = current == index;
            nav.push(
                div()
                    .id(format!("settings-nav-{}", index))
                    .w_full()
                    .h(px(38.0))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_pointer()
                    .bg(if active {
                        rgba(0xFFFFFF1C)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |style| {
                        style.bg(if active {
                            rgba(0xFFFFFF1C)
                        } else {
                            rgba(0xFFFFFF12)
                        })
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_tab = index;
                        cx.notify();
                    }))
                    .child(glyph(
                        *icon,
                        16.0,
                        if active { p.accent } else { p.muted },
                    ))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .text_color(if active { p.text } else { p.soft })
                            .child(label.to_string()),
                    )
                    .into_any_element(),
            );
        }
        let content = match current {
            1 => self.settings_performance(cx),
            2 => {
                // 原版「播放」tab 内含音频输出、音效链、记忆播放、下载设置等
                let mut wrap = div().w_full().flex().flex_col().gap(px(16.0));
                wrap = wrap
                    .child(self.settings_playback(cx))
                    .child(self.settings_download(cx));
                wrap.into_any_element()
            }
            3 => self.settings_lyrics(cx),
            4 => self.settings_personal(cx),
            5 => self.settings_plugins(cx),
            6 => self.settings_ai(cx),
            7 => self.settings_hotkeys(cx),
            8 => self.settings_ne(cx),
            9 => self.settings_about(cx),
            _ => self.settings_appearance(cx),
        };
        let close = div()
            .id("settings-close")
            .w(px(30.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
            .on_click(cx.listener(|this, _, _, cx| this.set_page(Page::Home, cx)))
            .child(glyph(IconName::X, 16.0, p.muted));

        // 原版：.modal-overlay 全屏遮罩 + 居中 860x640 弹窗
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000A6))
            .occlude()
            .child(
                div()
                    .w(px(860.0))
                    .h(px(620.0))
                    .flex()
                    .flex_row()
                    .bg(p.panel_strong)
                    .border(px(1.0))
                    .border_color(p.border)
                    .rounded(px(16.0))
                    .overflow_hidden()
                    // 左侧导航 186px
                    .child(
                        div()
                            .w(px(186.0))
                            .flex_shrink_0()
                            .p(px(16.0))
                            .border_r(px(1.0))
                            .border_color(p.border)
                            .bg(rgba(0xFFFFFF06))
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .px(px(10.0))
                                    .pb(px(10.0))
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.muted)
                                    .child("设置"),
                            )
                            .children(nav),
                    )
                    // 右侧主体
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(18.0))
                                    .py(px(16.0))
                                    .border_b(px(1.0))
                                    .border_color(p.border)
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text)
                                            .child(title.to_string()),
                                    )
                                    .child(close),
                            )
                            .child(
                                div()
                                    .id("settings-body")
                                    .flex_1()
                                    .min_h(px(0.0))
                                    .overflow_y_scroll()
                                    .p(px(18.0))
                                    .child(content),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 通用「暂不支持」占位卡片组：保持原版布局结构。
    fn settings_placeholder(&self, title: &str, desc: &str, items: &[&str]) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut cards = Vec::new();
        for item in items {
            cards.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(rgba(0xFFFFFF08))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .text_color(p.text)
                                    .child((*item).to_string()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child(desc.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .bg(rgba(0xFFFFFF12))
                            .text_size(px(10.0))
                            .text_color(p.soft)
                            .child("轻量版暂不支持"),
                    )
                    .into_any_element(),
            );
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.soft)
                    .child(title.to_string()),
            )
            .children(cards)
            .into_any_element()
    }

    /// 原版 `.setting-card`：左侧「标题 + 描述」，右侧控件，水平两端对齐。
    fn setting_card(&self, title: &str, desc: &str, control: AnyElement) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut left = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text)
                    .child(title.to_string()),
            );
        if !desc.is_empty() {
            left = left.child(
                div()
                    .text_size(px(10.5))
                    .text_color(p.muted)
                    .child(desc.to_string()),
            );
        }
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(rgba(0xFFFFFF08))
            .child(left)
            .child(div().flex_shrink_0().child(control))
            .into_any_element()
    }

    /// 原版 `.settings-group-title`：分组小标题。
    fn setting_group_title(&self, title: &str) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .pt(px(2.0))
            .text_size(px(11.5))
            .font_weight(FontWeight::BOLD)
            .text_color(p.soft)
            .child(title.to_string())
            .into_any_element()
    }

    /// GPUI 没有原生 switch，用胶囊轨道 + 圆点模拟原版开关。
    fn toggle(
        &self,
        on: bool,
        id: impl Into<ElementId>,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let track = div()
            .id(id)
            .w(px(40.0))
            .h(px(22.0))
            .flex_shrink_0()
            .p(px(2.0))
            .rounded_full()
            .bg(if on {
                p.accent
            } else {
                rgba(0xFFFFFF1A)
            })
            .border(px(1.0))
            .border_color(if on { p.accent } else { p.border })
            .cursor_pointer()
            .flex()
            .items_center();
        let track = if on {
            track.justify_end()
        } else {
            track.justify_start()
        };
        track
            .hover(move |style| style.border_color(p.accent_dim))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                action(this, cx);
            }))
            .child(
                div()
                    .w(px(16.0))
                    .h(px(16.0))
                    .rounded_full()
                    .bg(if on { rgb(0x14100A) } else { p.soft }),
            )
            .into_any_element()
    }

    fn setting_toggle_stub(
        &self,
        on: bool,
        id: impl Into<ElementId>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.toggle(on, id, cx, |this, cx| this.unsupported(cx))
    }

    fn unsupported(&mut self, cx: &mut Context<Self>) {
        self.status = "轻量版暂不支持".to_string();
        cx.notify();
    }

    /// 静态滑条外观（纯展示，不响应用户拖动）。
    fn static_slider(&self, ratio: f32) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let ratio = ratio.clamp(0.0, 1.0);
        let width = 130.0;
        div()
            .relative()
            .w(px(width))
            .h(px(14.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(width))
                    .h(px(4.0))
                    .rounded_full()
                    .bg(rgba(0xFFFFFF16))
                    .child(
                        div()
                            .w(px(width * ratio))
                            .h(px(4.0))
                            .rounded_full()
                            .bg(p.accent),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .left(px((width * ratio - 5.0).max(0.0)))
                    .top(px(2.0))
                    .w(px(10.0))
                    .h(px(10.0))
                    .rounded_full()
                    .bg(p.text),
            )
            .into_any_element()
    }

    /// 滑条 + 右侧数值文本，供设置项右栏复用。
    fn setting_value_slider(&self, ratio: f32, value: &str) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(self.static_slider(ratio))
            .child(
                div()
                    .w(px(54.0))
                    .text_size(px(10.0))
                    .text_color(p.muted)
                    .child(value.to_string()),
            )
            .into_any_element()
    }

    /// 「标签 + 滑条 + 数值」整行，用于音效链等纵向参数组。
    fn setting_slider_row(&self, label: &str, ratio: f32, value: &str) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .w(px(44.0))
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(p.muted)
                    .child(label.to_string()),
            )
            .child(self.setting_value_slider(ratio, value))
            .into_any_element()
    }

    /// 视觉 1:1 的次级按钮，点击提示轻量版暂不支持。
    fn setting_stub_button(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .h(px(28.0))
            .px(px(12.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(11.0))
            .text_color(p.soft)
            .bg(rgba(0xFFFFFF0E))
            .border(px(1.0))
            .border_color(p.border)
            .hover(move |style| style.bg(rgba(0xFFFFFF1A)).text_color(p.text))
            .on_click(cx.listener(|this, _, _, cx| this.unsupported(cx)))
            .child(label.to_string())
            .into_any_element()
    }

    /// 真实可点击的设置按钮（与占位按钮同款外观）。
    fn setting_action_button(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .h(px(28.0))
            .px(px(12.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(11.0))
            .text_color(p.soft)
            .bg(rgba(0xFFFFFF0E))
            .border(px(1.0))
            .border_color(p.border)
            .hover(move |style| style.bg(rgba(0xFFFFFF1A)).text_color(p.text))
            .on_click(cx.listener(move |this, _, _, cx| {
                action(this, cx);
                cx.notify();
            }))
            .child(label.to_string())
            .into_any_element()
    }

    /// 可拖动的参数滑条 + 数值文本。
    fn setting_live_slider(
        &self,
        slider: &Entity<SliderState>,
        value: String,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(div().w(px(150.0)).child(Slider::new(slider).bg(p.accent).text_color(p.accent)))
            .child(
                div()
                    .w(px(54.0))
                    .text_size(px(10.0))
                    .text_color(p.accent)
                    .child(value),
            )
            .into_any_element()
    }

    fn setting_select(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(self.data.settings.accent);
        div()
            .id(id)
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .gap(px(14.0))
            .cursor_pointer()
            .bg(rgba(0xFFFFFF0E))
            .border(px(1.0))
            .border_color(p.border)
            .hover(move |style| style.border_color(p.accent_dim))
            .on_click(cx.listener(|this, _, _, cx| this.unsupported(cx)))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text)
                    .child(label.to_string()),
            )
            .child(glyph(IconName::ChevronDown, 12.0, p.muted))
            .into_any_element()
    }

    fn settings_performance(&self, cx: &mut Context<Self>) -> AnyElement {
        self.settings_placeholder(
            "性能",
            "轻量版已原生渲染，无需 WebView 调优",
            &[
                "低功耗刷新",
                "显示背景图片与流体",
                "毛玻璃模糊",
                "装饰动效",
                "音乐墙封面预载",
                "闲置资源回收",
            ],
        )
    }

    fn settings_personal(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let enabled = self.data.settings.float_lyric;
        let font = self.data.settings.float_font;
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.setting_group_title("桌面悬浮歌词"))
            .child(self.setting_card(
                "桌面悬浮歌词",
                "独立置顶小窗显示当前歌词与下一句，可拖动位置",
                self.toggle(enabled, "float-lyric", cx, |this, cx| {
                    let on = !this.data.settings.float_lyric;
                    this.set_float_lyric(on, cx)
                }),
            ))
            .child(self.setting_card(
                "锁定位置",
                "锁定后窗口不响应鼠标，可边工作边看歌词",
                self.toggle(
                    self.data.settings.float_locked,
                    "float-lock",
                    cx,
                    |this, cx| {
                        let on = !this.data.settings.float_locked;
                        this.set_float_locked(on, cx)
                    },
                ),
            ))
            .child(self.setting_card(
                "悬浮歌词字号",
                "16–80 px，当前行按此字号渲染",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.setting_action_button("float-font-dec", "−", cx, |this, cx| {
                        let value = this.data.settings.float_font - 2.0;
                        this.set_float_font(value, cx)
                    }))
                    .child(
                        div()
                            .w(px(56.0))
                            .text_size(px(11.0))
                            .text_color(p.accent)
                            .child(format!("{font:.0} px")),
                    )
                    .child(self.setting_action_button("float-font-inc", "+", cx, |this, cx| {
                        let value = this.data.settings.float_font + 2.0;
                        this.set_float_font(value, cx)
                    }))
                    .into_any_element(),
            ))
            .child(self.setting_group_title("尚未迁移"))
            .child(self.setting_card(
                "悬浮歌词壁纸模式",
                "把歌词画进系统壁纸层，需要 Wallpaper Engine 级别的接口",
                self.setting_stub_button("float-wallpaper", "暂不支持", cx),
            ))
            .child(self.setting_card(
                "桌面可视化壁纸",
                "频谱 / 粒子壁纸依赖 GPU 着色器管线",
                self.setting_stub_button("visual-wallpaper", "暂不支持", cx),
            ))
            .into_any_element()
    }

    fn settings_plugins(&self, cx: &mut Context<Self>) -> AnyElement {
        self.settings_placeholder(
            "插件库",
            "轻量版暂不支持 WASM 插件系统",
            &["样式插件目录", "插件目录", "安装插件"],
        )
    }

    fn settings_ai(&self, _cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let api_key_configured = std::env::var("OPENAI_API_KEY")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        let base_url = std::env::var("MLPLAYER_AI_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
        let model = std::env::var("MLPLAYER_AI_MODEL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "gpt-4o-mini".to_string());
        let value = |text: String| {
            div()
                .max_w(px(420.0))
                .text_size(px(10.5))
                .text_color(p.accent)
                .child(text)
                .into_any_element()
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.setting_group_title("AI 语义找歌"))
            .child(self.setting_card(
                "API 密钥",
                "通过 OPENAI_API_KEY 环境变量读取，不会写入应用设置；更改后重启应用",
                value(if api_key_configured {
                    "已配置".to_string()
                } else {
                    "未配置".to_string()
                }),
            ))
            .child(self.setting_card(
                "API 地址",
                "MLPLAYER_AI_BASE_URL（OpenAI 兼容 API 根地址）",
                value(base_url),
            ))
            .child(self.setting_card(
                "模型",
                "MLPLAYER_AI_MODEL",
                value(model),
            ))
            .child(self.setting_card(
                "隐私说明",
                "搜索描述和曲名 / 歌手 / 专辑会发送到上述 API；不会发送文件路径、歌词或音频",
                value("每 80 首歌曲分批请求".to_string()),
            ))
            .into_any_element()
    }

    fn settings_hotkeys(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let bindings = self.hotkey_bindings();
        let mut items = Vec::new();
        for action in crate::hotkeys::ACTIONS {
            let combo = bindings.get(action).cloned().unwrap_or_default();
            let recording = self.recording_hotkey.as_deref() == Some(action);
            let action_id = action.to_string();
            items.push(
                div()
                    .id(format!("hotkey-row-{action}"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(if recording { p.accent_dim } else { rgba(0xFFFFFF08) })
                    .border(px(1.0))
                    .border_color(if recording { p.accent } else { rgba(0x00000000) })
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF12)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.record_hotkey(&action_id, cx)
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(p.text)
                                    .child(crate::hotkeys::action_label(action)),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(p.muted)
                                    .child(action),
                            ),
                    )
                    .child(
                        div()
                            .px(px(9.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .bg(rgba(0xFFFFFF14))
                            .text_size(px(11.0))
                            .text_color(if recording { p.accent } else { p.soft })
                            .child(if recording {
                                "按下新组合…".to_string()
                            } else if combo.is_empty() {
                                "未绑定".to_string()
                            } else {
                                combo
                            }),
                    )
                    .into_any_element(),
            );
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child("点击任意一行后直接按组合键即可改绑，Esc 取消；热键在后台也生效"),
                    )
                    .child(self.setting_action_button("hotkey-reset", "恢复默认", cx, |this, cx| {
                        this.reset_hotkeys(cx)
                    })),
            )
            .children(items)
            .into_any_element()
    }

    fn page_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Home => self.render_home(cx),
            Page::Wall => self.render_wall(window, cx),
            Page::Search => self.render_search(cx),
            Page::Liked => self.render_liked(cx),
            Page::Local => self.render_local(cx),
            Page::Collections => self.render_collections(cx),
            Page::Discover => self.render_discover(cx),
            Page::Player => self.render_player(window, cx),
            Page::BiliVideo => self.render_bili_video(window, cx),
            Page::Settings => self.render_settings(window, cx),
        }
    }

    fn bottom_bar(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let song = self.current_song();
        let liked = song
            .map(|song| self.data.liked.contains(&song.path))
            .unwrap_or(false);
        let title = song
            .map(|song| song.title.clone())
            .unwrap_or_else(|| "暂无播放".to_string());
        let artist = song
            .map(|song| song.artist.clone())
            .unwrap_or_else(|| "请点击音乐播放".to_string());
        let has_song = song.is_some();
        let volume = self.data.settings.volume;
        let volume_icon = if volume <= 0.001 {
            IconName::VolumeX
        } else if volume < 0.5 {
            IconName::Volume1
        } else {
            IconName::Volume2
        };

        // 原版 .p-controls .main: 36x36, 透明背景, 白色图标
        let play_button = if has_song {
            div()
                // 同上：播放/暂停两态用不同 id，避免图标叠影
                .id(if self.playing { "bar-toggle-playing" } else { "bar-toggle-paused" })
                .w(px(36.0))
                .h(px(36.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(rgba(0xFFFFFF12)))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)))
                .child(glyph(
                    if self.playing {
                        IconName::Pause
                    } else {
                        IconName::Play
                    },
                    26.0,
                    p.text,
                ))
                .into_any_element()
        } else {
            div()
                .w(px(36.0))
                .h(px(36.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .child(glyph(IconName::Play, 26.0, p.soft))
                .into_any_element()
        };

        let text_button = |id: &'static str, label: String, cx: &mut Context<Self>, action: Box<dyn Fn(&mut Self, &mut Context<Self>)>| -> AnyElement {
            div()
                .id(id)
                .h(px(35.0))
                .min_w(px(40.0))
                .px(px(8.0))
                .rounded(px(10.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.soft)
                .bg(rgba(0xFFFFFF08))
                .hover(move |style| style.bg(rgba(0xFFFFFF33)).text_color(p.text))
                .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
                .child(label)
                .into_any_element()
        };

        // 原版 #player: height 96px, padding 0 22px, gap 16px
        div()
            .w_full()
            .h(px(96.0))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(rgba(0xFFFFFF08))
            .border_t(px(1.0))
            .border_color(p.border)
            .child(
                // 原版 #seek: absolute top 0, height 3px
                div()
                    .w_full()
                    .h(px(8.0))
                    .flex()
                    .items_center()
                    .relative()
                    .child(
                        Slider::new(&self.progress_slider)
                            .w_full()
                            .bg(p.accent)
                            .text_color(p.accent),
                    )
                    .child(self.video_return_chip(&p, cx)),
            )
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h(px(0.0))
                    .px(px(22.0))
                    .flex()
                    .items_center()
                    .gap(px(16.0))
                    .child(
                        div()
                            .id("bar-now")
                            .w(px(250.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.current_is_bili_video() {
                                    this.return_to_bili_video(cx);
                                } else if this.page == Page::Player {
                                    this.set_page(Page::Home, cx);
                                } else if this.current_key.is_some() {
                                    this.set_page(Page::Player, cx);
                                } else {
                                    this.status = "先播放一首歌，再打开歌词页".to_string();
                                    cx.notify();
                                }
                            }))
                            .child(self.bar_cover(song, 56.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(10.0))
                                            .text_color(p.muted)
                                            .child(artist),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.0))
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(25.0))
                                    .child(self.icon_action(
                                        "bar-prev".to_string(),
                                        IconName::SkipBack,
                                        p.text,
                                        rgba(0xFFFFFF14),
                                        cx,
                                        |this, cx| this.previous_track(cx),
                                    ))
                                    .child(play_button)
                                    .child(self.icon_action(
                                        "bar-next".to_string(),
                                        IconName::SkipForward,
                                        p.text,
                                        rgba(0xFFFFFF14),
                                        cx,
                                        |this, cx| this.advance(1, cx),
                                    )),
                            )
                            .child(
                                // 原版 .p-progress span 默认隐藏，这里保留极简时间显示
                                div()
                                    .w(px(260.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(p.soft)
                                            .child(self.format_position()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(p.soft)
                                            .child(format!(" / {}", data::format_time(self.duration))),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(12.0))
                            .child(self.bar_icon(
                                "bar-like".to_string(),
                                IconName::Heart,
                                if liked { p.like } else { p.muted },
                                rgba(0xFFFFFF33),
                                cx,
                                |this, cx| {
                                    if let Some(key) = this.current_key.clone() {
                                        this.toggle_like(&key, cx);
                                    }
                                },
                            ))
                            .child(self.bar_icon(
                                "bar-collect".to_string(),
                                IconName::Library,
                                p.muted,
                                rgba(0xFFFFFF33),
                                cx,
                                |this, cx| {
                                    if let Some(key) = this.current_key.clone() {
                                        this.add_to_playlist(&key, cx);
                                    }
                                },
                            ))
                            .child(text_button(
                                "bar-rate",
                                RATES[self.rate_index].0.to_string(),
                                cx,
                                Box::new(|this, cx| this.cycle_rate(cx)),
                            ))
                            .child(
                                div()
                                    .id("bar-quality")
                                    .h(px(35.0))
                                    .min_w(px(40.0))
                                    .px(px(8.0))
                                    .rounded(px(10.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if self.quality_menu { p.accent } else { p.soft })
                                    .bg(rgba(0xFFFFFF08))
                                    .hover(move |style| style.bg(rgba(0xFFFFFF33)).text_color(p.text))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.quality_menu = !this.quality_menu;
                                        cx.notify();
                                    }))
                                    .child(QUALITIES[self.quality].to_string()),
                            )
                            .child(self.bar_icon(
                                "bar-eq".to_string(),
                                IconName::SlidersHorizontal,
                                if self.eq_open { p.accent } else { p.muted },
                                rgba(0xFFFFFF33),
                                cx,
                                |this, cx| {
                                    this.eq_open = !this.eq_open;
                                    cx.notify();
                                },
                            ))
                            .child(self.bar_icon(
                                "bar-mode".to_string(),
                                self.play_mode.icon(),
                                if self.play_mode == PlayMode::Sequential {
                                    p.muted
                                } else {
                                    p.accent
                                },
                                rgba(0xFFFFFF33),
                                cx,
                                |this, cx| this.cycle_play_mode(cx),
                            ))
                            .child(self.bar_icon(
                                "bar-lyrics".to_string(),
                                IconName::AudioLines,
                                if self.page == Page::Player {
                                    p.accent
                                } else {
                                    p.muted
                                },
                                rgba(0xFFFFFF33),
                                cx,
                                |this, cx| {
                                    if this.page == Page::Player {
                                        this.set_page(Page::Home, cx)
                                    } else {
                                        this.set_page(Page::Player, cx)
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("bar-mute")
                                            .w(px(26.0))
                                            .h(px(26.0))
                                            .rounded(px(6.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(move |style| style.bg(rgba(0xFFFFFF12)))
                                            .on_click(cx.listener(
                                                |this, _, window, cx| this.toggle_mute(window, cx),
                                            ))
                                            .child(glyph(volume_icon, 18.0, p.muted)),
                                    )
                                    .child(
                                        Slider::new(&self.volume_slider)
                                            .w(px(84.0))
                                            .bg(p.accent)
                                            .text_color(p.accent),
                                    ),
                            )
                            .child(self.bar_icon(
                                "bar-queue".to_string(),
                                IconName::ListChecks,
                                if self.queue_open { p.accent } else { p.soft },
                                rgba(0xFFFFFF33),
                                cx,
                                |this, cx| {
                                    this.queue_open = !this.queue_open;
                                    this.eq_open = false;
                                    this.quality_menu = false;
                                    cx.notify();
                                },
                            )),
                    ),
            )
            .into_any_element()
    }
}

/// 把全局逐字时间戳按归属时间挂到对应 LyricLine 上。
///
/// 传入的 `lines` 通常来自 LRC 解析（没有 words），传入的 `all_words` 来自 YRC Bundle（按时间排序）。
/// 按时间戳把每个 word 分配到 time <= word.time 的那一行里。
fn attach_words_to_lines(lines: &mut [crate::lyrics::LyricLine], all_words: &[WordSpan]) {
    if lines.is_empty() || all_words.is_empty() {
        return;
    }
    let n = lines.len();
    for word in all_words {
        // 找到 time <= word.time 的最后一行
        let idx = lines.partition_point(|l| l.time <= word.time + 0.02);
        let target = idx.checked_sub(1).unwrap_or(0);
        if word.time < lines[target].time - 0.02 {
            continue;
        }
        if target + 1 < n && word.time > lines[target + 1].time + 0.02 {
            // 更像属于下一行，但如果下一行的 time 也远大于 word.time，就挂到当前行
            let next = target + 1;
            if word.time >= lines[next].time - 0.02 {
                lines[next].words.push(word.clone());
            } else {
                lines[target].words.push(word.clone());
            }
        } else {
            lines[target].words.push(word.clone());
        }
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(self.data.settings.accent);
        self.sync_progress_slider(window, cx);
        // 热键改动的音量回写到滑条
        if let Some(value) = self.pending_volume_sync.take() {
            self.volume_slider
                .update(cx, |state, cx| state.set_value(value, window, cx));
        }
        let status = self.status.clone();

        let mosaic_wall =
            self.page == Page::Wall && self.data.settings.wall_style.min(2) == 0;
        // 背景图：音乐墙可单独指定壁纸，其余页面用全局背景
        let mut bg_source = if self.page == Page::Wall && !self.data.settings.wall_bg.is_empty() {
            self.data.settings.wall_bg.clone()
        } else {
            self.data.settings.bg_image.clone()
        };
        if mosaic_wall {
            if let Some(path) = self.mosaic_wall_background() {
                bg_source = path;
            }
        }

        let mut root = div()
            .w_full()
            .h_full()
            .relative()
            .overflow_hidden()
            .bg(p.bg);

        if !bg_source.is_empty() {
            root = root.child(
                div()
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .w_full()
                    .h_full()
                    .child(
                        img(PathBuf::from(&bg_source))
                            .w_full()
                            .h_full()
                            .object_fit(ObjectFit::Cover),
                    ),
            );
        }
        if !bg_source.is_empty() || mosaic_wall {
            let mask_strength = if mosaic_wall {
                self.data.settings.bg_mask.clamp(0.0, 1.0).max(0.58)
            } else {
                self.data.settings.bg_mask.clamp(0.0, 1.0)
            };
            let mask = (mask_strength * 255.0).round() as u32;
            root = root.child(
                div()
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .w_full()
                    .h_full()
                    .bg(rgba((0x0A0B10 << 8) | mask)),
            );
        }

        root = root
            .child(
                div()
                    .absolute()
                    .top(px(-180.0))
                    .left(px(120.0))
                    .w(px(560.0))
                    .h(px(560.0))
                    .rounded_full()
                    .bg(p.accent_dim)
                    .opacity(if mosaic_wall { 0.12 } else { 0.32 }),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(-240.0))
                    .right(px(-140.0))
                    .w(px(560.0))
                    .h(px(560.0))
                    .rounded_full()
                    .bg(rgba(0x48849612))
                    .opacity(if mosaic_wall { 0.25 } else { 1.0 }),
            );

        if self.page == Page::BiliVideo {
            root = root.child(self.render_bili_video(window, cx));
            // 视频页按帧刷新：每帧同步一次画面和进度
            if !self.video_pumping {
                self.video_pumping = true;
                cx.on_next_frame(window, |this, window, cx| this.pump_video(window, cx));
            }
        } else if self.page == Page::Player {
            root = root.child(
                div()
                    .relative()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(self.render_player(window, cx))
                    .child(self.bottom_bar(window, cx)),
            );
        } else if self.page == Page::Settings {
            // 设置页：原版是弹窗，渲染在全屏遮罩上覆盖当前界面
            root = root.child(
                div()
                    .relative()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .w_full()
                            .flex()
                            .flex_col()
                            .child(self.topbar(window, cx))
                            .child(div().flex_1().min_h(px(0.0))),
                    )
                    .child(self.bottom_bar(window, cx))
                    .child(self.render_settings(window, cx)),
            );
        } else {
            let content = self.page_content(window, cx);
            let topbar = self.topbar(window, cx);
            let bottom = self.bottom_bar(window, cx);
            let sidebar = if self.sidebar_open {
                self.sidebar(cx)
            } else {
                div().into_any_element()
            };
            let expand = if self.sidebar_open {
                div().into_any_element()
            } else {
                div()
                    .id("sidebar-expand")
                    .absolute()
                    .top(px(16.0))
                    .left(px(2.0))
                    .w(px(16.0))
                    .h(px(58.0))
                    .rounded_r(px(8.0))
                    .bg(p.panel)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.accent_dim))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                    .child(glyph(IconName::ChevronRight, 12.0, p.soft))
                    .into_any_element()
            };
            root = root.child(
                div()
                    .relative()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(topbar)
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .w_full()
                            .flex()
                            .child(sidebar)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .relative()
                                    .child(
                                        div()
                                            .id("main-scroll")
                                            .w_full()
                                            .h_full()
                                            .overflow_y_scroll()
                                            .track_scroll(&self.wall_scroll)
                                            .p(px(24.0))
                                            .child(content),
                                    )
                                    .child(expand),
                            ),
                    )
                    .child(bottom),
            );
        }

        if !status.is_empty() {
            root = root.child(
                div()
                    .absolute()
                    .bottom(px(104.0))
                    .left(px(196.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(p.panel_strong)
                    .border(px(1.0))
                    .border_color(p.accent)
                    .text_size(px(10.0))
                    .text_color(p.accent)
                    .child(status),
            );
        }

        if self.eq_open {
            root = root.child(self.render_eq_panel(window, cx));
        }
        if self.quality_menu {
            root = root.child(self.render_quality_menu(cx));
        }
        if self.queue_open {
            root = root.child(self.render_queue_dismiss(cx));
            root = root.child(self.render_queue_panel(cx));
        }
        if self.ne_login_open {
            root = root.child(self.render_login_overlay(cx));
        }

        // 根节点接收键盘事件：录音热键 / 常规快捷键
        root.track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.recording_hotkey.is_some() {
                    let keystroke = &event.keystroke;
                    let key = keystroke.key.to_lowercase();
                    if key == "escape" {
                        this.recording_hotkey = None;
                        this.status = "已取消改键".to_string();
                        cx.notify();
                        return;
                    }
                    let mut parts = Vec::new();
                    if keystroke.modifiers.control {
                        parts.push("ctrl".to_string());
                    }
                    if keystroke.modifiers.alt {
                        parts.push("alt".to_string());
                    }
                    if keystroke.modifiers.shift {
                        parts.push("shift".to_string());
                    }
                    if keystroke.modifiers.platform {
                        parts.push("win".to_string());
                    }
                    if parts.is_empty() {
                        this.status = "全局热键需要至少一个修饰键（Ctrl / Alt / Shift / Win）"
                            .to_string();
                        cx.notify();
                        return;
                    }
                    let key_name = if key == " " {
                        "space".to_string()
                    } else {
                        key
                    };
                    parts.push(key_name);
                    let combo = parts.join("+");
                    this.capture_hotkey(combo, cx);
                    return;
                }
                // 常规快捷键：空格播放 / 暂停，左右方向键切歌
                match event.keystroke.key.as_str() {
                    "space" => {
                        if event.keystroke.modifiers.control
                            || event.keystroke.modifiers.alt
                            || event.keystroke.modifiers.platform
                        {
                            return;
                        }
                        this.toggle_play(cx);
                    }
                    // 视频页：左右键当快进快退，Esc 退出
                    "left" if this.page == Page::BiliVideo => this.seek_video_by(-10.0, cx),
                    "right" if this.page == Page::BiliVideo => this.seek_video_by(10.0, cx),
                    // F9：视频页的预读/卡顿诊断信息
                    "f9" if this.page == Page::BiliVideo => {
                        this.video_stats = !this.video_stats;
                        cx.notify();
                    }
                    "left" if event.keystroke.modifiers.control => this.advance(-1, cx),
                    "right" if event.keystroke.modifiers.control => this.advance(1, cx),
                    "escape" => {
                        if this.page == Page::BiliVideo {
                            this.close_bili_video(window, cx);
                            return;
                        }
                        this.eq_open = false;
                        this.queue_open = false;
                        this.quality_menu = false;
                        this.lyric_menu = false;
                        this.ne_login_open = false;
                        cx.notify();
                    }
                    _ => {}
                }
                let _ = window;
            }))
    }
}

impl AppView {
    fn sync_progress_slider(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scrubbing {
            return;
        }
        let value = if self.duration > 0.0 {
            (self.position / self.duration * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };
        let current = self.progress_slider.read(cx).value().start();
        if (current - value).abs() > 0.05 {
            self.progress_slider
                .update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    const EQ_PRESETS: &'static [(&'static str, &'static str)] = &[
        ("flat", "原声"),
        ("pop", "流行"),
        ("rock", "摇滚"),
        ("jazz", "爵士"),
        ("classical", "古典"),
        ("bass", "重低音"),
        ("vocal", "人声"),
        ("electronic", "电子"),
        ("hiphop", "嘻哈"),
        ("acoustic", "原声吉他"),
        ("metal", "金属"),
        ("night", "夜间"),
        ("auto", "AI调音"),
    ];

    /// 原版独立登录浮层（#ne-login-overlay）：全屏遮罩 + 居中卡片 + 二维码。
    fn render_login_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let logged = !self.data.settings.ne_cookie.trim().is_empty();
        let nickname = self.data.settings.ne_nickname.clone();
        let status = if self.ne_qr_status.is_empty() {
            "等待扫码".to_string()
        } else {
            self.ne_qr_status.clone()
        };

        let qr_el: AnyElement = if !self.ne_qr_matrix.is_empty() {
            let n = self.ne_qr_matrix.len();
            let total = 220.0;
            let inset = 10.0;
            let cell = (total - inset * 2.0) / n as f32;
            let mut rows: Vec<AnyElement> = Vec::with_capacity(n);
            for row_bits in &self.ne_qr_matrix {
                let mut cells: Vec<AnyElement> = Vec::with_capacity(n);
                for &bit in row_bits {
                    let color = if bit { rgb(0x101010) } else { rgb(0xFFFFFF) };
                    cells.push(
                        div()
                            .w(px(cell))
                            .h(px(cell))
                            .flex_shrink_0()
                            .bg(color)
                            .into_any_element(),
                    );
                }
                rows.push(div().flex().flex_shrink_0().children(cells).into_any_element());
            }
            div()
                .p(px(inset))
                .bg(rgb(0xFFFFFF))
                .rounded(px(10.0))
                .flex()
                .flex_col()
                .children(rows)
                .into_any_element()
        } else {
            div()
                .w(px(220.0))
                .h(px(220.0))
                .rounded(px(10.0))
                .bg(rgba(0xFFFFFF10))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(p.muted)
                        .child("正在生成二维码..."),
                )
                .into_any_element()
        };

        let body: AnyElement = if logged {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.0))
                .child(glyph(IconName::User, 40.0, p.accent))
                .child(
                    div()
                        .text_size(px(14.0))
                        .text_color(p.text)
                        .child(format!(
                            "已登录：{}",
                            if nickname.trim().is_empty() {
                                "网易云用户".to_string()
                            } else {
                                nickname
                            }
                        )),
                )
                .child(
                    div()
                        .id("login-logout")
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(rgba(0xFFFFFF10))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(0xFFFFFF1C)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ne_logout(cx);
                            this.ne_login_open = false;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(p.soft)
                                .child("退出登录"),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.0))
                .child(qr_el)
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.soft)
                        .child(status),
                )
                .child(
                    div()
                        .id("login-refresh")
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(rgba(0xFFFFFF10))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(0xFFFFFF1C)))
                        .on_click(cx.listener(|this, _, _, cx| this.ne_start_qr_login(cx)))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(p.soft)
                                .child("刷新二维码"),
                        ),
                )
                .child(if !self.ne_qr_matrix.is_empty() && !self.ne_qr_polling {
                    div()
                        .id("login-poll")
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(rgba(0xFFFFFF10))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(0xFFFFFF1C)))
                        .on_click(cx.listener(|this, _, _, cx| this.ne_begin_polling(cx)))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(p.soft)
                                .child("开始扫码"),
                        )
                        .into_any_element()
                } else {
                    div().into_any_element()
                })
                .into_any_element()
        };

        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000A6))
            .occlude()
            .child(
                div()
                    .w(px(320.0))
                    .p(px(22.0))
                    .rounded(px(16.0))
                    .bg(p.panel_strong)
                    .border(px(1.0))
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text)
                                    .child("网易云扫码登录"),
                            )
                            .child(
                                div()
                                    .id("login-close")
                                    .w(px(26.0))
                                    .h(px(26.0))
                                    .rounded(px(7.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.ne_login_open = false;
                                        cx.notify();
                                    }))
                                    .child(glyph(IconName::X, 14.0, p.muted)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child("打开网易云音乐 APP 扫描下方二维码"),
                    )
                    .child(body),
            )
            .into_any_element()
    }

    /// 底部进度条右端的小「视频」图标：B 站视频退出后声音还在放时，
    /// 点它把画面接回当前播放位置。
    fn video_return_chip(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        if self.page == Page::BiliVideo || !self.current_is_bili_video() {
            return div().into_any_element();
        }
        div()
            .id("bar-open-video")
            .absolute()
            .occlude()
            .right(px(4.0))
            .top(px(-5.0))
            .h(px(18.0))
            .px(px(6.0))
            .rounded_full()
            .bg(rgba(0x08090FEE))
            .border(px(1.0))
            .border_color(rgba(0xFFFFFF2E))
            .flex()
            .items_center()
            .gap(px(4.0))
            .cursor_pointer()
            .hover(move |style| style.bg(p.accent_dim))
            .on_click(cx.listener(|this, _, _, cx| this.return_to_bili_video(cx)))
            .child(glyph(IconName::Video, 11.0, p.soft))
            .child(
                div()
                    .text_size(px(9.5))
                    .text_color(p.soft)
                    .child("视频"),
            )
            .into_any_element()
    }

    /// 播放列表面板打开时垫一层透明层：点面板以外的地方即关闭。
    fn render_queue_dismiss(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("queue-dismiss")
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .w_full()
            .h_full()
            .occlude()
            .on_click(cx.listener(|this, _, _, cx| {
                this.queue_open = false;
                cx.notify();
            }))
            .into_any_element()
    }

    /// 原版「当前播放」列表面板
    fn render_queue_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut rows = Vec::new();
        for (i, key) in self.queue.iter().enumerate() {
            let song = self.song_by_key(key);
            let title = song
                .map(|s| s.title.clone())
                .unwrap_or_else(|| key.clone());
            let artist = song.map(|s| s.artist.clone()).unwrap_or_default();
            let current = self.current_key.as_deref() == Some(key.as_str());
            let key_owned = key.clone();
            rows.push(
                div()
                    .id(format!("queue-row-{}", i))
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .cursor_pointer()
                    .bg(if current {
                        p.accent_dim
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |style| {
                        style.bg(if current {
                            p.accent_dim
                        } else {
                            rgba(0xFFFFFF12)
                        })
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let q = this.queue.clone();
                        this.play_key(key_owned.clone(), q, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(if current { p.accent } else { p.text })
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.muted)
                            .child(artist),
                    )
                    .into_any_element(),
            );
        }
        if rows.is_empty() {
            rows.push(
                div()
                    .p(px(12.0))
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child("播放列表为空")
                    .into_any_element(),
            );
        }
        let count = self.queue.len();
        div()
            .id("queue-panel")
            .absolute()
            .occlude()
            .bottom(px(104.0))
            .right(px(24.0))
            .w(px(320.0))
            .h(px(420.0))
            .bg(p.panel_strong)
            .border(px(1.0))
            .border_color(p.border)
            .rounded(px(12.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(14.0))
                    .py(px(10.0))
                    .border_b(px(1.0))
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child(format!("当前播放（{}）", count)),
                    )
                    .child(
                        div()
                            .id("queue-clear")
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.queue.clear();
                                cx.notify();
                            }))
                            .child(glyph(IconName::Delete, 13.0, p.muted))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child("清空"),
                            ),
                    ),
            )
            .child(
                div()
                    .id("queue-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .p(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(rows),
            )
            .into_any_element()
    }

    /// 原版音质下拉菜单（点击播放栏音质按钮弹出）
    fn render_quality_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);
        let mut items = Vec::new();
        for (i, q) in QUALITIES.iter().enumerate() {
            let active = self.quality == i;
            items.push(
                div()
                    .id(format!("quality-opt-{}", i))
                    .w_full()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .bg(if active {
                        p.accent_dim
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |style| {
                        style.bg(if active {
                            p.accent_dim
                        } else {
                            rgba(0xFFFFFF14)
                        })
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.quality = i;
                        this.quality_menu = false;
                        this.status = format!("音质：{}", QUALITIES[i]);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(if active { p.accent } else { p.soft })
                            .child((*q).to_string()),
                    )
                    .child(if active {
                        glyph(IconName::Check, 14.0, p.accent)
                    } else {
                        div().into_any_element()
                    })
                    .into_any_element(),
            );
        }
        div()
            .id("quality-menu")
            .absolute()
            .occlude()
            .bottom(px(104.0))
            .right(px(210.0))
            .w(px(150.0))
            .bg(p.panel_strong)
            .border(px(1.0))
            .border_color(p.border)
            .rounded(px(10.0))
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(items)
            .into_any_element()
    }

    fn render_eq_panel(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(self.data.settings.accent);

        // 13 个预设按钮
        let preset_buttons: Vec<_> = Self::EQ_PRESETS
            .iter()
            .map(|(key, label)| {
                let label_u8 = label.to_string();
                let key_u8 = *key;
                let id = format!("eq-preset-{}", key);
                div()
                    .id(id)
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(9.0))
                    .text_color(p.soft)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(0xFFFFFF14)).text_color(p.text))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_eq_preset(key_u8, window, cx);
                    }))
                    .child(label_u8)
                    .into_any_element()
            })
            .collect();

        // 10 个频段滑块
        let mut band_sliders = Vec::new();
        for (i, entity) in self.eq_sliders.iter().enumerate() {
            let label = EQ_LABELS[i];
            let slider = Slider::new(entity)
                .w(px(32.0))
                .bg(p.accent)
                .text_color(p.accent);
            let val = entity.read(cx).value().start();
            let val_str = format!("{:+.1}", val);
            band_sliders.push(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(8.5))
                            .text_color(p.soft)
                            .child(val_str),
                    )
                    .child(slider)
                    .child(
                        div()
                            .text_size(px(8.5))
                            .text_color(p.muted)
                            .child(label),
                    )
                    .into_any_element(),
            );
        }

        let close_btn = div()
            .id("eq-close")
            .w(px(22.0))
            .h(px(22.0))
            .rounded(px(5.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(rgba(0xFFFFFF14)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.eq_open = false;
                cx.notify();
            }))
            .child(glyph(IconName::X, 10.0, p.muted));

        div()
            .id("eq-panel")
            .absolute()
            .occlude()
            .bottom(px(104.0))
            .right(px(24.0))
            .w(px(400.0))
            .bg(p.panel_strong)
            .border(px(1.0))
            .border_color(p.border)
            .rounded(px(12.0))
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child("均衡器"),
                    )
                    .child(close_btn),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(5.0))
                    .children(preset_buttons),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .gap(px(2.0))
                    .children(band_sliders),
            )
            .into_any_element()
    }
}

/// 把主题色转成 0xRRGGBB，供独立的悬浮窗使用。
fn accent_argb(color: Rgba) -> u32 {
    let r = (color.r.clamp(0.0, 1.0) * 255.0) as u32;
    let g = (color.g.clamp(0.0, 1.0) * 255.0) as u32;
    let b = (color.b.clamp(0.0, 1.0) * 255.0) as u32;
    (r << 16) | (g << 8) | b
}

/// 按字符数截断长标题，避免封面墙卡片被撑开。
fn ellipsis(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max_chars {
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

fn cover_color(seed: &str) -> Rgba {    let colors = [
        rgb(0x1D3A43),
        rgb(0x2A2440),
        rgb(0x3A2B25),
        rgb(0x203229),
        rgb(0x232D45),
        rgb(0x35242F),
    ];
    let mut hash = 0usize;
    for byte in seed.as_bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(*byte as usize);
    }
    colors[hash % colors.len()]
}

/// 播放量格式化，与原版 formatPlayCount 一致（亿 / 万）。
fn format_play_count(count: u64) -> String {
    if count >= 100_000_000 {
        format!("{:.1}亿", count as f64 / 100_000_000.0)
    } else if count >= 10_000 {
        format!("{:.1}万", count as f64 / 10_000.0)
    } else {
        count.to_string()
    }
}
