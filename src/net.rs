//! 在线音源共用的 HTTP / 缓存工具。
//!
//! 只服务汽水音乐（`qishui.rs`）与 B 站（`bilibili.rs`）两个新增音源；
//! 网易云（`netease.rs`）保留自己的请求封装，避免动到已经跑通的链路。

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
///
/// 关键设计：每条客户端连接上挂一个**上游预读器**（`Feed`）。它和播放器解耦地把
/// 上游数据连续读进内存（`PREFETCH_BYTES`），播放器读到的永远是本地内存。
/// 之前是「播放器要一段 → 我们才向上游要一段」，每次请求都要吃一遍 CDN 首字节延迟，
/// 表现出来就是隔几秒卡一下、预读队列瞬间清零。
pub struct StreamingProxy {
    url: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    stats: Arc<ProxyStats>,
}

#[derive(Default)]
pub struct ProxyStats {
    connections: AtomicU32,
    requests: AtomicU32,
    bytes: AtomicU64,
    /// 最近一次取数据时上游预读缓冲里还剩多少字节（网络侧的「余粮」）
    buffered: AtomicU64,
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
        let stats = Arc::new(ProxyStats::default());
        let worker_stats = stats.clone();
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        worker_stats.connections.fetch_add(1, Ordering::Relaxed);
                        let urls = urls.clone();
                        let ua = ua.clone();
                        let headers = headers.clone();
                        let stats = worker_stats.clone();
                        thread::spawn(move || serve_stream(stream, &urls, &ua, &headers, &stats));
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
            stats,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// (连接数, 请求数, 已转发字节) —— 视频页 F9 的诊断信息
    pub fn counters(&self) -> (u32, u32, u64) {
        (
            self.stats.connections.load(Ordering::Relaxed),
            self.stats.requests.load(Ordering::Relaxed),
            self.stats.bytes.load(Ordering::Relaxed),
        )
    }

    /// 上游预读缓冲里还剩多少数据。掉到 0 就说明卡的是网络侧。
    pub fn buffered(&self) -> u64 {
        self.stats.buffered.load(Ordering::Relaxed)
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

struct RequestHead {
    method: String,
    range: Option<String>,
    keep_alive: bool,
}

fn serve_stream(
    mut stream: TcpStream,
    urls: &[String],
    ua: &str,
    headers: &[(String, String)],
    stats: &Arc<ProxyStats>,
) {
    // 关键：在**同一条 TCP 连接**上连续服务多个 Range 请求，并且每条连接都挂一个
    // 上游预读器。以前是「播放器要一段 → 我们才向上游要一段」，每段都要吃一遍
    // CDN 的首字节延迟，间隔一大就是一次看得见的停顿。
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let mut feed: Option<Feed> = None;
    loop {
        let Some(head) = read_request(&mut stream) else {
            return;
        };
        if head.method != "GET" && head.method != "HEAD" {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }
        stats.requests.fetch_add(1, Ordering::Relaxed);
        let keep_alive = head.keep_alive;
        if !serve_one(&mut stream, &head, &mut feed, urls, ua, headers, stats) || !keep_alive {
            return;
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<RequestHead> {
    let mut reader = BufReader::new(&mut *stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 || request_line.len() > 8192 {
        return None;
    }
    let method = request_line
        .split_whitespace()
        .next()?
        .to_ascii_uppercase();
    let mut head = RequestHead {
        method,
        range: None,
        // HTTP/1.1 默认长连接
        keep_alive: true,
    };
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 || line.len() > 8192 {
            return None;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("range") {
                head.range = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("connection") {
                head.keep_alive = !value.eq_ignore_ascii_case("close");
            }
        }
    }
    Some(head)
}


/// 上游预读缓冲的大小。8MB 大约能顶 30 秒以上的 720p 视频，
/// 足够吃掉 CDN 那种「一阵快一阵停」的抖动。
const PREFETCH_BYTES: usize = 8 * 1024 * 1024;

struct FeedState {
    /// 缓冲队首对应的绝对偏移
    pos: u64,
    /// 用 `Vec` + 读游标，而不是 `VecDeque`：`VecDeque::drain(..n)` 每次都要
    /// 把后面的元素整体往前搬，缓冲开到几十 MB 时这就变成了每取一块 256KB
    /// 就 memmove 几十 MB，白白烧 CPU。这里只在读掉一大截时才搬一次。
    data: Vec<u8>,
    read_at: usize,
    eof: bool,
    ready: bool,
    status: u16,
    content_type: String,
    total: Option<u64>,
}

impl FeedState {
    fn buffered(&self) -> usize {
        self.data.len().saturating_sub(self.read_at)
    }
}

/// 一条客户端连接的上游预读器。
struct Feed {
    state: Arc<Mutex<FeedState>>,
    stop: Arc<AtomicBool>,
}

impl Feed {
    fn start(urls: &[String], ua: &str, headers: &[(String, String)], offset: u64) -> Self {
        let state = Arc::new(Mutex::new(FeedState {
            pos: offset,
            data: Vec::new(),
            read_at: 0,
            eof: false,
            ready: false,
            status: 206,
            content_type: "video/mp4".to_string(),
            total: None,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let state = state.clone();
            let stop = stop.clone();
            let urls = urls.to_vec();
            let ua = ua.to_string();
            let headers = headers.to_vec();
            // 线程自己跑，靠 stop 标记退出；连接断了就没人再取数据
            thread::spawn(move || pull(&urls, &ua, &headers, offset, state, stop));
        }
        Self { state, stop }
    }

    fn pos(&self) -> u64 {
        self.state.lock().map(|state| state.pos).unwrap_or(0)
    }

    fn buffered(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.buffered())
            .unwrap_or(0)
    }

    fn wait_ready(&self) {
        for _ in 0..1200 {
            if self.state.lock().map(|state| state.ready).unwrap_or(true) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn header(&self) -> (u16, String, Option<u64>) {
        self.state
            .lock()
            .map(|state| (state.status, state.content_type.clone(), state.total))
            .unwrap_or((502, "video/mp4".to_string(), None))
    }

    /// 从缓冲里取最多 `want` 字节，返回 (数据, 是否已到上游末尾)。
    fn take(&self, want: usize) -> (Vec<u8>, bool) {
        loop {
            if let Ok(mut state) = self.state.lock() {
                if state.buffered() > 0 {
                    let count = want.min(state.buffered());
                    let begin = state.read_at;
                    let chunk = state.data[begin..begin + count].to_vec();
                    state.read_at += count;
                    state.pos += count as u64;
                    // 读掉的攒够 2MB 再搬一次，避免 Vec 头部的空洞一直长
                    if state.read_at >= 2 * 1024 * 1024 {
                        let read_at = state.read_at;
                        let left = state.data.len() - read_at;
                        state.data.copy_within(read_at.., 0);
                        state.data.truncate(left);
                        state.read_at = 0;
                    }
                    let eof = state.eof && state.buffered() == 0;
                    return (chunk, eof);
                }
                if state.eof {
                    return (Vec::new(), true);
                }
            }
            thread::sleep(Duration::from_millis(3));
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 打开一条上游流，返回 (读取器, 状态码, 类型, 总长度)。
fn open_upstream(
    urls: &[String],
    ua: &str,
    headers: &[(String, String)],
    offset: u64,
) -> Result<(Box<dyn Read + Send>, u16, String, Option<u64>), String> {
    let mut last_error = String::new();
    for url in urls {
        let mut request = download_agent(ua).get(url);
        if offset > 0 {
            request = request.set("Range", &format!("bytes={offset}-"));
        }
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let response = match request.call() {
            Ok(value) => value,
            Err(ureq::Error::Status(416, value)) => value,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        let status = response.status();
        let content_type = response
            .header("Content-Type")
            .unwrap_or("video/mp4")
            .to_string();
        let total = if let Some(range) = response.header("Content-Range") {
            range
                .rsplit('/')
                .next()
                .and_then(|value| value.trim().parse::<u64>().ok())
        } else if status == 200 {
            response
                .header("Content-Length")
                .and_then(|value| value.trim().parse::<u64>().ok())
        } else {
            None
        };
        return Ok((response.into_reader(), status, content_type, total));
    }
    Err(last_error)
}

/// 一条流断掉之后最多重连多少次（弱网下 CDN 掐连接很常见）。
const RECONNECT_LIMIT: u32 = 200;

/// 上游拉流线程：一直读到缓冲满为止，不跟播放器的节奏走。
///
/// 网络抖动导致连接中断时，从「已经拿到的末尾」重新拉一条，而不是就此收工——
/// 以前这里一断就置 `eof`，播放器会以为文件只有这么长，画面停在那一帧，
/// 只有等判僵死逻辑去重开整个解码器。
fn pull(
    urls: &[String],
    ua: &str,
    headers: &[(String, String)],
    offset: u64,
    state: Arc<Mutex<FeedState>>,
    stop: Arc<AtomicBool>,
) {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut skip_buffer = vec![0u8; 64 * 1024];
    // 下一次该从哪个偏移开始拉
    let mut offset = offset;
    let mut connected_once = false;
    let mut reconnects: u32 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // 缓冲已经满了就别急着连，等播放器吃掉一些
        let full = state
            .lock()
            .map(|state| state.buffered() >= PREFETCH_BYTES)
            .unwrap_or(true);
        if full {
            thread::sleep(Duration::from_millis(20));
            continue;
        }

        let (mut reader, status, content_type, total) =
            match open_upstream(urls, ua, headers, offset) {
                Ok(value) => value,
                Err(error) => {
                    reconnects += 1;
                    if !connected_once && reconnects >= 5 {
                        if let Ok(mut state) = state.lock() {
                            state.eof = true;
                            state.ready = true;
                            state.status = 502;
                            state.content_type = format!("视频流请求失败：{error}");
                        }
                        return;
                    }
                    if reconnects >= RECONNECT_LIMIT {
                        if let Ok(mut state) = state.lock() {
                            state.eof = true;
                        }
                        return;
                    }
                    thread::sleep(Duration::from_millis(300));
                    continue;
                }
            };

        let mut skip = 0u64;
        if let Ok(mut state) = state.lock() {
            state.ready = true;
            if total.is_some() {
                state.total = total;
            }
            if !connected_once {
                state.status = status;
                state.content_type = content_type.clone();
                // 上游不认 Range、直接回了整个文件时，缓冲区实际是从 0 开始的
                if status == 200 && offset > 0 {
                    state.pos = 0;
                }
            } else if status == 200 && offset > 0 {
                // 重新连上却拿回了整个文件，就跳过已经存下的部分
                skip = offset;
            }
        }
        connected_once = true;

        while skip > 0 && !stop.load(Ordering::Relaxed) {
            let want = skip.min(skip_buffer.len() as u64) as usize;
            match reader.read(&mut skip_buffer[..want]) {
                Ok(0) | Err(_) => break,
                Ok(count) => skip -= count as u64,
            }
        }

        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let full = state
                .lock()
                .map(|state| state.buffered() >= PREFETCH_BYTES)
                .unwrap_or(true);
            if full {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if let Ok(mut state) = state.lock() {
                        state.data.extend(&buffer[..count]);
                    }
                }
            }
        }

        // 这一条流读到头了：长度够了才算真结束，不够就接着重连
        let (pos, buffered, total) = match state.lock() {
            Ok(state) => (state.pos, state.buffered() as u64, state.total),
            Err(_) => return,
        };
        let have = pos + buffered;
        match total {
            Some(total) if have >= total => {
                if let Ok(mut state) = state.lock() {
                    state.eof = true;
                }
                return;
            }
            None => {
                if let Ok(mut state) = state.lock() {
                    state.eof = true;
                }
                return;
            }
            _ => {}
        }

        reconnects += 1;
        if reconnects >= RECONNECT_LIMIT {
            if let Ok(mut state) = state.lock() {
                state.eof = true;
            }
            return;
        }
        offset = have;
        // 断流之后稍等一下，别把 CDN 逼急了
        thread::sleep(Duration::from_millis(200));
    }
}

/// 解析 `Range: bytes=start-[end]`，没有 Range 就是整个文件。
fn parse_range(value: Option<&str>) -> (u64, Option<u64>) {
    let Some(value) = value else {
        return (0, None);
    };
    let Some(rest) = value.trim().strip_prefix("bytes=") else {
        return (0, None);
    };
    let first = rest.split(',').next().unwrap_or(rest).trim();
    let mut parts = first.split('-');
    let start = parts
        .next()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let end = parts.next().and_then(|value| {
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            value.parse::<u64>().ok()
        }
    });
    (start, end)
}

/// 转发一个请求，返回连接是否还能继续用。
fn serve_one(
    stream: &mut TcpStream,
    head: &RequestHead,
    feed_slot: &mut Option<Feed>,
    urls: &[String],
    ua: &str,
    headers: &[(String, String)],
    stats: &Arc<ProxyStats>,
) -> bool {
    if head.method == "HEAD" {
        return serve_probe(stream, head, urls, ua, headers);
    }
    let (start, end) = parse_range(head.range.as_deref());

    // 顺序读就接着用当前的预读流；往回拖或者跳太远就重开一条
    let reuse = match feed_slot.as_ref() {
        Some(feed) => {
            let pos = feed.pos();
            start >= pos && start - pos <= feed.buffered() as u64 + 1
        }
        None => false,
    };
    if !reuse {
        *feed_slot = Some(Feed::start(urls, ua, headers, start));
    }
    let feed = match feed_slot.as_ref() {
        Some(feed) => feed,
        None => return false,
    };
    feed.wait_ready();
    let (status, content_type, total) = feed.header();
    if status != 200 && status != 206 {
        let body = content_type;
        let header = format!(
            "HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        *feed_slot = None;
        return false;
    }

    // 跳到客户端要的起点（预读流可能已经读过这里）
    let mut skip = start.saturating_sub(feed.pos());
    while skip > 0 {
        let want = skip.min(256 * 1024) as usize;
        let (chunk, eof) = feed.take(want);
        if chunk.is_empty() {
            if eof {
                return false;
            }
            continue;
        }
        skip -= chunk.len() as u64;
    }

    let length = match end {
        Some(end) => Some(end.saturating_sub(start) + 1),
        None => total.map(|total| total.saturating_sub(start)),
    };
    let partial = start > 0 || end.is_some();
    let reason = if partial { "Partial Content" } else { "OK" };
    let connection = if head.keep_alive { "keep-alive" } else { "close" };
    let mut response = format!(
        "HTTP/1.1 {} {reason}\r\nConnection: {connection}\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\n",
        if partial { 206 } else { 200 }
    );
    match length {
        Some(length) => response.push_str(&format!("Content-Length: {length}\r\n")),
        None => response.push_str("Transfer-Encoding: chunked\r\n"),
    }
    if let Some(total) = total {
        let last = match end {
            Some(end) => end.min(total.saturating_sub(1)),
            None => total.saturating_sub(1),
        };
        response.push_str(&format!("Content-Range: bytes {start}-{last}/{total}\r\n"));
    }
    response.push_str("\r\n");
    if stream.write_all(response.as_bytes()).is_err() {
        return false;
    }

    let mut remaining = length;
    loop {
        if let Some(0) = remaining {
            return true;
        }
        let want = remaining
            .map(|rest| rest.min(256 * 1024) as usize)
            .unwrap_or(256 * 1024);
        let (chunk, eof) = feed.take(want);
        if chunk.is_empty() {
            if eof {
                // 承诺的字节数没发完就没数据了，这条连接只能断开
                return false;
            }
            continue;
        }
        let written = if remaining.is_some() {
            stream.write_all(&chunk).is_ok()
        } else {
            write!(stream, "{:X}\r\n", chunk.len())
                .and_then(|_| stream.write_all(&chunk))
                .and_then(|_| stream.write_all(b"\r\n"))
                .is_ok()
        };
        if !written {
            return false;
        }
        stats.bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        stats
            .buffered
            .store(feed.buffered() as u64, Ordering::Relaxed);
        if let Some(rest) = remaining.as_mut() {
            *rest = rest.saturating_sub(chunk.len() as u64);
        } else if eof {
            return stream.write_all(b"0\r\n\r\n").is_ok();
        }
    }
}

fn serve_probe(
    stream: &mut TcpStream,
    head: &RequestHead,
    urls: &[String],
    ua: &str,
    headers: &[(String, String)],
) -> bool {
    let mut response = None;
    for url in urls {
        let mut request = download_agent(ua).head(url);
        for (name, value) in headers {
            request = request.set(name, value);
        }
        if let Ok(value) = request.call() {
            response = Some(value);
            break;
        }
    }
    let status = response.as_ref().map(|value| value.status()).unwrap_or(502);
    let length = response
        .as_ref()
        .and_then(|value| value.header("Content-Length"))
        .unwrap_or("0")
        .to_string();
    let content_type = response
        .as_ref()
        .and_then(|value| value.header("Content-Type"))
        .unwrap_or("video/mp4")
        .to_string();
    let connection = if head.keep_alive { "keep-alive" } else { "close" };
    let text = format!(
        "HTTP/1.1 {status} OK\r\nConnection: {connection}\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\n\r\n"
    );
    stream.write_all(text.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_proxy_forwards_range_requests() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_url = format!("http://{}/video.mp4", upstream.local_addr().unwrap());
        // 假上游：一个 6 字节的「视频」。预读器会从请求的起点一路往下读，
        // 所以它应该看到开区间的 `Range: bytes=2-`，而不是精确的 `bytes=2-4`。
        let server = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(request.starts_with("GET /video.mp4"));
            assert!(
                request.to_ascii_lowercase().contains("range: bytes=2-"),
                "预读器应该请求开区间，实际收到：{request}"
            );
            let _ = stream.write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 2-4/6\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\ncde",
            );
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

    /// 弱网打脸：上游传了一半就断，预读器应该从断点重连把剩下的补齐。
    #[test]
    fn streaming_proxy_resumes_after_upstream_drop() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_url = format!("http://{}/video.mp4", upstream.local_addr().unwrap());
        let server = thread::spawn(move || {
            // 第一条连接：只给 3 字节就断
            let (mut stream, _) = upstream.accept().unwrap();
            let mut request = String::new();
            {
                let mut reader = BufReader::new(&mut stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    request.push_str(&line);
                }
            }
            assert!(request.starts_with("GET /video.mp4"));
            let _ = stream.write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 0-5/6\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\nabc",
            );
            drop(stream);

            // 第二条连接：必须从断点 3 续拉
            let (mut stream, _) = upstream.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(
                request.to_ascii_lowercase().contains("range: bytes=3-"),
                "重连应该从断点续拉，实际收到：{request}"
            );
            let _ = stream.write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\ndef",
            );
        });

        let proxy = StreamingProxy::start(vec![upstream_url], "test-agent", &[]).unwrap();
        let response = ureq::get(proxy.url())
            .set("Range", "bytes=0-5")
            .call()
            .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(response.into_string().unwrap(), "abcdef");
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

/// 流式下载到文件：边读边写，避免几十上百兆的视频整段塞进内存。
/// 先写 `.part`，成功后再改名，失败不会留下半截文件被当成"已缓存"。
pub fn download_to_file(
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
    let temp = target.with_extension("part");
    let _ = fs::remove_file(&temp);
    let result = (|| -> Result<u64, String> {
        let mut reader = response.into_reader();
        let mut file =
            fs::File::create(&temp).map_err(|error| format!("创建缓存文件失败：{error}"))?;
        let mut buffer = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let count = reader
                .read(&mut buffer)
                .map_err(|error| format!("读取下载数据失败：{error}"))?;
            if count == 0 {
                break;
            }
            file.write_all(&buffer[..count])
                .map_err(|error| format!("写入缓存失败：{error}"))?;
            total += count as u64;
        }
        file.flush()
            .map_err(|error| format!("写入缓存失败：{error}"))?;
        Ok(total)
    })();
    match result {
        Ok(0) => {
            let _ = fs::remove_file(&temp);
            Err("下载到的内容为空".to_string())
        }
        Ok(_) => fs::rename(&temp, target).map_err(|error| format!("写入缓存失败：{error}")),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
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
