//! B 站在线音源：搜索、取视频信息、解析音频地址。
//!
//! 音频优先走 DASH（`fnval=16`，体积最小），缓存下来若 rodio 解不出来
//! （fMP4 分片解码不稳）再回退到 html5 渐进式 mp4。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;

use crate::net;

const REFERER: &str = "https://www.bilibili.com/";
const API: &str = "https://api.bilibili.com";

#[derive(Clone, Debug)]
pub struct Video {
    pub bvid: String,
    pub title: String,
    pub author: String,
    pub duration: f64,
    pub pic: String,
}

pub struct Resolved {
    pub audio: PathBuf,
    pub cover: Option<PathBuf>,
    pub duration: Option<f64>,
}

/// 访客标识 buvid3，拿到后整个进程复用；B 站接口没有它会被风控拦。
fn buvid3() -> Result<String, String> {
    static CACHE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(value) = cache.lock().map_err(|_| "访客标识缓存失效")?.clone() {
        return Ok(value);
    }
    let data = net::get_json(
        &format!("{API}/x/frontend/finger/spi"),
        &[],
        net::UA_PC,
        &[("Referer", REFERER)],
    )?;
    let value = data["data"]["b_3"].as_str().unwrap_or("").to_string();
    if value.is_empty() {
        return Err("B 站未返回访客标识".to_string());
    }
    *cache.lock().map_err(|_| "访客标识缓存失效")? = Some(value.clone());
    Ok(value)
}

fn bili_get(path_and_query: &str) -> Result<Value, String> {
    let cookie = format!("buvid3={}", buvid3()?);
    let data = net::get_json(
        &format!("{API}{path_and_query}"),
        &[],
        net::UA_PC,
        &[
            ("Referer", REFERER),
            ("Cookie", cookie.as_str()),
            ("Accept", "application/json"),
        ],
    )?;
    let code = data["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let message = data["message"].as_str().unwrap_or("未知原因");
        return Err(format!("B 站接口报错：{message}"));
    }
    Ok(data["data"].clone())
}

/// 搜索结果标题带 `<em class="keyword">` 这类高亮标签，去掉标签并还原实体。
fn strip_html(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    text.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

/// `"mm:ss"` / `"h:mm:ss"` → 秒。
fn parse_duration(raw: &str) -> f64 {
    let mut seconds = 0.0;
    for part in raw.split(':') {
        let Ok(value) = part.trim().parse::<f64>() else {
            return 0.0;
        };
        seconds = seconds * 60.0 + value;
    }
    seconds
}

fn abs_url(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = raw.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        raw.to_string()
    }
}

pub fn search(keyword: &str, limit: usize) -> Result<Vec<Video>, String> {
    let encoded = utf8_percent_encode(keyword, NON_ALPHANUMERIC).to_string();
    let data = bili_get(&format!(
        "/x/web-interface/search/type?search_type=video&keyword={encoded}&page=1"
    ))?;
    let mut videos = Vec::new();
    for item in data["result"].as_array().into_iter().flatten() {
        let bvid = item["bvid"].as_str().unwrap_or("");
        if bvid.is_empty() {
            continue;
        }
        videos.push(Video {
            bvid: bvid.to_string(),
            title: strip_html(item["title"].as_str().unwrap_or("")),
            author: item["author"].as_str().unwrap_or("").to_string(),
            duration: parse_duration(item["duration"].as_str().unwrap_or("")),
            pic: abs_url(item["pic"].as_str().unwrap_or("")),
        });
    }
    videos.truncate(limit.max(1));
    Ok(videos)
}

fn view(bvid: &str) -> Result<Value, String> {
    bili_get(&format!("/x/web-interface/view?bvid={bvid}"))
}

/// 读取 B 站视频字幕，并转换成现有同步歌词解析器可用的 LRC。
pub fn subtitle_lyrics(bvid: &str) -> Result<String, String> {
    let detail = view(bvid)?;
    let cid = detail["cid"]
        .as_i64()
        .ok_or_else(|| "B 站视频缺少 cid".to_string())?;
    let data = bili_get(&format!("/x/player/v2?bvid={bvid}&cid={cid}"))?;
    let subtitles = data["subtitle"]["subtitles"]
        .as_array()
        .into_iter()
        .flatten();
    let subtitle = subtitles
        .clone()
        .find(|item| {
            item["lan"]
                .as_str()
                .map(|language| language.starts_with("zh"))
                .unwrap_or(false)
        })
        .or_else(|| subtitles.into_iter().next());
    let Some(url) = subtitle
        .and_then(|item| item["subtitle_url"].as_str())
        .filter(|url| !url.is_empty())
    else {
        return Ok(String::new());
    };
    let subtitle = net::get_json(&abs_url(url), &[], net::UA_PC, &[("Referer", REFERER)])?;
    Ok(subtitle_to_lrc(&subtitle))
}

fn subtitle_to_lrc(subtitle: &Value) -> String {
    let lines = subtitle["body"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| {
            let time = line["from"].as_f64()?;
            let text = line["content"].as_str()?.trim();
            if !time.is_finite() || time < 0.0 || text.is_empty() {
                return None;
            }
            Some(format!(
                "[{:02}:{:05.2}]{}",
                (time / 60.0).floor() as u64,
                time % 60.0,
                text
            ))
        })
        .collect::<Vec<_>>();
    lines.join("\n")
}

/// DASH 音频轨，挑带宽最大的一条。
fn dash_audio(bvid: &str, cid: i64) -> Option<String> {
    let data = bili_get(&format!(
        "/x/player/playurl?bvid={bvid}&cid={cid}&fnval=16&fnver=0&fourk=0&qn=64"
    ))
    .ok()?;
    let mut best: Option<(String, i64)> = None;
    for item in data["dash"]["audio"].as_array().into_iter().flatten() {
        let Some(url) = item["baseUrl"]
            .as_str()
            .or_else(|| item["base_url"].as_str())
        else {
            continue;
        };
        let bandwidth = item["bandwidth"].as_i64().unwrap_or(0);
        if best
            .as_ref()
            .map(|current| bandwidth > current.1)
            .unwrap_or(true)
        {
            best = Some((url.to_string(), bandwidth));
        }
    }
    best.map(|item| item.0)
}

/// 可选的清晰度档位，从高到低排（下拉菜单按这个顺序展示）。
/// qn 是 B 站的清晰度编号，80 以上需要登录态，未登录时接口会自动降级。
pub const QUALITIES: &[(u32, &str)] = &[
    (120, "4K"),
    (116, "1080P60"),
    (112, "1080P+"),
    (80, "1080P"),
    (74, "720P60"),
    (64, "720P"),
    (32, "480P"),
    (16, "360P"),
];

pub fn quality_label(qn: u32) -> String {
    QUALITIES
        .iter()
        .find(|(code, _)| *code == qn)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| format!("qn{qn}"))
}

/// `qn` 指定清晰度（默认 720P）。B 站会按账号权限自动降级，
/// 实际拿到的档位放在 `VideoFile::quality` 里，界面上显示的就是真实档位。
/// 视频页通过 Range 转发渐进式 MP4，画面与音频都按需读取。
fn progressive_mp4(bvid: &str, cid: i64, qn: u32) -> Result<(Vec<String>, u32), String> {
    let data = bili_get(&format!(
        "/x/player/playurl?bvid={bvid}&cid={cid}&fnval=0&fnver=0&fourk=1&platform=pc&qn={qn}"
    ))?;
    let mut urls = Vec::new();
    if let Some(url) = data["durl"][0]["url"].as_str() {
        urls.push(url.to_string());
    }
    // 备用线路：主线路的 CDN 偶尔连不上
    for item in data["durl"][0]["backup_url"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(url) = item.as_str() {
            urls.push(url.to_string());
        }
    }
    if urls.is_empty() {
        return Err("B 站没有返回可播放地址".to_string());
    }
    let actual = data["quality"].as_u64().unwrap_or(qn as u64) as u32;
    Ok((urls, actual))
}

/// 依次尝试主线路和备用线路下载完整 MP4，全部失败才报错。
fn fetch_progressive(
    bvid: &str,
    cid: i64,
    qn: u32,
    target: &std::path::Path,
) -> Result<(), String> {
    let (urls, _) = progressive_mp4(bvid, cid, qn)?;
    fetch_progressive_urls(&urls, target)
}

fn fetch_progressive_urls(urls: &[String], target: &std::path::Path) -> Result<(), String> {
    let mut last = String::new();
    for url in urls {
        match net::download_to_file(url, target, net::UA_PC, &[("Referer", REFERER)]) {
            Ok(()) => return Ok(()),
            Err(error) => last = error,
        }
    }
    let _ = std::fs::remove_file(target);
    Err(last)
}

/// 后台把整段视频拉到缓存文件，成功返回缓存路径。
///
/// 同一个目标只允许有一个下载在跑，避免反复进出视频页时并发下同一份。
pub fn download_for_cache(urls: &[String], target: &std::path::Path) -> Option<PathBuf> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let in_flight = IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()));
    {
        let mut in_flight = in_flight.lock().unwrap_or_else(|error| error.into_inner());
        if target.exists() || !in_flight.insert(target.to_path_buf()) {
            return None;
        }
    }
    let result = fetch_progressive_urls(urls, target);
    if let Ok(mut in_flight) = in_flight.lock() {
        in_flight.remove(target);
    }
    result.ok().map(|_| target.to_path_buf())
}

/// 视频页播放时共用的渐进式 MP4 来源。
pub struct VideoFile {
    pub source: crate::video::VideoSource,
    pub audio: Option<PathBuf>,
    pub duration: f64,
    /// 实际拿到的清晰度（B 站可能因为权限降级）
    pub quality: u32,
    /// 走网络流时附带的「整段下到缓存」计划（URL 列表 + 目标路径）。
    /// 画面在联网播放，音频却是本地文件，网络一抖就只有画面断；
    /// 后台把整段视频拉完再切到本地文件，才能和音频一样稳。
    pub cache: Option<(Vec<String>, PathBuf)>,
}

/// 缓存文件名。720P 沿用老名字，之前下好的片子不会被判成"没缓存"。
fn video_cache_name(bvid: &str, quality: u32) -> String {
    if quality == 64 {
        format!("bili-{bvid}-720p.mp4")
    } else {
        format!("bili-{bvid}-{quality}p.mp4")
    }
}

pub fn resolve_video(bvid: &str, quality: u32) -> Result<VideoFile, String> {
    let detail = view(bvid)?;
    let cid = detail["cid"]
        .as_i64()
        .ok_or_else(|| "B 站视频缺少 cid".to_string())?;
    let duration = detail["duration"].as_f64().unwrap_or(0.0);
    let dir = net::cache_dir("bilibili");
    let target = dir.join(video_cache_name(bvid, quality));
    let audio = resolve_dash_audio(bvid, cid);
    let cached = std::fs::metadata(&target)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false);
    if cached {
        return Ok(VideoFile {
            source: crate::video::VideoSource::File(target),
            audio,
            duration,
            quality,
            cache: None,
        });
    }

    let (urls, actual) = progressive_mp4(bvid, cid, quality)?;
    if let Ok(stream) = net::StreamingProxy::start(
        urls.clone(),
        net::UA_PC,
        &[("Referer", REFERER)],
    ) {
        return Ok(VideoFile {
            source: crate::video::VideoSource::Stream(Arc::new(stream)),
            audio,
            duration,
            quality: actual,
            cache: Some((urls, target)),
        });
    }

    fetch_progressive_urls(&urls, &target)?;
    Ok(VideoFile {
        source: crate::video::VideoSource::File(target),
        audio,
        duration,
        quality,
        cache: None,
    })
}

fn resolve_dash_audio(bvid: &str, cid: i64) -> Option<PathBuf> {
    let url = dash_audio(bvid, cid)?;
    let ext = net::audio_ext(&url, "m4s");
    let target = net::cache_dir("bilibili").join(format!("bili-{bvid}.{ext}"));
    let cached = std::fs::metadata(&target)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false);
    if cached && net::playable(&target) {
        return Some(target);
    }
    if cached {
        let _ = std::fs::remove_file(&target);
    }
    if net::download(&url, &target, net::UA_PC, &[("Referer", REFERER)]).is_ok()
        && net::playable(&target)
    {
        Some(target)
    } else {
        let _ = std::fs::remove_file(&target);
        None
    }
}

pub fn resolve(bvid: &str, pic: &str) -> Result<Resolved, String> {
    let detail = view(bvid)?;
    let cid = detail["cid"]
        .as_i64()
        .ok_or_else(|| "B 站视频缺少 cid".to_string())?;
    let duration = detail["duration"].as_f64();
    let dir = net::cache_dir("bilibili");

    if let Some(audio) = resolve_dash_audio(bvid, cid) {
        let cover = net::cache_cover(pic, "bilibili", &format!("bili-{bvid}"), net::UA_PC, &[]);
        return Ok(Resolved {
            audio,
            cover,
            duration,
        });
    }

    // 没有 DASH 音轨时退回渐进式 MP4 当音源，用 720P 足够、也最稳
    let target = dir.join(video_cache_name(bvid, 64));
    if !target.exists() {
        fetch_progressive(bvid, cid, 64, &target)?;
    }
    let cover = net::cache_cover(pic, "bilibili", &format!("bili-{bvid}"), net::UA_PC, &[]);
    Ok(Resolved {
        audio: target,
        cover,
        duration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_video_subtitles_to_synced_lyrics() {
        let subtitle = serde_json::json!({
            "body": [
                { "from": 65.25, "content": "first line" },
                { "from": 70.0, "content": "second line" }
            ]
        });
        let raw = subtitle_to_lrc(&subtitle);
        assert_eq!(raw, "[01:05.25]first line\n[01:10.00]second line");
        let lyrics = crate::lyrics::Lyrics::parse(&raw);
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines.len(), 2);
    }
}
