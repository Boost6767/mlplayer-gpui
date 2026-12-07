//! 汽水音乐（字节）在线音源：搜索、解析播放地址、取歌词。
//!
//! 搜索走 Luna Open SDK 的 platform 接口（需要 client_token）；
//! 播放地址改从分享页 SSR 数据里取 —— 匿名设备调 mget 拿不到 `player_info`，
//! 而 `music.douyin.com/qishui/share/track` 的 `_ROUTER_DATA` 里直接有播放地址
//! 和逐句歌词，无需签名。

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::net;

const TOKEN_URL: &str = "https://open.qishui.com/api/luna/v1/platform/client/token/get/";
const API_BASE: &str = "https://open.douyin.com/api/luna/v1/platform";
const SHARE_URL: &str = "https://music.douyin.com/qishui/share/track";
const REFERER: &str = "https://music.douyin.com/";

/// 可作为播放源的域名白名单，避免把任意地址交给下载器。
const TRUSTED_HOSTS: &[&str] = &[
    "365yg.com",
    "douyinvod.com",
    "douyinscdn.com",
    "bytefcdn.com",
    "bytecdn.cn",
    "byteicdn.com",
    "ibytedtos.com",
    "pstatp.com",
    "snssdk.com",
    "bytedance.com",
    "bytetos.com",
    "volcvideo.com",
    "volccdn.com",
    "volces.com",
    "volcengineapi.com",
    "douyin.com",
    "qishui.com",
    "zijieapi.com",
    "zjcdn.com",
];

#[derive(Clone, Debug)]
pub struct Track {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub duration: f64,
    pub pic: String,
}

pub struct Resolved {
    pub audio: PathBuf,
    pub lyric: String,
    pub cover: Option<PathBuf>,
}

fn device_id() -> &'static str {
    static DEVICE_ID: OnceLock<String> = OnceLock::new();
    DEVICE_ID.get_or_init(|| {
        let value =
            1_000_000_000_000_000_000u128 + rand::random::<u128>() % 8_999_999_999_999_999_999u128;
        value.to_string()
    })
}

fn common_params() -> Vec<(String, String)> {
    let device = device_id();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or_default();
    let mut params: Vec<(String, String)> = [
        ("aid", "765213"),
        ("app_id", "765213"),
        ("app_name", "byte_autoservice_lite"),
        ("version_code", "100010"),
        ("version_name", "1.0.10"),
        ("channel", "bydSong"),
        ("device_id", device),
        ("did", device),
        ("iid", device),
        ("device_platform", "android"),
        ("device_brand", "BYD"),
        ("device_type", "BYD"),
        ("vehicle_type", "BYD"),
        ("resolution", "1920x1080"),
        ("os_version", "13"),
        ("ac", "wifi"),
        ("caller_name", "luna_open_sdk"),
        ("sdk_version_code", "100000100"),
        ("sdk_version_name", "0.0.1"),
    ]
    .iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    params.push(("vehicle_id".to_string(), format!("qishui-{device}")));
    params.push(("_timestamp".to_string(), timestamp.to_string()));
    params.push(("_nonce".to_string(), rand::random::<u16>().to_string()));
    params
}

fn client_token() -> Result<String, String> {
    let data = net::get_json(TOKEN_URL, &common_params(), net::UA_QISHUI, &[])?;
    for candidate in [&data["client_token"], &data["data"]["client_token"]] {
        if let Some(token) = candidate.as_str().filter(|value| !value.is_empty()) {
            return Ok(token.to_string());
        }
    }
    Err("汽水令牌为空".to_string())
}

fn platform_post(path: &str, body: Value) -> Result<Value, String> {
    let token = client_token()?;
    let url = format!("{API_BASE}{path}");
    let mut payload = body;
    payload["common_params"] = json!({});
    let data = net::post_json(
        &url,
        &common_params(),
        &payload,
        net::UA_QISHUI,
        &[
            ("access-token", token.as_str()),
            ("content-type", "application/json"),
        ],
    )?;
    let code = data["err_no"]
        .as_i64()
        .or_else(|| data["error_code"].as_i64())
        .or_else(|| data["data"]["error_code"].as_i64())
        .unwrap_or(0);
    if code != 0 {
        return Err(format!("汽水拒绝请求：{code}"));
    }
    if data["data"].is_object() {
        Ok(data["data"].clone())
    } else {
        Ok(data)
    }
}

fn trusted_url(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    // 排除 userinfo 与显式端口，只接受干净的主机名
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return None;
    }
    let host = authority.to_ascii_lowercase();
    let trusted = TRUSTED_HOSTS
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    trusted.then(|| raw.to_string())
}

fn cover_of(track: &Value) -> String {
    let raw = &track["display_info"]["cover_url"];
    if let Some(url) = raw.as_str() {
        return url.replace("http://", "https://");
    }
    let direct = raw["urls"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .filter_map(|value| value.as_str())
                .find(|value| value.starts_with("https://"))
        })
        .unwrap_or("");
    let uri = raw["uri"].as_str().unwrap_or("");
    let template = raw["template_prefix"].as_str().unwrap_or("");
    if !direct.is_empty() && !uri.is_empty() && direct.ends_with('/') {
        let suffix = if template.is_empty() {
            uri.to_string()
        } else {
            format!("{uri}~{template}-image.image")
        };
        return format!("{direct}{suffix}");
    }
    if direct.is_empty() {
        String::new()
    } else {
        direct.replace("http://", "https://")
    }
}

/// 汽水的响应层级不稳定，按原版顺序逐层下探到含 base_info 的 track 对象。
fn track_from(raw: &Value) -> Option<Track> {
    let track = if raw["track_entity"].is_object() {
        &raw["track_entity"]
    } else if raw["entity"]["media"]["track_entity"].is_object() {
        &raw["entity"]["media"]["track_entity"]
    } else if raw["entity"]["track"].is_object() {
        &raw["entity"]["track"]
    } else if raw["track"].is_object() {
        &raw["track"]
    } else {
        raw
    };
    let base = &track["base_info"];
    let id = base["id"]
        .as_str()
        .map(str::to_string)
        .or_else(|| base["id"].as_u64().map(|value| value.to_string()))
        .or_else(|| track["id"].as_str().map(str::to_string))
        .or_else(|| track["id"].as_u64().map(|value| value.to_string()))?;
    if id.is_empty() {
        return None;
    }
    let artist = track["related_info"]["artist_links"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .filter_map(|link| link["name"].as_str())
                .collect::<Vec<_>>()
                .join("/")
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "汽水音乐".to_string());
    Some(Track {
        id,
        name: base["name"].as_str().unwrap_or("未知歌曲").to_string(),
        artist,
        duration: base["duration_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        pic: cover_of(track),
    })
}

pub fn search(keyword: &str, limit: usize) -> Result<Vec<Track>, String> {
    let search_id = format!("{:032x}", rand::random::<u128>());
    let data = platform_post(
        "/search/",
        json!({
            "q": keyword,
            "cursor": "0",
            "search_id": search_id,
            "from_search_id": search_id,
            "search_method": "input",
            "search_type": "track",
            "search_scene": "normal",
            "scene_name": "search",
            "ab_param": "",
            "last_viewed_media": {},
        }),
    )?;
    let mut tracks = Vec::new();
    for group in data["result_groups"].as_array().into_iter().flatten() {
        for item in group["data"].as_array().into_iter().flatten() {
            let candidate = if item["entity"]["track"].is_object() {
                &item["entity"]["track"]
            } else if item["track_entity"].is_object() {
                &item["track_entity"]
            } else if item["track"].is_object() {
                &item["track"]
            } else {
                item
            };
            if let Some(track) = track_from(candidate) {
                tracks.push(track);
            }
        }
    }
    tracks.truncate(limit.max(1));
    Ok(tracks)
}

/// 页面里 `_ROUTER_DATA = {...}` 是整页数据，取第一个完整的 JSON 对象。
fn router_data(html: &str) -> Option<Value> {
    let marker = html.find("_ROUTER_DATA")?;
    let start = html[marker..].find('{')? + marker;
    let body = &html[start..];
    let end = json_object_end(body)?;
    serde_json::from_str(&body[..end]).ok()
}

/// 从 `{` 开始做一次字符串感知的括号匹配，返回对象结束位置。
fn json_object_end(text: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// 分享页的逐句歌词转成标准 LRC，复用现有的歌词解析与滚动。
fn lyrics_to_lrc(lyrics: &Value) -> String {
    let mut out = String::new();
    for line in lyrics["sentences"].as_array().into_iter().flatten() {
        let Some(text) = line["text"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let start = line["startMs"].as_f64().unwrap_or(-1.0);
        if start < 0.0 {
            continue;
        }
        let minutes = (start / 60_000.0).floor() as u64;
        let seconds = (start % 60_000.0) / 1000.0;
        out.push_str(&format!("[{minutes:02}:{seconds:05.2}]{text}\n"));
    }
    out
}

fn share_info(id: &str) -> Result<(String, String), String> {
    let html = net::get_text(
        SHARE_URL,
        &[("track_id".to_string(), id.to_string())],
        net::UA_PC,
        &[("Referer", REFERER)],
    )?;
    let data = router_data(&html).ok_or_else(|| "汽水页面结构变了，无法解析".to_string())?;
    let option = &data["loaderData"]["track_page"]["audioWithLyricsOption"];
    if option.is_null() {
        return Err("汽水未提供这首歌的播放地址".to_string());
    }
    let url = option["url"]
        .as_str()
        .and_then(trusted_url)
        .ok_or_else(|| "汽水返回的播放地址不可用".to_string())?;
    Ok((url, lyrics_to_lrc(&option["lyrics"])))
}

pub fn resolve(id: &str, pic: &str) -> Result<Resolved, String> {
    let (url, lyric) = share_info(id)?;
    let ext = net::audio_ext(&url, "m4a");
    let audio = net::cache_dir("qishui").join(format!("qs-{id}.{ext}"));
    let headers = [("Referer", REFERER)];
    if net::download(&url, &audio, net::UA_PC, &headers).is_err() {
        // 少数 CDN 反而拒绝带 Referer，去掉再试一次
        net::download(&url, &audio, net::UA_PC, &[])?;
    }
    let cover = net::cache_cover(pic, "qishui", &format!("qs-{id}"), net::UA_PC, &headers);
    Ok(Resolved {
        audio,
        lyric,
        cover,
    })
}
