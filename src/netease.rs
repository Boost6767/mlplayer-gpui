//! 网易云音乐接口：weapi 加密请求、搜索、歌单、榜单、歌词与音频下载。
//! 加密与请求方式与高性能版保持同一套实现。

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use cbc::Encryptor;
use cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use serde_json::Value;

const NE_MODULUS: &str = "00e0b509f6259df8642dbc35662901477df22677ec152b5ff68ace615bb7b725152b3ab17a876aea8a5aa76d2e417629ec4ee341f56135fccf695280104e0312ecbda92557c93870114af6c9d05c4f7f0c3685b7a46bee255932575cce10b424d813cfe4875d3e82047b97ddef52741d546b8e289dc6935b3ece0462db0a22b8e7";
const NE_PUBKEY: u32 = 0x10001;
const NE_NONCE: &str = "0CoJUm6Qyw8W8jud";
const NE_VI: &str = "0102030405060708";
const REFERER: &str = "https://music.163.com/";
const UA_PC: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// 播放链接接口对 UA 敏感，与原版一致使用客户端 UA。
const UA_IOS: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 15_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 CloudMusic/0.1.1 NeteaseMusic/8.2.30";
const COOKIE: &str = "os=pc; appver=8.2.30;";

#[derive(Clone, Debug)]
pub struct CloudTrack {
    pub id: i64,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub pic: String,
    pub duration: f64,
}

#[derive(Clone, Debug)]
pub struct CloudPlaylist {
    pub id: String,
    pub name: String,
    pub count: usize,
    /// 播放量（榜单卡展示用）
    pub play_count: u64,
    /// 更新频率，如「刚刚更新」「每周四更新」
    pub update_frequency: String,
}

#[derive(Clone, Debug)]
pub struct Resolved {
    pub audio: PathBuf,
    pub lyric: String,
    pub cover: Option<PathBuf>,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .user_agent(UA_PC)
        .build()
}

fn aes_encrypt(plaintext: &str, key: &str) -> String {
    let cipher = Encryptor::<aes::Aes128>::new_from_slices(key.as_bytes(), NE_VI.as_bytes())
        .expect("AES key/IV");
    let mut buffer = plaintext.as_bytes().to_vec();
    buffer.resize(buffer.len() + 16, 0);
    let written = cipher
        .encrypt_padded_mut::<Pkcs7>(&mut buffer, plaintext.len())
        .expect("AES 填充")
        .len();
    base64::engine::general_purpose::STANDARD.encode(&buffer[..written])
}

fn random_hex(len: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| format!("{:x}", rng.gen_range(0..16u8)))
        .collect()
}

fn encrypt(body: &str) -> (String, String) {
    use num_bigint::BigUint;
    use num_traits::Num;

    let skey = random_hex(16);
    let params = aes_encrypt(&aes_encrypt(body, NE_NONCE), &skey);

    let reversed: String = skey.chars().rev().collect();
    let skey_hex: String = reversed.bytes().map(|b| format!("{b:02x}")).collect();
    let skey_dec = BigUint::from_str_radix(&skey_hex, 16).unwrap_or_default();
    let modulus = BigUint::from_str_radix(NE_MODULUS, 16).unwrap_or_default();
    let mut enc_sec_key = skey_dec
        .modpow(&BigUint::from(NE_PUBKEY), &modulus)
        .to_str_radix(16);
    while enc_sec_key.len() < 256 {
        enc_sec_key.insert(0, '0');
    }
    (params, enc_sec_key)
}

/// POST 到 weapi 接口，返回响应文本。
fn weapi(url: &str, body: Value) -> Result<String, String> {
    let body = serde_json::to_string(&body).map_err(|e| format!("参数序列化失败：{e}"))?;
    let (params, enc_sec_key) = encrypt(&body);
    let weapi_url = url.replace("/api/", "/weapi/");
    let resp = agent()
        .post(&weapi_url)
        .set("Referer", REFERER)
        .set("Cookie", COOKIE)
        .send_form(&[("params", params.as_str()), ("encSecKey", enc_sec_key.as_str())])
        .map_err(|e| format!("网易云请求失败：{e}"))?;
    resp.into_string()
        .map_err(|e| format!("读取网易云响应失败：{e}"))
}

/// POST 到 weapi 接口，携带登录 cookie。
fn weapi_with_cookie(url: &str, body: Value, cookie: &str) -> Result<String, String> {
    // 从 cookie 提取 csrf_token 并注入 body（与高性能版一致）
    let csrf_token = cookie
        .split(';')
        .filter_map(|s| {
            let s = s.trim();
            s.strip_prefix("__csrf=").map(|v| v.to_string())
        })
        .next()
        .unwrap_or_default();

    let mut body = body;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("csrf_token".to_string(), Value::String(csrf_token));
    }
    let body_str = serde_json::to_string(&body).map_err(|e| format!("JSON序列化失败：{e}"))?;
    let (params, enc_sec_key) = encrypt(&body_str);

    let weapi_url = url
        .replace("http://", "https://")
        .replace("/api/", "/weapi/");

    // 合并用户 cookie 与补充字段（参考原版 custom_cookies）
    let full_cookie = if cookie.is_empty() {
        String::new()
    } else {
        let has_remember = cookie.contains("__remember_me");
        let has_os = cookie.contains("os=");
        let has_appver = cookie.contains("appver=");
        let mut parts: Vec<&str> = vec![cookie];
        if !has_remember {
            parts.push("__remember_me=true");
        }
        if !has_os {
            parts.push("os=android");
        }
        if !has_appver {
            parts.push("appver=9.2.70");
        }
        parts.join("; ")
    };

    let mut req = agent()
        .post(&weapi_url)
        .set("Referer", "https://music.163.com/")
        .set("Host", "music.163.com")
        .set("Content-Type", "application/x-www-form-urlencoded")
        .set("X-Real-IP", "118.88.88.88");
    if !full_cookie.is_empty() {
        req = req.set("Cookie", &full_cookie);
    }
    let resp = req
        .send_form(&[("params", params.as_str()), ("encSecKey", enc_sec_key.as_str())])
        .map_err(|e| format!("网易云请求失败：{e}"))?;
    resp.into_string()
        .map_err(|e| format!("读取响应失败：{e}"))
}

fn get_json(url: &str) -> Result<Value, String> {
    get_json_with_cookie(url, None)
}

fn get_json_with_cookie(url: &str, cookie: Option<&str>) -> Result<Value, String> {
    let mut req = agent().get(url).set("Referer", REFERER);
    let cookie_str = match cookie {
        Some(c) if !c.is_empty() => format!("{}; {}", COOKIE, c),
        _ => COOKIE.to_string(),
    };
    req = req.set("Cookie", &cookie_str);
    let resp = req.call().map_err(|e| format!("网易云请求失败：{e}"))?;
    let text = resp
        .into_string()
        .map_err(|e| format!("读取网易云响应失败：{e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("解析网易云响应失败：{e}"))
}

fn post_json(url: &str, body: &Value, cookie: Option<&str>) -> Result<Value, String> {
    let body_str = serde_json::to_string(body).map_err(|e| format!("参数序列化失败：{e}"))?;
    let mut req = agent()
        .post(url)
        .set("Referer", REFERER)
        .set("Content-Type", "application/json");
    let cookie_str = match cookie {
        Some(c) if !c.is_empty() => format!("{}; {}", COOKIE, c),
        _ => COOKIE.to_string(),
    };
    req = req.set("Cookie", &cookie_str);
    let resp = req
        .send_string(&body_str)
        .map_err(|e| format!("网易云 POST 失败：{e}"))?;
    let text = resp
        .into_string()
        .map_err(|e| format!("读取网易云响应失败：{e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("解析网易云响应失败：{e}"))
}

fn form_encoded(body: &Value) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let parts = body
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    let value = match v {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => serde_json::to_string(v).unwrap_or_default(),
                    };
                    Some(format!(
                        "{}={}",
                        utf8_percent_encode(k, NON_ALPHANUMERIC),
                        utf8_percent_encode(&value, NON_ALPHANUMERIC),
                    ))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    parts.join("&")
}

fn post_form(url: &str, body: &Value, cookie: Option<&str>) -> Result<Value, String> {
    let form = form_encoded(body);
    let mut req = agent()
        .post(url)
        .set("Referer", REFERER)
        .set("Content-Type", "application/x-www-form-urlencoded");
    let cookie_str = match cookie {
        Some(c) if !c.is_empty() => format!("{}; {}", COOKIE, c),
        _ => COOKIE.to_string(),
    };
    req = req.set("Cookie", &cookie_str);
    let resp = req
        .send_string(&form)
        .map_err(|e| format!("网易云 form POST 失败：{e}"))?;
    let text = resp
        .into_string()
        .map_err(|e| format!("读取网易云响应失败：{e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("解析网易云响应失败：{e}"))
}

fn track_from_value(v: &Value) -> Option<CloudTrack> {
    let id = v
        .get("id")
        .and_then(|id| id.as_i64().or_else(|| id.as_str().and_then(|s| s.parse().ok())))?;
    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("未知歌曲")
        .to_string();
    let artists = v
        .get("ar")
        .and_then(|a| a.as_array())
        .or_else(|| v.get("artists").and_then(|a| a.as_array()));
    let artist = artists
        .map(|list| {
            list.iter()
                .filter_map(|item| item.get("name").and_then(|n| n.as_str()))
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_default();
    let album_value = v.get("al").or_else(|| v.get("album"));
    let album = album_value
        .and_then(|a| a.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    // 封面：照搬原版 ne_format_song 的优先级 album.picUrl → song.picUrl
    let pic = album_value
        .filter(|a| a.is_object())
        .and_then(|a| a.get("picUrl"))
        .and_then(|p| p.as_str())
        .or_else(|| v.get("picUrl").and_then(|p| p.as_str()))
        .unwrap_or("")
        .replace("http://", "https://");
    let duration = v
        .get("dt")
        .and_then(|d| d.as_f64())
        .or_else(|| v.get("duration").and_then(|d| d.as_f64()))
        .map(|ms| ms / 1000.0)
        .unwrap_or(0.0);
    Some(CloudTrack {
        id,
        name,
        artist,
        album,
        pic,
        duration,
    })
}

/// 搜索歌曲（公开接口，无需登录）。
pub fn search(keyword: &str, limit: usize) -> Result<Vec<CloudTrack>, String> {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let url = format!(
        "https://music.163.com/api/search/get/web?csrf_token=&hlpretag=&hlposttag=&s={}&type=1&offset=0&total=true&limit={}",
        utf8_percent_encode(keyword, NON_ALPHANUMERIC),
        limit
    );
    let data = get_json(&url)?;
    let songs = data
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(|s| s.as_array())
        .ok_or_else(|| "没有找到相关歌曲".to_string())?;
    let tracks = songs.iter().filter_map(track_from_value).collect::<Vec<_>>();
    if tracks.is_empty() {
        return Err("没有找到相关歌曲".to_string());
    }
    Ok(tracks)
}

/// 获取歌单详情。
pub fn playlist(id: &str) -> Result<Vec<CloudTrack>, String> {
    playlist_detail(id, None)
}

/// 获取需要登录权限的歌单详情。
pub fn user_playlist(id: &str, cookie: &str) -> Result<Vec<CloudTrack>, String> {
    playlist_detail(id, Some(cookie))
}

fn playlist_detail(id: &str, cookie: Option<&str>) -> Result<Vec<CloudTrack>, String> {
    let url = "http://music.163.com/api/v6/playlist/detail";
    let body = serde_json::json!({ "s": "0", "id": id, "n": "1000", "t": "0" });
    let raw = match cookie {
        Some(cookie) => weapi_with_cookie(url, body, cookie)?,
        None => weapi(url, body)?,
    };
    let data: Value = serde_json::from_str(&raw).map_err(|e| format!("解析歌单失败：{e}"))?;
    let playlist = data
        .get("playlist")
        .ok_or_else(|| "无法获取歌单曲目".to_string())?;
    let tracks = playlist
        .get("tracks")
        .and_then(|t| t.as_array())
        .ok_or_else(|| "无法获取歌单曲目".to_string())?;

    // 照搬原版：歌单详情接口 tracks 最多回 10 首，用 trackIds 批量补全
    let track_ids = playlist.get("trackIds").and_then(|t| t.as_array());
    let total = track_ids.as_ref().map(|v| v.len()).unwrap_or(0);
    if tracks.len() < total {
        if let Some(ids_arr) = track_ids {
            let ids: Vec<i64> = ids_arr
                .iter()
                .take(200)
                .filter_map(|t| t.get("id").and_then(|i| i.as_i64()))
                .collect();
            if !ids.is_empty() {
                let c = format!(
                    "[{}]",
                    ids.iter()
                        .map(|id| format!("{{\"id\":{},\"v\":0}}", id))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                let body = serde_json::json!({ "c": c });
                if let Ok(raw2) = weapi("http://music.163.com/api/v3/song/detail/", body) {
                    if let Ok(data2) = serde_json::from_str::<Value>(&raw2) {
                        if let Some(songs) = data2.get("songs").and_then(|s| s.as_array()) {
                            let list: Vec<CloudTrack> = songs.iter().filter_map(track_from_value).collect();
                            if !list.is_empty() {
                                return Ok(list);
                            }
                        }
                    }
                }
            }
        }
    }

    let list = tracks.iter().filter_map(track_from_value).collect::<Vec<_>>();
    if list.is_empty() {
        return Err("歌单为空或不存在".to_string());
    }
    Ok(list)
}

/// 获取榜单歌单列表。
pub fn toplist() -> Result<Vec<CloudPlaylist>, String> {
    let data = get_json("https://music.163.com/api/toplist")?;
    let list = data
        .get("list")
        .or_else(|| data.get("data"))
        .and_then(|l| l.as_array())
        .ok_or_else(|| "无法获取榜单".to_string())?;
    let playlists = list
        .iter()
        .filter_map(|v| {
            let id = v
                .get("id")
                .and_then(|id| id.as_i64().map(|n| n.to_string()).or_else(|| id.as_str().map(str::to_string)))?;
            let name = v.get("name").and_then(|n| n.as_str())?.to_string();
            let count = v
                .get("trackCount")
                .and_then(|c| c.as_u64())
                .unwrap_or(0) as usize;
            let play_count = v.get("playCount").and_then(|c| c.as_u64()).unwrap_or(0);
            let update_frequency = v
                .get("updateFrequency")
                .and_then(|f| f.as_str())
                .unwrap_or("")
                .to_string();
            Some(CloudPlaylist {
                id,
                name,
                count,
                play_count,
                update_frequency,
            })
        })
        .collect::<Vec<_>>();
    if playlists.is_empty() {
        return Err("榜单为空".to_string());
    }
    Ok(playlists)
}

/// 获取歌曲真实播放地址。
pub fn song_url(id: &str) -> Result<String, String> {
    let id_num: i64 = id.parse().map_err(|_| "歌曲 ID 无效".to_string())?;
    let raw = weapi(
        "http://music.163.com/api/song/enhance/player/url",
        serde_json::json!({ "ids": [id_num], "br": 320000 }),
    )?;
    let data: Value = serde_json::from_str(&raw).map_err(|e| format!("解析播放地址失败：{e}"))?;
    let url = data
        .get("data")
        .and_then(|d| d.get(0))
        .and_then(|d| {
            d.get("uf")
                .and_then(|uf| uf.get("url"))
                .and_then(|u| u.as_str())
                .or_else(|| d.get("url").and_then(|u| u.as_str()))
        })
        .unwrap_or("");
    if url.is_empty() {
        return Err("无法获取播放链接，可能是 VIP 或无版权歌曲".to_string());
    }
    Ok(url.replace("http://", "https://"))
}

/// weapi 请求：可自定义 UA 与原始 Cookie（播放链接接口需要，照搬原版做法）。
fn weapi_raw_ua(url: &str, body: &Value, cookie: &str, ua: &str) -> Result<String, String> {
    let body_str = serde_json::to_string(body).map_err(|e| format!("参数序列化失败：{e}"))?;
    let (params, enc_sec_key) = encrypt(&body_str);
    let weapi_url = url
        .replace("http://", "https://")
        .replace("/api/", "/weapi/");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .user_agent(ua)
        .build();
    agent
        .post(&weapi_url)
        .set("Referer", REFERER)
        .set("X-Real-IP", "118.88.88.88")
        .set("Cookie", cookie)
        .send_form(&[("params", params.as_str()), ("encSecKey", enc_sec_key.as_str())])
        .map_err(|e| format!("网易云请求失败：{e}"))?
        .into_string()
        .map_err(|e| format!("读取响应失败：{e}"))
}

/// 登录状态下获取播放地址：带 Cookie 请求，拿不到地址时回退到匿名接口。
/// 对应原版 `netease_url_with_cookie`。
pub fn song_url_with_cookie(id: &str, cookie: &str) -> Result<String, String> {
    let cookie = cookie.trim().trim_end_matches(';');
    if cookie.is_empty() {
        return song_url(id);
    }
    let id_num: i64 = id.parse().map_err(|_| "歌曲 ID 无效".to_string())?;
    let body = serde_json::json!({ "ids": [id_num], "br": 320000 });
    let cookie_header = format!("{cookie}; os=pc; appver=2.9.7");
    if let Ok(raw) = weapi_raw_ua(
        "http://music.163.com/api/song/enhance/player/url",
        &body,
        &cookie_header,
        UA_IOS,
    ) {
        if let Ok(data) = serde_json::from_str::<Value>(&raw) {
            let url = data
                .get("data")
                .and_then(|d| d.get(0))
                .and_then(|d| {
                    d.get("uf")
                        .and_then(|uf| uf.get("url"))
                        .and_then(|u| u.as_str())
                        .or_else(|| d.get("url").and_then(|u| u.as_str()))
                })
                .unwrap_or("");
            if !url.is_empty() {
                return Ok(url.replace("http://", "https://"));
            }
        }
    }
    // Cookie 失效或该接口没返回地址时，退回匿名接口
    song_url(id)
}

/// 获取歌词（原词 + 翻译合并）。
pub fn lyric(id: &str) -> Result<String, String> {
    let raw = weapi(
        "http://music.163.com/api/song/lyric",
        serde_json::json!({ "id": id, "os": "linux", "lv": -1, "kv": -1, "tv": -1 }),
    )?;
    let data: Value = serde_json::from_str(&raw).map_err(|e| format!("解析歌词失败：{e}"))?;
    let lyric = data
        .get("lrc")
        .and_then(|l| l.get("lyric"))
        .and_then(|l| l.as_str())
        .unwrap_or("");
    let tlyric = data
        .get("tlyric")
        .and_then(|t| t.get("lyric"))
        .and_then(|l| l.as_str())
        .unwrap_or("");
    if lyric.is_empty() {
        return Ok("[00:00.00]这似乎是一首纯音乐，请尽情欣赏".to_string());
    }
    if tlyric.is_empty() {
        return Ok(lyric.to_string());
    }
    let mut translations: HashMap<&str, &str> = HashMap::new();
    for line in tlyric.lines() {
        if let Some(pos) = line.find(']') {
            translations.insert(&line[..=pos], line[pos + 1..].trim());
        }
    }
    let mut merged = Vec::new();
    for line in lyric.lines() {
        if let Some(pos) = line.find(']') {
            if let Some(trans) = translations.get(&line[..=pos]) {
                if !trans.is_empty() && *trans != "//" {
                    merged.push(format!("{} ({})", line, trans));
                    continue;
                }
            }
        }
        merged.push(line.to_string());
    }
    Ok(merged.join("\n"))
}

pub fn cache_dir() -> PathBuf {
    crate::data::state_path()
        .parent()
        .map(|parent| parent.join("cache"))
        .unwrap_or_else(std::env::temp_dir)
}

fn download(url: &str, target: &Path) -> Result<(), String> {
    if target.exists() {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建缓存目录失败：{e}"))?;
    }
    let resp = agent()
        .get(url)
        .set("Referer", REFERER)
        .call()
        .map_err(|e| format!("下载音频失败：{e}"))?;
    let mut reader = resp.into_reader();
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取音频数据失败：{e}"))?;
    if bytes.is_empty() {
        return Err("下载到的音频为空".to_string());
    }
    fs::write(target, bytes).map_err(|e| format!("写入音频缓存失败：{e}"))
}

/// 原版 `ne_format_song` 封面优先级：album.picUrl → song.picUrl。
/// 用 weapi /api/v3/song/detail/ 批量补全，比公开 GET 接口更稳定。
fn detail_pic(id: &str) -> Option<String> {
    let id_num: i64 = id.parse().ok()?;
    let body = serde_json::json!({
        "c": format!("[{{\"id\":{},\"v\":0}}]", id_num)
    });
    let raw = weapi("http://music.163.com/api/v3/song/detail/", body).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let song = data.get("songs")?.get(0)?;
    // 照搬原版 ne_format_song 封面提取逻辑
    let album = song
        .get("al")
        .filter(|a| a.is_object())
        .or_else(|| song.get("album"));
    let pic = album
        .and_then(|a| a.get("picUrl"))
        .and_then(|p| p.as_str())
        .or_else(|| song.get("picUrl").and_then(|p| p.as_str()))
        .unwrap_or("")
        .replace("http://", "https://");
    if pic.is_empty() { None } else { Some(pic) }
}

/// 完整歌词响应：包含 LRC、翻译、YRC 逐字、罗马音等所有字段。
#[derive(Clone, Debug, Default)]
pub struct LyricResponse {
    pub lrc: String,
    pub tlyric: String,
    pub yrc: Option<String>,
    pub romalrc: String,
    pub nolyric: bool,
}

/// 获取完整歌词原始 JSON（含 yrc 逐字），交给 Lyrics::parse_netease_response 二次解析。
///
/// 使用公开 GET 接口（weapi 返回的是完整的逐字+翻译 JSON）。
pub fn lyric_full(id: &str) -> Result<LyricResponse, String> {
    let url = format!(
        "https://music.163.com/api/song/lyric?id={id}&lv=1&kv=1&tv=-1"
    );
    let data = get_json(&url)?;
    let lrc = data
        .get("lrc")
        .and_then(|l| {
            l.get("lyric")
                .and_then(|s| s.as_str())
                .or_else(|| l.as_str())
        })
        .unwrap_or("")
        .to_string();
    let tlyric = data
        .get("tlyric")
        .and_then(|l| {
            l.get("lyric")
                .and_then(|s| s.as_str())
                .or_else(|| l.as_str())
        })
        .unwrap_or("")
        .to_string();
    let romalrc = data
        .get("romalrc")
        .and_then(|l| {
            l.get("lyric")
                .and_then(|s| s.as_str())
                .or_else(|| l.as_str())
        })
        .unwrap_or("")
        .to_string();
    let yrc = data
        .get("yrc")
        .and_then(|l| {
            l.get("lyric")
                .and_then(|s| s.as_str())
                .or_else(|| l.as_str())
        })
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty());
    let nolyric = data
        .get("nolyric")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(LyricResponse {
        lrc,
        tlyric,
        yrc,
        romalrc,
        nolyric,
    })
}

/// 解析歌曲：获取直链并缓存音频、歌词与封面。
pub fn resolve(id: &str, pic: &str) -> Result<Resolved, String> {
    resolve_with_cookie(id, pic, "")
}

/// 登录态下解析歌曲：播放地址带 Cookie 请求，可播 VIP / 高音质曲目。
pub fn resolve_with_cookie(id: &str, pic: &str, cookie: &str) -> Result<Resolved, String> {
    let url = song_url_with_cookie(id, cookie)?;
    let ext = url
        .split('?')
        .next()
        .and_then(|path| path.rsplit('.').next())
        .filter(|ext| matches!(*ext, "mp3" | "m4a" | "flac" | "aac" | "ogg"))
        .unwrap_or("mp3")
        .to_string();
    let audio = cache_dir().join(format!("ne-{id}.{ext}"));
    download(&url, &audio)?;
    let lyric = lyric(id).unwrap_or_default();
    let pic = if pic.trim().is_empty() {
        detail_pic(id).unwrap_or_default()
    } else {
        pic.to_string()
    };
    let cover = if pic.is_empty() {
        None
    } else {
        let ext = pic
            .split('?')
            .next()
            .and_then(|path| path.rsplit('.').next())
            .filter(|ext| matches!(*ext, "jpg" | "jpeg" | "png" | "webp"))
            .unwrap_or("jpg");
        let target = cache_dir().join(format!("ne-{id}.{ext}"));
        download(&pic, &target).ok().map(|_| target)
    };
    Ok(Resolved {
        audio,
        lyric,
        cover,
    })
}

/// 搜索建议（输入关键词后返回补全项）。
pub fn search_suggest(keyword: &str) -> Result<Vec<String>, String> {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let url = format!(
        "https://music.163.com/api/search/suggest/web?s={}&limit=10",
        utf8_percent_encode(keyword, NON_ALPHANUMERIC)
    );
    let data = get_json(&url)?;
    let mut list = Vec::new();
    if let Some(terms) = data
        .get("result")
        .and_then(|r| r.get("allMatch").or_else(|| r.get("allmatch")))
        .and_then(|a| a.as_array())
    {
        for item in terms {
            if let Some(name) = item.get("term").and_then(|t| t.as_str()) {
                list.push(name.to_string());
            } else if let Some(name) = item.get("keyword").and_then(|k| k.as_str()) {
                list.push(name.to_string());
            }
        }
    }
    if list.is_empty() {
        if let Some(songs) = data
            .get("result")
            .and_then(|r| r.get("songs"))
            .and_then(|s| s.as_array())
        {
            for s in songs {
                if let Some(name) = s.get("name").and_then(|n| n.as_str()) {
                    list.push(name.to_string());
                }
            }
        }
    }
    Ok(list)
}

/// 热搜榜单（当前网易云搜索热门词）。
pub fn search_hot() -> Result<Vec<String>, String> {
    let data = get_json("https://music.163.com/api/search/hot")?;
    let hots = data
        .get("result")
        .and_then(|r| r.get("hots"))
        .and_then(|h| h.as_array())
        .or_else(|| data.get("hots").and_then(|h| h.as_array()))
        .ok_or_else(|| "无法获取热搜".to_string())?;
    let list = hots
        .iter()
        .filter_map(|h| {
            h.get("first")
                .and_then(|f| f.as_str())
                .or_else(|| h.get("name").and_then(|n| n.as_str()))
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    if list.is_empty() {
        return Err("热搜为空".to_string());
    }
    Ok(list)
}

/// 在线歌单搜索（type=1000）。
pub fn search_playlists_online(keyword: &str, limit: usize) -> Result<Vec<CloudPlaylist>, String> {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let url = format!(
        "https://music.163.com/api/search/get/web?csrf_token=&hlpretag=&hlposttag=&s={}&type=1000&offset=0&total=true&limit={}",
        utf8_percent_encode(keyword, NON_ALPHANUMERIC),
        limit
    );
    let data = get_json(&url)?;
    let playlists = data
        .get("result")
        .and_then(|r| r.get("playlists"))
        .and_then(|p| p.as_array())
        .ok_or_else(|| "没有找到相关歌单".to_string())?;
    let list = playlists
        .iter()
        .filter_map(|v| {
            let id = v
                .get("id")
                .and_then(|id| id.as_i64().map(|n| n.to_string()).or_else(|| id.as_str().map(str::to_string)))?;
            let name = v.get("name").and_then(|n| n.as_str())?.to_string();
            let count = v
                .get("trackCount")
                .and_then(|c| c.as_u64())
                .or_else(|| v.get("trackcount").and_then(|c| c.as_u64()))
                .unwrap_or(0) as usize;
            Some(CloudPlaylist {
                id,
                name,
                count,
                play_count: 0,
                update_frequency: String::new(),
            })
        })
        .collect::<Vec<_>>();
    if list.is_empty() {
        return Err("没有找到相关歌单".to_string());
    }
    Ok(list)
}

#[derive(Clone, Debug, Default)]
pub struct MvInfo {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub cover: String,
    pub duration: f64,
}

/// MV 搜索（type=1004）。
pub fn search_mvs(keyword: &str, limit: usize) -> Result<Vec<MvInfo>, String> {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let url = format!(
        "https://music.163.com/api/search/get/web?csrf_token=&hlpretag=&hlposttag=&s={}&type=1004&offset=0&total=true&limit={}",
        utf8_percent_encode(keyword, NON_ALPHANUMERIC),
        limit
    );
    let data = get_json(&url)?;
    let mvs = data
        .get("result")
        .and_then(|r| r.get("mvs"))
        .and_then(|m| m.as_array())
        .ok_or_else(|| "没有找到相关 MV".to_string())?;
    let list = mvs
        .iter()
        .filter_map(|v| {
            let id = v
                .get("id")
                .and_then(|id| id.as_i64().map(|n| n.to_string()).or_else(|| id.as_str().map(str::to_string)))?;
            let name = v.get("name").and_then(|n| n.as_str())?.to_string();
            let artist = v
                .get("artist")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .or_else(|| v.get("artistName").and_then(|n| n.as_str()))
                .unwrap_or("")
                .to_string();
            let cover = v
                .get("cover")
                .and_then(|c| c.as_str())
                .or_else(|| v.get("coverUrl").and_then(|c| c.as_str()))
                .unwrap_or("")
                .replace("http://", "https://");
            let duration = v
                .get("duration")
                .and_then(|d| d.as_f64())
                .map(|ms| ms / 1000.0)
                .unwrap_or(0.0);
            Some(MvInfo { id, name, artist, cover, duration })
        })
        .collect::<Vec<_>>();
    if list.is_empty() {
        return Err("没有找到相关 MV".to_string());
    }
    Ok(list)
}

// ========== 艺人 / 专辑 ==========

#[derive(Clone, Debug, Default)]
pub struct ArtistDetail {
    pub id: String,
    pub name: String,
    pub pic_url: String,
    pub brief_desc: String,
    pub followed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct AlbumInfo {
    pub id: String,
    pub name: String,
    pub pic_url: String,
    pub artist: String,
}

#[derive(Clone, Debug, Default)]
pub struct AlbumDetail {
    pub id: String,
    pub name: String,
    pub pic_url: String,
    pub artist: String,
    pub publish_time: String,
    pub tracks: Vec<CloudTrack>,
}

fn id_to_string(v: &Value) -> Option<String> {
    v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_string))
}

pub fn artist_detail(id: &str) -> Result<ArtistDetail, String> {
    let url = format!("https://music.163.com/api/artist/{id}");
    let data = get_json(&url)?;
    let artist = data
        .get("artist")
        .or_else(|| data.get("data").and_then(|d| d.get("artist")))
        .ok_or_else(|| "无法获取艺人详情".to_string())?;
    let aid = artist
        .get("id")
        .and_then(id_to_string)
        .unwrap_or_else(|| id.to_string());
    let name = artist
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("未知艺人")
        .to_string();
    let pic_url = artist
        .get("picUrl")
        .or_else(|| artist.get("img1v1Url"))
        .or_else(|| artist.get("cover"))
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .replace("http://", "https://");
    let brief_desc = artist
        .get("briefDesc")
        .or_else(|| artist.get("description"))
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    let followed = artist
        .get("followed")
        .and_then(|f| f.as_bool())
        .unwrap_or(false);
    Ok(ArtistDetail {
        id: aid,
        name,
        pic_url,
        brief_desc,
        followed,
    })
}

pub fn artist_songs(id: &str) -> Result<Vec<CloudTrack>, String> {
    let url = format!("https://music.163.com/api/artist/top/song?id={id}");
    let data = get_json(&url)?;
    let songs = data
        .get("songs")
        .or_else(|| data.get("data").and_then(|d| d.get("songs")))
        .and_then(|s| s.as_array())
        .ok_or_else(|| "无法获取艺人歌曲".to_string())?;
    let list = songs.iter().filter_map(track_from_value).collect::<Vec<_>>();
    if list.is_empty() {
        return Err("艺人暂无热门歌曲".to_string());
    }
    Ok(list)
}

pub fn artist_albums(id: &str) -> Result<Vec<AlbumInfo>, String> {
    let url = format!("https://music.163.com/api/artist/albums/{id}");
    let data = get_json(&url)?;
    let albums = data
        .get("hotAlbums")
        .or_else(|| data.get("albums"))
        .or_else(|| data.get("data").and_then(|d| d.get("hotAlbums")))
        .and_then(|a| a.as_array())
        .ok_or_else(|| "无法获取艺人专辑".to_string())?;
    let list = albums
        .iter()
        .filter_map(|v| {
            let aid = v.get("id").and_then(id_to_string)?;
            let name = v.get("name").and_then(|n| n.as_str())?.to_string();
            let pic_url = v
                .get("picUrl")
                .or_else(|| v.get("cover"))
                .and_then(|p| p.as_str())
                .unwrap_or("")
                .replace("http://", "https://");
            let artist = v
                .get("artist")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            Some(AlbumInfo { id: aid, name, pic_url, artist })
        })
        .collect::<Vec<_>>();
    if list.is_empty() {
        return Err("艺人暂无专辑".to_string());
    }
    Ok(list)
}

pub fn artist_desc(id: &str) -> Result<String, String> {
    let url = format!("https://music.163.com/api/artist/desc?id={id}");
    let data = get_json(&url)?;
    let desc = data
        .get("briefDesc")
        .or_else(|| data.get("data").and_then(|d| d.get("briefDesc")))
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    Ok(desc)
}

pub fn album_detail(id: &str) -> Result<AlbumDetail, String> {
    let url = format!("https://music.163.com/api/album/{id}");
    let data = get_json(&url)?;
    let album = data
        .get("album")
        .ok_or_else(|| "无法获取专辑详情".to_string())?;
    let aid = album.get("id").and_then(id_to_string).unwrap_or_else(|| id.to_string());
    let name = album.get("name").and_then(|n| n.as_str()).unwrap_or("未知专辑").to_string();
    let pic_url = album
        .get("picUrl")
        .or_else(|| album.get("cover"))
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .replace("http://", "https://");
    let artist = album
        .get("artist")
        .and_then(|a| a.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let publish_time = album
        .get("publishTime")
        .and_then(|t| t.as_i64())
        .map(|ms| {
            let secs = ms / 1000;
            if let Some(dt) = chrono::DateTime::from_timestamp(secs, 0) {
                dt.format("%Y-%m-%d").to_string()
            } else {
                String::new()
            }
        })
        .unwrap_or_default();
    let tracks = album
        .get("songs")
        .or_else(|| data.get("songs"))
        .and_then(|s| s.as_array())
        .map(|arr| arr.iter().filter_map(track_from_value).collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(AlbumDetail {
        id: aid,
        name,
        pic_url,
        artist,
        publish_time,
        tracks,
    })
}

// ========== 评论 ==========

#[derive(Clone, Debug, Default)]
pub struct Comment {
    pub id: String,
    pub content: String,
    pub user_name: String,
    pub user_avatar: String,
    pub liked_count: i64,
    pub time: i64,
}

pub fn comments(resource_type: &str, id: &str, cookie: Option<&str>) -> Result<Vec<Comment>, String> {
    let rid = match resource_type {
        "music" | "song" => format!("R_MUSIC_{id}"),
        "playlist" => format!("R_PLAYLIST_{id}"),
        "album" => format!("R_ALBUM_{id}"),
        "artist" => format!("R_ARTIST_{id}"),
        _ => format!("R_{resource_type}_{id}"),
    };
    let url = format!(
        "https://music.163.com/api/v1/resource/comments/{rid}?limit=20"
    );
    let data = get_json_with_cookie(&url, cookie)?;
    let total = data
        .get("total")
        .and_then(|t| t.get("comments"))
        .or_else(|| data.get("comments"))
        .and_then(|c| c.as_array())
        .ok_or_else(|| "无法获取评论".to_string())?;
    let list = total
        .iter()
        .filter_map(|v| {
            let cid = v.get("commentId").and_then(id_to_string)
                .or_else(|| v.get("id").and_then(id_to_string))?;
            let content = v.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
            let user = v.get("user");
            let user_name = user.and_then(|u| u.get("nickname")).and_then(|n| n.as_str()).unwrap_or("").to_string();
            let user_avatar = user
                .and_then(|u| u.get("avatarUrl"))
                .and_then(|a| a.as_str())
                .unwrap_or("")
                .replace("http://", "https://");
            let liked_count = v.get("likedCount").or_else(|| v.get("likeCount")).and_then(|c| c.as_i64()).unwrap_or(0);
            let time = v.get("time").and_then(|t| t.as_i64()).unwrap_or(0);
            Some(Comment { id: cid, content, user_name, user_avatar, liked_count, time })
        })
        .collect::<Vec<_>>();
    Ok(list)
}

pub fn comment_post(resource_type: &str, id: &str, content: &str, cookie: &str) -> Result<(), String> {
    let rid = match resource_type {
        "music" | "song" => format!("R_MUSIC_{id}"),
        "playlist" => format!("R_PLAYLIST_{id}"),
        "album" => format!("R_ALBUM_{id}"),
        "artist" => format!("R_ARTIST_{id}"),
        _ => format!("R_{resource_type}_{id}"),
    };
    let url = format!("https://music.163.com/api/v1/resource/comments/{rid}");
    let body = serde_json::json!({
        "commentId": id,
        "content": content,
    });
    let data = post_json(&url, &body, Some(cookie))?;
    let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 200 {
        Ok(())
    } else {
        let msg = data
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("评论发布失败")
            .to_string();
        Err(msg)
    }
}

// ========== 歌单高级 ==========

#[derive(Clone, Debug, Default)]
pub struct User {
    pub id: String,
    pub nickname: String,
    pub avatar: String,
}

pub fn playlist_subscribe(id: &str, cookie: &str) -> Result<(), String> {
    let url = format!("https://music.163.com/api/playlist/subscribe?t=1&id={id}");
    let data = post_form(&url, &serde_json::json!({}), Some(cookie))?;
    let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 200 {
        Ok(())
    } else {
        let msg = data
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("收藏歌单失败")
            .to_string();
        Err(msg)
    }
}

pub fn playlist_unsubscribe(id: &str, cookie: &str) -> Result<(), String> {
    let url = format!("https://music.163.com/api/playlist/subscribe?t=0&id={id}");
    let data = post_form(&url, &serde_json::json!({}), Some(cookie))?;
    let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 200 {
        Ok(())
    } else {
        let msg = data
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("取消收藏歌单失败")
            .to_string();
        Err(msg)
    }
}

pub fn playlist_subscribers(id: &str, cookie: Option<&str>) -> Result<Vec<User>, String> {
    let url = format!(
        "https://music.163.com/api/playlist/subscribers?id={id}&limit=50"
    );
    let data = get_json_with_cookie(&url, cookie)?;
    let subscribers = data
        .get("subscribers")
        .and_then(|s| s.as_array())
        .ok_or_else(|| "无法获取歌单订阅者".to_string())?;
    let list = subscribers
        .iter()
        .filter_map(|v| {
            let uid = v.get("id").and_then(id_to_string)?;
            let nickname = v.get("nickname").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let avatar = v
                .get("avatarUrl")
                .and_then(|a| a.as_str())
                .unwrap_or("")
                .replace("http://", "https://");
            Some(User { id: uid, nickname, avatar })
        })
        .collect::<Vec<_>>();
    Ok(list)
}

pub fn playlist_update_tracks(id: &str, cookie: &str, track_ids: &[String], to_add: bool) -> Result<(), String> {
    let op = if to_add { "add" } else { "del" };
    let tracks_value = Value::Array(
        track_ids
            .iter()
            .map(|s| {
                s.parse::<i64>()
                    .map(Value::from)
                    .unwrap_or_else(|_| Value::String(s.clone()))
            })
            .collect(),
    );
    let body = serde_json::json!({
        "op": op,
        "pid": id,
        "tracks": tracks_value,
    });
    let url = "https://music.163.com/api/playlist/tracks";
    let data = post_json(url, &body, Some(cookie))?;
    let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 200 {
        Ok(())
    } else {
        let msg = data
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("更新歌单失败")
            .to_string();
        Err(msg)
    }
}

pub fn playlist_create(cookie: &str, name: &str) -> Result<String, String> {
    let url = format!(
        "https://music.163.com/api/user/playlist?privacy=0&name={}",
        percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC)
    );
    let data = post_form(&url, &serde_json::json!({}), Some(cookie))?;
    let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 200 {
        data.get("playlist")
            .and_then(|p| p.get("id"))
            .and_then(id_to_string)
            .ok_or_else(|| "无法获取新建歌单 ID".to_string())
    } else {
        let msg = data
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("创建歌单失败")
            .to_string();
        Err(msg)
    }
}

// ====================== 登录与 Cookie 接口 ======================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QrStatus {
    Waiting,
    Confirmed,
    Expired,
    Success {
        cookie: String,
    },
}

/// 创建标准 AgentBuilder，cookie 需在每次 request 上 set。
/// 已有的 `get_json_with_cookie` / `post_json` / `post_form` 会自动在内部拼接 cookie。
pub fn make_cookie_header(_cookie: &str) -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .user_agent(UA_PC)
}

/// 与 `agent()` 等价，cookie 在各公共接口内部通过 header 传递。
pub fn make_cookie_agent(_cookie: &str) -> ureq::Agent {
    agent()
}

/// 从响应的 Set-Cookie header 里提取登录所需的 cookie 段（MUSIC_U 等）。
/// 登录专用的完整 cookie（与高性能版 build_login_cookie 一致）。
fn login_cookie() -> String {
    let nuid = random_hex(32);
    let ts = chrono::Utc::now().timestamp_millis();
    let nnid = format!("{},{}", nuid, ts);
    let wnmcid = format!("{}.{:0>13}.01.0", random_hex(6), ts);
    format!(
        "__remember_me=true; ntes_kaola_ad=1; _ntes_nuid={}; _ntes_nnid={}; WNMCID={}; WEVNSM=1.0.0; os=pc; appver=3.1.17.204416; osver=Microsoft-Windows-10-Professional-build-19045-64bit; channel=netease",
        nuid, nnid, wnmcid
    )
}

/// 生成二维码登录 key 与用于本地编码的登录地址。
/// 与高性能版一致：走 weapi 加密接口，body 带 type:3。
pub fn qr_key() -> Result<(String, String), String> {
    let body = serde_json::json!({ "type": 3 });
    let body_str = serde_json::to_string(&body).map_err(|e| format!("序列化失败：{e}"))?;
    let (params, enc_sec_key) = encrypt(&body_str);
    let resp = agent()
        .post("https://music.163.com/weapi/login/qrcode/unikey")
        .set("Referer", REFERER)
        .set("Cookie", &login_cookie())
        .send_form(&[("params", params.as_str()), ("encSecKey", enc_sec_key.as_str())])
        .map_err(|e| format!("获取二维码 key 失败：{e}"))?;
    let text = resp
        .into_string()
        .map_err(|e| format!("解析二维码 key 失败：{e}"))?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| format!("解析二维码 key 失败：{e}"))?;
    let key = data
        .get("unikey")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "二维码 key 缺失".to_string())?
        .to_string();
    let login_url = format!("https://music.163.com/login?codekey={key}");
    Ok((key, login_url))
}

/// 把一段文本编码成二维码模块矩阵（true = 黑块）。
pub fn qr_matrix(content: &str) -> Result<Vec<Vec<bool>>, String> {
    use qrcodegen::{QrCode, QrCodeEcc};
    let qr = QrCode::encode_text(content, QrCodeEcc::Medium)
        .map_err(|e| format!("二维码编码失败：{e}"))?;
    let size = qr.size();
    let mut matrix = Vec::with_capacity(size as usize);
    for y in 0..size {
        let mut row = Vec::with_capacity(size as usize);
        for x in 0..size {
            row.push(qr.get_module(x, y));
        }
        matrix.push(row);
    }
    Ok(matrix)
}

/// 轮询二维码状态。与高性能版一致：weapi 加密接口 + body {key, type:3}。
pub fn qr_poll(key: &str) -> Result<QrStatus, String> {
    let body = serde_json::json!({ "key": key, "type": 3 });
    let body_str = serde_json::to_string(&body).map_err(|e| format!("序列化失败：{e}"))?;
    let (params, enc_sec_key) = encrypt(&body_str);
    let resp = agent()
        .post("https://music.163.com/weapi/login/qrcode/client/login")
        .set("Referer", REFERER)
        .set("Cookie", &login_cookie())
        .send_form(&[("params", params.as_str()), ("encSecKey", enc_sec_key.as_str())])
        .map_err(|e| format!("轮询二维码失败：{e}"))?;
    // 必须在 into_string 之前取走所有 Set-Cookie
    let cookies: Vec<String> = resp
        .all("Set-Cookie")
        .iter()
        .filter_map(|v| v.split(';').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let text = resp
        .into_string()
        .map_err(|e| format!("读取轮询响应失败：{e}"))?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| format!("解析轮询响应失败：{e}"))?;
    let code = data
        .get("code")
        .and_then(|c| c.as_i64())
        .ok_or_else(|| "轮询响应缺少 code".to_string())?;
    match code {
        801 => Ok(QrStatus::Waiting),
        802 => Ok(QrStatus::Confirmed),
        800 => Ok(QrStatus::Expired),
        803 => {
            let cookie = cookies.join("; ");
            if cookie.is_empty() {
                Err("登录成功但未获取到 cookie".to_string())
            } else {
                Ok(QrStatus::Success { cookie })
            }
        }
        other => Err(format!("未知二维码状态：{other}")),
    }
}

// ---- 带 Cookie 的公共接口 ----

/// 每日推荐歌曲（照搬高性能版：cookie + os=ios，v3/v1 双版本尝试，取 data.dailySongs）。
pub fn daily_recommend(cookie: &str) -> Result<Vec<CloudTrack>, String> {
    if cookie.trim().is_empty() {
        return Err("请先登录网易云账号".to_string());
    }
    let daily_cookie = format!("{cookie}; os=ios");
    let mut list: Vec<Value> = Vec::new();
    for url in [
        "http://music.163.com/api/v3/discovery/recommend/songs",
        "http://music.163.com/api/v1/discovery/recommend/songs",
    ] {
        let raw = match weapi_with_cookie(url, serde_json::json!({}), &daily_cookie) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let data: Value = match serde_json::from_str(&raw) {
            Ok(data) => data,
            Err(_) => continue,
        };
        if let Some(arr) = data["data"]["dailySongs"]
            .as_array()
            .or_else(|| data["recommend"].as_array())
            .or_else(|| data["data"].as_array())
        {
            list = arr.clone();
            if !list.is_empty() {
                break;
            }
        }
    }
    if list.is_empty() {
        return Err("无法获取每日推荐".to_string());
    }
    let tracks = list.iter().filter_map(track_from_value).collect::<Vec<_>>();
    if tracks.is_empty() {
        return Err("每日推荐为空".to_string());
    }
    Ok(tracks)
}

/// 私人 FM（照搬高性能版：personal_fm / radio.get(原版用 personal_fm 与 v1/radio/get)）。
pub fn personal_fm(cookie: &str) -> Result<Vec<CloudTrack>, String> {
    if cookie.trim().is_empty() {
        return Err("请先登录网易云账号".to_string());
    }
    let candidates = [
        (
            "http://music.163.com/api/personal_fm",
            serde_json::json!({ "mode": "AUTO", "cursor": "", "sortType": "", "musicId": "" }),
        ),
        (
            "http://music.163.com/api/v1/radio/get",
            serde_json::json!({ "mode": "AUTO" }),
        ),
    ];
    let mut list: Vec<Value> = Vec::new();
    for (url, body) in candidates {
        let raw = match weapi_with_cookie(url, body, cookie) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let data: Value = match serde_json::from_str(&raw) {
            Ok(data) => data,
            Err(_) => continue,
        };
        if let Some(arr) = data["data"]
            .as_array()
            .or_else(|| data["data"]["data"].as_array())
            .or_else(|| data["recommend"].as_array())
        {
            list = arr.clone();
            if !list.is_empty() {
                break;
            }
        }
    }
    if list.is_empty() {
        return Err("无法获取私人 FM".to_string());
    }
    let tracks = list.iter().filter_map(track_from_value).collect::<Vec<_>>();
    if tracks.is_empty() {
        return Err("私人 FM 为空".to_string());
    }
    Ok(tracks)
}

/// 用户歌单列表。
pub fn user_playlists(cookie: &str, user_id: &str) -> Result<Vec<CloudPlaylist>, String> {
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| "用户 ID 无效".to_string())?;
    let raw = weapi_with_cookie(
        "http://music.163.com/api/user/playlist",
        serde_json::json!({
            "uid": uid,
            "limit": 1000,
            "offset": 0,
            "includeVideo": true
        }),
        cookie,
    )?;
    let data: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析歌单列表失败：{e}"))?;
    let list = data
        .get("playlist")
        .or_else(|| data.get("playlists"))
        .and_then(|p| p.as_array())
        .ok_or_else(|| "无法获取用户歌单".to_string())?;
    let playlists = list
        .iter()
        .filter_map(|v| {
            let id = v.get("id").and_then(id_to_string)?;
            let name = v.get("name").and_then(|n| n.as_str())?.to_string();
            let count = v
                .get("trackCount")
                .and_then(|c| c.as_u64())
                .unwrap_or(0) as usize;
            Some(CloudPlaylist {
                id,
                name,
                count,
                play_count: 0,
                update_frequency: String::new(),
            })
        })
        .collect::<Vec<_>>();
    Ok(playlists)
}

/// 获取用户听歌记录：优先近一周（type=1 / weekData），
/// 近一周为空时回退到全部排行（type=0 / allData），与原版 `netease_play_record` 一致。
pub fn user_play_history(cookie: &str, user_id: &str) -> Result<Vec<CloudTrack>, String> {
    if cookie.trim().is_empty() {
        return Err("请先登录网易云账号".to_string());
    }
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| "用户 ID 无效".to_string())?;
    let mut last_error: Option<String> = None;
    for kind in [1i64, 0i64] {
        let raw = match weapi_with_cookie(
            "http://music.163.com/api/v1/play/record",
            serde_json::json!({ "uid": uid, "type": kind }),
            cookie,
        ) {
            Ok(raw) => raw,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let data: Value = match serde_json::from_str(&raw) {
            Ok(data) => data,
            Err(error) => {
                last_error = Some(format!("解析听歌记录失败：{error}"));
                continue;
            }
        };
        match tracks_from_play_history(&data) {
            Ok(tracks) if !tracks.is_empty() => return Ok(tracks),
            Ok(_) => {}
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok(Vec::new()),
    }
}

fn tracks_from_play_history(data: &Value) -> Result<Vec<CloudTrack>, String> {
    let records = data
        .get("weekData")
        .and_then(|items| items.as_array())
        .or_else(|| data.get("allData").and_then(|items| items.as_array()))
        .ok_or_else(|| {
            data.get("message")
                .or_else(|| data.get("msg"))
                .and_then(|message| message.as_str())
                .map(|message| format!("无法获取听歌记录：{message}"))
                .unwrap_or_else(|| "无法获取听歌记录".to_string())
        })?;
    Ok(records
        .iter()
        .filter_map(|record| record.get("song").and_then(track_from_value))
        .collect())
}

/// 获取当前登录用户信息（id、昵称）。
pub fn user_info(cookie: &str) -> Result<(String, String), String> {
    let raw = weapi_with_cookie(
        "http://music.163.com/api/nuser/account/get",
        serde_json::json!({}),
        cookie,
    )?;
    let data: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析用户信息失败：{e}"))?;
    user_info_from_response(&data)
}

fn user_info_from_response(data: &Value) -> Result<(String, String), String> {
    let profile = data.get("profile");
    let account = data.get("account");
    let id = profile
        .and_then(|profile| profile.get("userId").or_else(|| profile.get("id")))
        .and_then(id_to_string)
        .or_else(|| account.and_then(|account| account.get("id")).and_then(id_to_string))
        .ok_or_else(|| {
            data.get("message")
                .or_else(|| data.get("msg"))
                .and_then(Value::as_str)
                .map(|message| format!("无法获取用户信息：{message}"))
                .unwrap_or_else(|| "缺少用户 ID，请重新登录".to_string())
        })?;
    let nickname = profile
        .and_then(|profile| profile.get("nickname"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((id, nickname))
}

/// 播放上报。
pub fn report_play(cookie: &str, id: i64) -> Result<(), String> {
    let body = serde_json::json!({
        "id": id,
        "sourceId": id,
        "time": 0,
        "type": 0,
        "sid": id,
        "sr": [id, id]
    });
    let data = post_json(
        "https://music.163.com/api/v1/play/record",
        &body,
        Some(cookie),
    )?;
    let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if code == 200 || code == 0 {
        Ok(())
    } else {
        Err(format!("播放上报失败 code={code}"))
    }
}

/// 用户红心歌曲。
pub fn user_liked_songs(cookie: &str, user_id: &str) -> Result<Vec<CloudTrack>, String> {
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| "用户 ID 无效".to_string())?;
    let raw = weapi_with_cookie(
        "http://music.163.com/api/song/like/get",
        serde_json::json!({ "uid": uid }),
        cookie,
    )?;
    let data: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析红心列表失败：{e}"))?;
    let mut ids = liked_song_ids(&data)?;
    if ids.len() > 500 {
        ids = ids.split_off(ids.len() - 500);
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut tracks = Vec::new();
    for chunk in ids.chunks(200) {
        let payload = chunk
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect::<Vec<_>>();
        let entries = serde_json::to_string(&payload)
            .map_err(|e| format!("序列化红心歌曲 ID 失败：{e}"))?;
        let raw = weapi_with_cookie(
            "http://music.163.com/api/v3/song/detail",
            serde_json::json!({ "c": entries }),
            cookie,
        )?;
        let detail: Value =
            serde_json::from_str(&raw).map_err(|e| format!("解析红心歌曲失败：{e}"))?;
        let songs = detail
            .get("songs")
            .and_then(|songs| songs.as_array())
            .ok_or_else(|| "网易云没有返回红心歌曲详情".to_string())?;
        for song in songs {
            if let Some(track) = track_from_value(song) {
                tracks.push(track);
            }
        }
    }
    Ok(tracks)
}

fn liked_song_ids(data: &Value) -> Result<Vec<i64>, String> {
    let ids = data
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            data.get("message")
                .or_else(|| data.get("msg"))
                .and_then(Value::as_str)
                .map(|message| format!("无法获取红心歌曲 ID：{message}"))
                .unwrap_or_else(|| "无法获取红心歌曲 ID".to_string())
        })?;
    Ok(ids
        .iter()
        .filter_map(|id| {
            id.as_i64()
                .or_else(|| id.as_str().and_then(|value| value.parse().ok()))
        })
        .collect())
}

// ====================== 下载 & 缓存管理 ======================

/// 下载音频到指定目录，可选下载封面同名写入。
pub fn download_to(
    id: &str,
    url: &str,
    pic: Option<&str>,
    target_dir: &Path,
) -> Result<PathBuf, String> {
    if !target_dir.exists() {
        fs::create_dir_all(target_dir)
            .map_err(|e| format!("创建下载目录失败：{e}"))?;
    }

    let ext = url
        .split('?')
        .next()
        .and_then(|path| path.rsplit('.').next())
        .filter(|ext| matches!(*ext, "mp3" | "m4a" | "flac" | "aac" | "ogg" | "wav"))
        .unwrap_or("mp3")
        .to_string();
    let audio_path = target_dir.join(format!("ne-{id}.{ext}"));
    download(url, &audio_path)?;

    if let Some(pic_url) = pic {
        if !pic_url.trim().is_empty() {
            let cover_ext = pic_url
                .split('?')
                .next()
                .and_then(|path| path.rsplit('.').next())
                .filter(|ext| matches!(*ext, "jpg" | "jpeg" | "png" | "webp"))
                .unwrap_or("jpg");
            let cover_path = target_dir.join(format!("ne-{id}.{cover_ext}"));
            let _ = download(pic_url, &cover_path);
        }
    }
    Ok(audio_path)
}

/// 拿歌词并写入 .lrc 文件到 target_dir。
pub fn write_lrc_file(target_dir: &Path, id: &str) -> Result<PathBuf, String> {
    let lyrics = lyric(id)?;
    if !target_dir.exists() {
        fs::create_dir_all(target_dir)
            .map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    let lrc_path = target_dir.join(format!("ne-{id}.lrc"));
    fs::write(&lrc_path, lyrics)
        .map_err(|e| format!("写入 LRC 失败：{e}"))?;
    Ok(lrc_path)
}

fn dir_size(path: &Path) -> u64 {
    if !path.is_dir() {
        return 0;
    }
    walkdir::WalkDir::new(path)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.len())
        .sum()
}

pub fn cache_size() -> u64 {
    dir_size(&cache_dir())
}

pub fn covers_size() -> u64 {
    dir_size(&crate::data::covers_dir())
}

fn clear_dir(path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(path).map_err(|e| format!("读取目录失败：{e}"))? {
        let entry = entry.map_err(|e| format!("读取条目失败：{e}"))?;
        let p = entry.path();
        if p.is_file() {
            let _ = fs::remove_file(&p);
        } else if p.is_dir() {
            let _ = fs::remove_dir_all(&p);
        }
    }
    Ok(())
}

pub fn clear_cache() -> Result<(), String> {
    clear_dir(&cache_dir())
}

pub fn clear_covers() -> Result<(), String> {
    clear_dir(&crate::data::covers_dir())
}

/// 格式化字节数为人类可读字符串。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit_index = 0usize;
    while value >= 1024.0 && unit_index < UNITS.len() - 1 {
        value /= 1024.0;
        unit_index += 1;
    }
    if unit_index == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit_index])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tracks_from_weekly_play_records() {
        let data = serde_json::json!({
            "weekData": [{
                "playCount": 4,
                "song": {
                    "id": 123,
                    "name": "测试曲目",
                    "ar": [{"name": "测试歌手"}],
                    "al": {"name": "测试专辑", "picUrl": "https://example.test/cover.jpg"},
                    "dt": 180000
                }
            }]
        });

        let tracks = tracks_from_play_history(&data).expect("record response should parse");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, 123);
        assert_eq!(tracks[0].name, "测试曲目");
        assert_eq!(tracks[0].artist, "测试歌手");
        assert_eq!(tracks[0].duration, 180.0);
    }

    #[test]
    fn accepts_empty_weekly_play_records() {
        let data = serde_json::json!({ "weekData": [] });
        assert!(tracks_from_play_history(&data)
            .expect("empty records should be valid")
            .is_empty());
    }

    #[test]
    fn parses_liked_song_ids_from_api_response() {
        let data = serde_json::json!({ "ids": [123, "456", null] });
        assert_eq!(liked_song_ids(&data).expect("IDs should parse"), vec![123, 456]);
    }

    #[test]
    fn reports_missing_liked_song_ids() {
        let data = serde_json::json!({ "code": 301, "message": "需要登录" });
        assert_eq!(
            liked_song_ids(&data).expect_err("missing IDs should be an error"),
            "无法获取红心歌曲 ID：需要登录"
        );
    }

    #[test]
    fn reads_user_id_from_account_when_profile_id_is_missing() {
        let data = serde_json::json!({
            "account": { "id": 123 },
            "profile": { "nickname": "测试用户" }
        });
        assert_eq!(
            user_info_from_response(&data).expect("account ID should be accepted"),
            ("123".to_string(), "测试用户".to_string())
        );
    }
}

