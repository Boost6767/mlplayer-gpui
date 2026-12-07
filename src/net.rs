//! 在线音源共用的 HTTP / 缓存工具。
//!
//! 只服务汽水音乐（`qishui.rs`）与 B 站（`bilibili.rs`）两个新增音源；
//! 网易云（`netease.rs`）保留自己的请求封装，避免动到已经跑通的链路。

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;

pub const UA_PC: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
pub const UA_QISHUI: &str = "LunaOpenSDK/1.0.10";

/// 某个音源的缓存目录，统一放在 `cache/<source>/` 下（与网易云缓存同级）。
pub fn cache_dir(source: &str) -> PathBuf {
    crate::data::state_path()
        .parent()
        .map(|parent| parent.join("cache").join(source))
        .unwrap_or_else(std::env::temp_dir)
}

fn agent(ua: &str) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .user_agent(ua)
        .build()
}

/// 下媒体文件用：不设整体超时，只限制连接和单次读取的等待，
/// 否则几十兆的 mp4 会被 15 秒的整体超时直接掐断。
fn download_agent(ua: &str) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .user_agent(ua)
        .build()
}

/// Local HTTP endpoint that forwards decoder Range requests with source headers.
pub struct StreamingProxy {
    url: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl StreamingProxy {
    pub fn start(urls: Vec<String>, ua: &str, headers: &[(&str, &str)]) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|error| format!("启动视频流失败：{error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("启动视频流失败：{error}"))?;
        let address = listener
            .local_addr()
            .map_err(|error| format!("启动视频流失败：{error}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let ua = ua.to_string();
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let urls = urls.clone();
                        let ua = ua.clone();
                        let headers = headers.clone();
                        thread::spawn(move || serve_stream(stream, &urls, &ua, &headers));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            url: format!("http://{address}/video.mp4"),
            stop,
            worker: Some(worker),
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for StreamingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve_stream(mut stream: TcpStream, urls: &[String], ua: &str, headers: &[(String, String)]) {
    let (method, range) = {
        let mut reader = BufReader::new(&mut stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() || request_line.len() > 8192 {
            return;
        }
        let method = request_line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        let mut range = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.len() > 8192 {
                return;
            }
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("range") {
                    range = Some(value.trim().to_string());
                }
            }
        }
        (method, range)
    };
    if method != "GET" && method != "HEAD" {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return;
    }

    let agent = download_agent(ua);
    let mut last_error = String::new();
    let mut response = None;
    for url in urls {
        let mut request = if method == "HEAD" {
            agent.head(url)
        } else {
            agent.get(url)
        };
        if let Some(range) = &range {
            request = request.set("Range", range);
        }
        for (name, value) in headers {
            request = request.set(name, value);
        }
        match request.call() {
            Ok(value) => {
                response = Some(value);
                break;
            }
            Err(ureq::Error::Status(416, value)) => {
                response = Some(value);
                break;
            }
            Err(error) => last_error = error.to_string(),
        }
    }
    let Some(response) = response else {
        let body = format!("视频流请求失败：{last_error}");
        let header = format!(
            "HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        return;
    };

    let status = response.status();
    let content_length = response.header("Content-Length").map(str::to_string);
    let content_range = response.header("Content-Range").map(str::to_string);
    let content_type = response
        .header("Content-Type")
        .unwrap_or("video/mp4")
        .to_string();
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        416 => "Range Not Satisfiable",
        _ => "Upstream Response",
    };
    let mut header = format!(
        "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\n"
    );
    if let Some(length) = &content_length {
        header.push_str(&format!("Content-Length: {length}\r\n"));
    } else if method != "HEAD" && status != 416 {
        header.push_str("Transfer-Encoding: chunked\r\n");
    }
    if let Some(range) = content_range {
        header.push_str(&format!("Content-Range: {range}\r\n"));
    }
    header.push_str("\r\n");
    if stream.write_all(header.as_bytes()).is_err() || method == "HEAD" || status == 416 {
        return;
    }

    let mut reader = response.into_reader();
    if content_length.is_some() {
        let _ = std::io::copy(&mut reader, &mut stream);
    } else {
        let mut buffer = [0u8; 32 * 1024];
        loop {
            let length = match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(length) => length,
            };
            if write!(stream, "{length:X}\r\n")
                .and_then(|_| stream.write_all(&buffer[..length]))
                .and_then(|_| stream.write_all(b"\r\n"))
                .is_err()
            {
                return;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_proxy_forwards_range_requests() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_url = format!("http://{}/video.mp4", upstream.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(request.to_ascii_lowercase().contains("range: bytes=2-4"));
            drop(reader);
            stream
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 2-4/6\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\ncde",
                )
                .unwrap();
        });

        let proxy = StreamingProxy::start(vec![upstream_url], "test-agent", &[]).unwrap();
        let response = ureq::get(proxy.url())
            .set("Range", "bytes=2-4")
            .call()
            .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(response.header("Content-Range"), Some("bytes 2-4/6"));
        assert_eq!(response.into_string().unwrap(), "cde");
        server.join().unwrap();
    }
}

fn with_headers(
    mut request: ureq::Request,
    headers: &[(&str, &str)],
) -> ureq::Request {
    for (name, value) in headers {
        request = request.set(name, value);
    }
    request
}

/// GET 并读成字符串。`query` 会做 URL 编码，避免手拼特殊字符。
pub fn get_text(
    url: &str,
    query: &[(String, String)],
    ua: &str,
    headers: &[(&str, &str)],
) -> Result<String, String> {
    let mut request = agent(ua).get(url);
    for (key, value) in query {
        request = request.query(key, value);
    }
    let response = with_headers(request, headers)
        .call()
        .map_err(|error| format!("请求失败：{error}"))?;
    response
        .into_string()
        .map_err(|error| format!("读取响应失败：{error}"))
}

pub fn get_json(
    url: &str,
    query: &[(String, String)],
    ua: &str,
    headers: &[(&str, &str)],
) -> Result<Value, String> {
    let text = get_text(url, query, ua, headers)?;
    serde_json::from_str(&text).map_err(|_| "接口返回的不是有效 JSON".to_string())
}

pub fn post_json(
    url: &str,
    query: &[(String, String)],
    body: &Value,
    ua: &str,
    headers: &[(&str, &str)],
) -> Result<Value, String> {
    let mut request = agent(ua).post(url);
    for (key, value) in query {
        request = request.query(key, value);
    }
    let response = with_headers(request, headers)
        .send_string(&body.to_string())
        .map_err(|error| format!("请求失败：{error}"))?;
    let text = response
        .into_string()
        .map_err(|error| format!("读取响应失败：{error}"))?;
    serde_json::from_str(&text).map_err(|_| "接口返回的不是有效 JSON".to_string())
}

/// 下载到本地缓存；目标已存在时直接复用。
pub fn download(
    url: &str,
    target: &Path,
    ua: &str,
    headers: &[(&str, &str)],
) -> Result<(), String> {
    if target.exists() {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建缓存目录失败：{error}"))?;
    }
    let response = with_headers(download_agent(ua).get(url), headers)
        .call()
        .map_err(|error| format!("下载失败：{error}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取下载数据失败：{error}"))?;
    if bytes.is_empty() {
        return Err("下载到的内容为空".to_string());
    }
    fs::write(target, bytes).map_err(|error| format!("写入缓存失败：{error}"))
}

/// 从地址推断音频扩展名，推断不出时用 `fallback`。
pub fn audio_ext(url: &str, fallback: &'static str) -> &'static str {
    let path = url.split('?').next().unwrap_or("");
    let ext = path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => "mp3",
        "m4a" => "m4a",
        "mp4" => "mp4",
        "aac" => "aac",
        "flac" => "flac",
        "ogg" => "ogg",
        "opus" => "opus",
        "m4s" => "m4s",
        _ => fallback,
    }
}

/// 用 rodio 试解码，判断缓存文件是否真的能播。
/// B 站 DASH 音频是 fMP4 分片，个别视频解不出来，需要回退到渐进式 mp4。
pub fn playable(path: &Path) -> bool {
    use rodio::Source;

    match crate::audio::open_decoder(path) {
        Ok(decoder) => decoder.channels() > 0,
        Err(_) => false,
    }
}

/// 把网络封面缓存到本地，返回本地路径。失败时返回 None，不影响播放。
pub fn cache_cover(
    url: &str,
    source: &str,
    stem: &str,
    ua: &str,
    headers: &[(&str, &str)],
) -> Option<PathBuf> {
    if url.trim().is_empty() {
        return None;
    }
    let ext = {
        let path = url.split('?').next().unwrap_or("");
        match path
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => "png",
            "webp" => "webp",
            "bmp" => "bmp",
            _ => "jpg",
        }
    };
    let target = cache_dir(source).join(format!("{stem}.{ext}"));
    download(url, &target, ua, headers).ok().map(|_| target)
}
