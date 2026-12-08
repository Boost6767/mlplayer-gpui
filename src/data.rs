use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lofty::{Accessor, AudioFile, ItemKey, TaggedFileExt};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "opus", "m4a", "aac", "alac", "aiff", "aif",
];
const LYRIC_EXTS: &[&str] = &["lrc", "txt", "srt", "vtt"];
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Song {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
    pub cover: Option<String>,
    pub lyric: String,
    pub added_at: i64,
    /// local / netease / qishui / bilibili
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub remote_id: String,
    #[serde(default)]
    pub remote_pic: String,
    /// 在线歌曲解析并缓存到本地后的音频路径
    #[serde(default)]
    pub local: Option<String>,
}

impl Song {
    pub fn duration_text(&self) -> String {
        format_time(self.duration)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub songs: Vec<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecentPlay {
    pub path: String,
    pub at: i64,
    #[serde(default)]
    pub song: Option<Song>,
}

fn default_auto_scroll() -> bool {
    true
}

fn default_eq() -> Vec<f32> {
    vec![0.0; 10]
}

fn default_float_font() -> f32 {
    34.0
}

fn default_lyric_font() -> f32 {
    22.0
}

/// 默认 720P：未登录访客能拿到的最稳一档，1080P 以上需要 B 站登录态
fn default_bili_quality() -> u32 {
    64
}

fn default_bg_mask() -> f32 {
    0.35
}

fn default_true() -> bool {
    true
}

/// 音乐墙布局：0 马赛克封面墙 / 1 海报墙 / 2 胶片墙
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub library_folder: String,
    pub volume: f32,
    pub accent: usize,
    pub repeat_all: bool,
    pub search_history: Vec<String>,
    #[serde(default)]
    pub play_mode: u8,
    #[serde(default)]
    pub rate_index: usize,
    #[serde(default)]
    pub lyric_offset: f64,
    #[serde(default = "default_auto_scroll")]
    pub lyric_auto_scroll: bool,
    /// 歌词页字号，12~128
    #[serde(default = "default_lyric_font")]
    pub lyric_font: f32,
    /// B 站视频清晰度（qn 码）：16=360P 32=480P 64=720P 80=1080P 112=1080P+ 116=1080P60 120=4K
    #[serde(default = "default_bili_quality")]
    pub bili_quality: u32,
    #[serde(default)]
    pub ne_cookie: String,
    #[serde(default)]
    pub ne_user_id: String,
    #[serde(default)]
    pub ne_nickname: String,
    #[serde(default = "default_eq")]
    pub eq: Vec<f32>,
    #[serde(default)]
    pub download_dir: String,
    #[serde(default)]
    pub download_write_lrc: bool,
    // --- 外观：背景图与模糊/遮罩/灰度 ---
    /// 用户选择的原始背景图
    #[serde(default)]
    pub bg_source: String,
    /// 已预处理（模糊/灰度）后的背景图路径
    #[serde(default)]
    pub bg_image: String,
    #[serde(default)]
    pub bg_blur: f32,
    #[serde(default = "default_bg_mask")]
    pub bg_mask: f32,
    #[serde(default)]
    pub bg_gray: f32,
    // --- 音乐墙 ---
    #[serde(default)]
    pub wall_style: u8,
    #[serde(default)]
    pub wall_bg: String,
    // --- 播放行为 ---
    /// 记忆播放：记住每首歌的进度，下次从上次位置继续
    #[serde(default)]
    pub resume_play: bool,
    /// 切歌 / 暂停 / 继续时淡入淡出
    #[serde(default = "default_true")]
    pub fade: bool,
    // --- 悬浮歌词 ---
    #[serde(default)]
    pub float_lyric: bool,
    #[serde(default)]
    pub float_locked: bool,
    #[serde(default = "default_float_font")]
    pub float_font: f32,
    /// 全局热键：action -> 按键描述，例如 "ctrl+alt+space"
    #[serde(default)]
    pub hotkeys: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            library_folder: String::new(),
            volume: 0.72,
            accent: 0,
            repeat_all: true,
            search_history: Vec::new(),
            play_mode: 0,
            rate_index: 0,
            lyric_offset: 0.0,
            lyric_auto_scroll: true,
            lyric_font: 22.0,
            bili_quality: 64,
            ne_cookie: String::new(),
            ne_user_id: String::new(),
            ne_nickname: String::new(),
            eq: vec![0.0; 10],
            download_dir: String::new(),
            download_write_lrc: false,
            bg_image: String::new(),
            bg_source: String::new(),
            bg_blur: 0.0,
            bg_mask: 0.35,
            bg_gray: 0.0,
            wall_style: 0,
            wall_bg: String::new(),
            resume_play: false,
            fade: true,
            float_lyric: false,
            float_locked: false,
            float_font: 34.0,
            hotkeys: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppData {
    pub songs: Vec<Song>,
    pub playlists: Vec<Playlist>,
    pub liked: BTreeSet<String>,
    pub recent: Vec<RecentPlay>,
    pub settings: Settings,
    /// 每首歌上次播放到的秒数（记忆播放）
    #[serde(default)]
    pub progress: BTreeMap<String, f64>,
}

impl Default for AppData {
    fn default() -> Self {
        Self {
            songs: Vec::new(),
            playlists: Vec::new(),
            liked: BTreeSet::new(),
            recent: Vec::new(),
            settings: Settings::default(),
            progress: BTreeMap::new(),
        }
    }
}

impl AppData {
    pub fn load() -> Self {
        let path = state_path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut data = serde_json::from_str::<Self>(&raw).unwrap_or_default();
        data.settings.volume = data.settings.volume.clamp(0.0, 1.0);
        data
    }

    pub fn save(&self) {
        let path = state_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, text);
        }
    }

    pub fn song(&self, key: &str) -> Option<&Song> {
        self.songs.iter().find(|song| song.path == key)
    }

    pub fn playlist(&self, id: &str) -> Option<&Playlist> {
        self.playlists.iter().find(|playlist| playlist.id == id)
    }

    pub fn playlist_mut(&mut self, id: &str) -> Option<&mut Playlist> {
        self.playlists.iter_mut().find(|playlist| playlist.id == id)
    }

    pub fn liked_songs(&self) -> Vec<&Song> {
        self.songs
            .iter()
            .filter(|song| self.liked.contains(&song.path))
            .collect()
    }

    pub fn recent_songs(&self, limit: usize) -> Vec<&Song> {
        let mut rows = self.recent.iter().collect::<Vec<_>>();
        rows.sort_by_key(|row| std::cmp::Reverse(row.at));
        let mut seen = BTreeSet::new();
        rows.into_iter()
            .filter_map(|row| {
                if !seen.insert(row.path.as_str()) {
                    return None;
                }
                self.song(&row.path).or(row.song.as_ref())
            })
            .take(limit)
            .collect()
    }

    pub fn push_recent(&mut self, song: &Song) {
        let now = now_secs();
        let snapshot = if song.source == "local" {
            None
        } else {
            let mut snapshot = song.clone();
            snapshot.lyric.clear();
            Some(snapshot)
        };
        self.recent.insert(
            0,
            RecentPlay {
                path: song.path.clone(),
                at: now,
                song: snapshot,
            },
        );
        if self.recent.len() > 1000 {
            self.recent.truncate(1000);
        }
    }

    pub fn toggle_like(&mut self, key: &str) -> bool {
        if self.liked.contains(key) {
            self.liked.remove(key);
            false
        } else {
            self.liked.insert(key.to_string());
            true
        }
    }

    pub fn create_playlist(&mut self, name: &str) -> String {
        let clean = if name.trim().is_empty() {
            "新建歌单".to_string()
        } else {
            name.trim().to_string()
        };
        let id = format!("pl-{}", now_millis());
        self.playlists.insert(
            0,
            Playlist {
                id: id.clone(),
                name: clean,
                songs: Vec::new(),
                created_at: now_secs(),
            },
        );
        id
    }

    pub fn add_to_playlist(&mut self, playlist_id: &str, song_key: &str) -> bool {
        let Some(playlist) = self.playlist_mut(playlist_id) else {
            return false;
        };
        if playlist.songs.iter().any(|key| key == song_key) {
            return false;
        }
        playlist.songs.push(song_key.to_string());
        true
    }

    pub fn remove_from_playlist(&mut self, playlist_id: &str, song_key: &str) {
        if let Some(playlist) = self.playlist_mut(playlist_id) {
            playlist.songs.retain(|key| key != song_key);
        }
    }

    pub fn delete_playlist(&mut self, playlist_id: &str) {
        self.playlists.retain(|playlist| playlist.id != playlist_id);
    }

    pub fn playlist_songs(&self, playlist_id: &str) -> Vec<&Song> {
        let Some(playlist) = self.playlist(playlist_id) else {
            return Vec::new();
        };
        playlist
            .songs
            .iter()
            .filter_map(|key| self.song(key))
            .collect()
    }

    pub fn search_songs(&self, query: &str) -> Vec<&Song> {
        let terms = search_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        self.songs
            .iter()
            .filter(|song| {
                search_fields_match(
                    &terms,
                    &[&song.title, &song.artist, &song.album, &song.path],
                )
            })
            .collect()
    }

    pub fn search_playlists(&self, query: &str) -> Vec<&Playlist> {
        let terms = search_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        self.playlists
            .iter()
            .filter(|playlist| search_fields_match(&terms, &[&playlist.name]))
            .collect()
    }

    pub fn artists(&self) -> Vec<(String, Vec<String>)> {
        let mut map = std::collections::BTreeMap::<String, Vec<String>>::new();
        for song in &self.songs {
            let artist = if song.artist.trim().is_empty() {
                "未知歌手".to_string()
            } else {
                song.artist.clone()
            };
            map.entry(artist).or_default().push(song.path.clone());
        }
        map.into_iter().collect()
    }

    pub fn albums(&self) -> Vec<(String, Vec<String>)> {
        let mut map = std::collections::BTreeMap::<String, Vec<String>>::new();
        for song in &self.songs {
            let album = if song.album.trim().is_empty() {
                "未知专辑".to_string()
            } else {
                song.album.clone()
            };
            map.entry(album).or_default().push(song.path.clone());
        }
        map.into_iter().collect()
    }

    pub fn total_minutes(&self) -> u64 {
        self.songs
            .iter()
            .map(|song| song.duration as u64)
            .sum::<u64>()
            / 60
    }

    pub fn add_search_history(&mut self, query: &str) {
        let clean = query.trim();
        if clean.is_empty() {
            return;
        }
        self.settings.search_history.retain(|item| item != clean);
        self.settings.search_history.insert(0, clean.to_string());
        self.settings.search_history.truncate(10);
    }

    /// 记录播放进度：开头 5 秒内、结尾 5 秒内不记录，避免「秒回结尾」。
    pub fn remember_position(&mut self, key: &str, position: f64, total: f64) {
        if key.is_empty() {
            return;
        }
        if position < 5.0 || (total > 0.0 && position > total - 5.0) {
            self.progress.remove(key);
            return;
        }
        self.progress.insert(key.to_string(), position);
    }

    pub fn resume_position(&self, key: &str) -> f64 {
        self.progress.get(key).copied().unwrap_or(0.0)
    }

    pub fn forget_position(&mut self, key: &str) {
        self.progress.remove(key);
    }
}

fn search_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

fn search_fields_match(terms: &[String], fields: &[&str]) -> bool {
    let fields = fields
        .iter()
        .map(|field| field.to_lowercase())
        .collect::<Vec<_>>();
    terms
        .iter()
        .all(|term| fields.iter().any(|field| field.contains(term)))
}

pub fn scan_library(folder: &str) -> anyhow::Result<Vec<Song>> {
    let root = Path::new(folder);
    if !root.is_dir() {
        anyhow::bail!("文件夹不存在：{folder}");
    }
    let rules = IgnoreRules::load(root);
    let mut songs = Vec::new();
    let walker = WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            // 隐藏文件 / 隐藏目录一律跳过
            if name.starts_with('.') {
                return false;
            }
            let rel = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");
            !rules.matches(&rel, &name)
        });
    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_lowercase();
        if !AUDIO_EXTS.contains(&ext.as_str()) {
            continue;
        }
        if let Some(song) = read_song(path) {
            songs.push(song);
        }
    }
    songs.sort_by(|a, b| {
        a.artist
            .to_lowercase()
            .cmp(&b.artist.to_lowercase())
            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    Ok(songs)
}

/// `.mlboxignore`（兼容历史命名 `.foliaignore`）忽略规则：每行一个通配符模式。
pub struct IgnoreRules {
    patterns: Vec<String>,
}

impl IgnoreRules {
    fn load(root: &Path) -> Self {
        let mut patterns = Vec::new();
        for name in [".mlboxignore", ".foliaignore"] {
            let path = root.join(name);
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                    continue;
                }
                patterns.push(line.trim_end_matches('/').replace('\\', "/"));
            }
        }
        Self { patterns }
    }

    /// 相对路径或文件名任一命中即忽略。
    fn matches(&self, rel: &str, name: &str) -> bool {
        self.patterns
            .iter()
            .any(|pattern| glob_match(pattern, rel) || glob_match(pattern, name))
    }
}

/// 极简 glob：支持 `*`（任意长度）与 `?`（单字符），大小写不敏感。
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let text = text.to_lowercase();
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn read_song(path: &Path) -> Option<Song> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("未知歌曲")
        .to_string();
    let mut title = String::new();
    let mut artist = String::new();
    let mut album = String::new();
    let mut duration = 0.0;
    let mut embedded_cover = None;
    let mut embedded_lyric = String::new();
    let mut tagged = lofty::read_from_path(path).ok();

    if let Some(file) = tagged.as_mut() {
        duration = file.properties().duration().as_secs_f64();
        // 合并所有标签（ID3v1 / ID3v2 / Vorbis / MP4），字段缺失时互相补全。
        for tag in file.tags() {
            if title.trim().is_empty() {
                if let Some(value) = tag.title().filter(|value| !value.trim().is_empty()) {
                    title = value.trim().to_string();
                }
            }
            if artist.trim().is_empty() {
                if let Some(value) = tag.artist().filter(|value| !value.trim().is_empty()) {
                    artist = value.trim().to_string();
                }
            }
            if album.trim().is_empty() {
                if let Some(value) = tag.album().filter(|value| !value.trim().is_empty()) {
                    album = value.trim().to_string();
                }
            }
            if embedded_cover.is_none() {
                if let Some(picture) = tag.pictures().first() {
                    embedded_cover = Some((
                        picture.data().to_vec(),
                        picture.mime_type().map(|mime| mime.as_str().to_string()),
                    ));
                }
            }
            if embedded_lyric.trim().is_empty() {
                if let Some(value) = tag.get_string(&ItemKey::Lyrics) {
                    if !value.trim().is_empty() {
                        embedded_lyric = value.to_string();
                    }
                }
            }
        }
        if artist.trim().is_empty() {
            for tag in file.tags() {
                if let Some(value) = tag.get_string(&ItemKey::AlbumArtist) {
                    if !value.trim().is_empty() {
                        artist = value.trim().to_string();
                        break;
                    }
                }
            }
        }
    }

    // 标签缺失时从文件名兜底，例如「歌手 - 歌名」「01. 歌名」。
    let (stem_title, stem_artist) = parse_file_stem(&stem);
    if title.trim().is_empty() {
        title = stem_title;
    }
    if artist.trim().is_empty() {
        artist = stem_artist;
    }
    if artist.trim().is_empty() {
        artist = "未知歌手".to_string();
    }

    let parent = path.parent().unwrap_or(Path::new("."));
    let mut cover = find_sidecar_image(parent, &stem)
        .or_else(|| find_folder_image(parent))
        .map(|path| path.to_string_lossy().to_string());
    if cover.is_none() {
        if let Some((data, mime)) = embedded_cover {
            cover = write_cover_cache(path, &data, mime.as_deref());
        }
    }

    let lyric = find_lyric(parent, &stem).unwrap_or(embedded_lyric);
    let added_at = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_else(now_secs);

    Some(Song {
        path: path.to_string_lossy().to_string(),
        title,
        artist,
        album,
        duration,
        cover,
        lyric,
        added_at,
        source: "local".to_string(),
        remote_id: String::new(),
        remote_pic: String::new(),
        local: None,
    })
}

/// 从文件名推断「歌名 / 歌手」，去掉常见音轨编号前缀。
fn parse_file_stem(stem: &str) -> (String, String) {
    let stem = stem.trim();
    let (artist, mut title) = match stem.split_once(" - ") {
        Some((left, right)) => {
            let left = left.trim();
            if left.chars().all(|c| c.is_ascii_digit()) {
                (String::new(), right.trim().to_string())
            } else {
                (left.to_string(), right.trim().to_string())
            }
        }
        None => (String::new(), stem.to_string()),
    };
    let stripped = title
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start_matches(['.', '-', '_', ' ', ']', ')'])
        .trim()
        .to_string();
    if !stripped.is_empty() {
        title = stripped;
    }
    (title, artist)
}

fn find_sidecar_image(parent: &Path, stem: &str) -> Option<PathBuf> {
    IMAGE_EXTS.iter().find_map(|ext| {
        let path = parent.join(format!("{stem}.{ext}"));
        path.is_file().then_some(path)
    })
}

fn find_folder_image(parent: &Path) -> Option<PathBuf> {
    ["cover", "folder", "front", "album"]
        .iter()
        .find_map(|stem| find_sidecar_image(parent, stem))
}

fn find_lyric(parent: &Path, stem: &str) -> Option<String> {
    LYRIC_EXTS.iter().find_map(|ext| {
        let path = parent.join(format!("{stem}.{ext}"));
        if !path.is_file() {
            return None;
        }
        read_lyric_file(&path).filter(|text| !text.trim().is_empty())
    })
}

fn read_lyric_file(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        decode_utf16(&bytes[2..], true)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        decode_utf16(&bytes[2..], false)
    } else if let Ok(text) = String::from_utf8(bytes.clone()) {
        text
    } else {
        let (text, _, _) = encoding_rs::GBK.decode(&bytes);
        text.to_string()
    };
    Some(text.trim_start_matches('\u{feff}').to_string())
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

fn write_cover_cache(audio_path: &Path, data: &[u8], mime: Option<&str>) -> Option<String> {
    let mut hasher = DefaultHasher::new();
    audio_path.hash(&mut hasher);
    data.len().hash(&mut hasher);
    let name = format!("{:x}", hasher.finish());
    let ext = match mime {
        Some("image/png") => "png",
        Some("image/webp") => "webp",
        Some("image/gif") => "gif",
        _ => "jpg",
    };
    let cache = state_path().parent()?.join("covers");
    fs::create_dir_all(&cache).ok()?;
    let target = cache.join(format!("{name}.{ext}"));
    if !target.exists() {
        fs::write(&target, data).ok()?;
    }
    Some(target.to_string_lossy().to_string())
}

pub fn state_path() -> PathBuf {
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("MLPlayerGPUI").join("state.json")
}

pub fn covers_dir() -> PathBuf {
    state_path()
        .parent()
        .map(|parent| parent.join("covers"))
        .unwrap_or_else(std::env::temp_dir)
}

/// 背景图预处理：按模糊 / 灰度参数生成一张可直接铺满窗口的缓存图。
/// `blur` 与 `gray` 都是 0..1 的归一化强度。
pub fn prepare_background(source: &Path, blur: f32, gray: f32) -> Option<PathBuf> {
    let original = image::open(source).ok()?;
    // 背景铺满窗口不需要保留原图分辨率，先缩小以减少灰度和模糊的处理量。
    let mut image = if original.width() > 1920 || original.height() > 1200 {
        original.resize(1920, 1200, image::imageops::FilterType::Triangle)
    } else {
        original
    };

    let gray = gray.clamp(0.0, 1.0);
    if gray > 0.01 {
        let mut rgba = image.to_rgba8();
        for pixel in rgba.pixels_mut() {
            let [r, g, b, a] = pixel.0;
            let luma = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) as u8;
            pixel.0 = [
                lerp_u8(r, luma, gray),
                lerp_u8(g, luma, gray),
                lerp_u8(b, luma, gray),
                a,
            ];
        }
        image = image::DynamicImage::ImageRgba8(rgba);
    }

    let blur = blur.clamp(0.0, 1.0);
    if blur > 0.01 {
        let radius = blur * 26.0;
        let blurred = image::imageops::blur(&image.to_rgba8(), radius);
        image = image::DynamicImage::ImageRgba8(blurred);
    }

    static CACHE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let cache_dir = covers_dir();
    fs::create_dir_all(&cache_dir).ok()?;
    let sequence = CACHE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let target = cache_dir.join(format!(
        "background-{}-{}-{sequence}.png",
        std::process::id(),
        now_millis()
    ));
    image.save(&target).ok()?;
    Some(target)
}

fn lerp_u8(from: u8, to: u8, t: f32) -> u8 {
    (from as f32 + (to as f32 - from as f32) * t).clamp(0.0, 255.0) as u8
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "00:00".to_string();
    }
    let total = seconds as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artist: &str, album: &str) -> Song {
        Song {
            path: "C:/Music/blue-hour.mp3".to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration: 0.0,
            cover: None,
            lyric: String::new(),
            added_at: 0,
            source: "local".to_string(),
            remote_id: String::new(),
            remote_pic: String::new(),
            local: None,
        }
    }

    #[test]
    fn keyword_search_matches_terms_across_song_fields() {
        let data = AppData {
            songs: vec![song("Blue Hour", "The Midnight", "Endless Summer")],
            ..AppData::default()
        };

        assert_eq!(data.search_songs(" BLUE   midnight ").len(), 1);
        assert_eq!(data.search_songs("music blue").len(), 1);
        assert!(data.search_songs("blue missing").is_empty());
        assert!(data.search_songs("   ").is_empty());
    }

    #[test]
    fn playlist_search_matches_all_terms() {
        let mut data = AppData::default();
        data.playlists.push(Playlist {
            id: "night-drive".to_string(),
            name: "Night Drive".to_string(),
            songs: Vec::new(),
            created_at: 0,
        });

        assert_eq!(data.search_playlists("night drive").len(), 1);
        assert!(data.search_playlists("night chill").is_empty());
    }

    #[test]
    fn recent_history_counts_repeated_plays_but_lists_each_song_once() {
        let mut cloud_song = song("Blue Hour", "The Midnight", "Endless Summer");
        cloud_song.path = "netease://123".to_string();
        cloud_song.source = "netease".to_string();
        let mut data = AppData::default();

        data.push_recent(&cloud_song);
        data.push_recent(&cloud_song);

        assert_eq!(data.recent.len(), 2);
        let recent = data.recent_songs(10);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].path, cloud_song.path);
        assert_eq!(recent[0].title, cloud_song.title);
    }

    #[test]
    fn recent_history_loads_without_song_snapshots() {
        let recent: RecentPlay =
            serde_json::from_value(serde_json::json!({ "path": "old.mp3", "at": 1 })).unwrap();

        assert!(recent.song.is_none());
    }
}
