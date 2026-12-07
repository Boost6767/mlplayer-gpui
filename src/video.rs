//! B 站视频页的播放内核：Media Foundation 解视频轨（RGB32），音频仍由 `AudioEngine` 播。
//!
//! 解码线程尽量往前解，把画面按时间戳塞进小队列，UI 每帧取「不超过播放位置的最新一帧」。
//! 网络流上的 `SourceReader` 很脆（seek 越界、断连、提前 EOS 都会让它再也吐不出帧），
//! 所以把它当成可抛弃对象：坏了就重开一路，连续失败才把错误交给 UI。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::RenderImage;
use windows::core::{Interface, HSTRING};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFMediaType, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_RGB32,
    MFSTARTUP_FULL, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VT_I8;

use crate::audio::PlaybackState;

/// Media Foundation 时间单位是 100ns。
const TICKS: f64 = 10_000_000.0;
/// 画面最多领先时钟多少秒：兼顾抗抖动和拖动响应。
const LEAD_SECONDS: f64 = 3.0;
/// 预读队列内存上限。
const QUEUE_BUDGET_BYTES: usize = 192 * 1024 * 1024;
/// 连续重开读者的次数上限。
const REOPEN_LIMIT: u32 = 5;
/// 重开总次数上限，兜底「出一帧就卡」的流。
const REOPEN_TOTAL_LIMIT: u32 = 24;
/// 同一位置反复 seek 却不出帧的次数上限。
const SEEK_LIMIT: u32 = 3;
/// 队列空且时钟在走，多久没新帧就判定读者僵死。
const STALL_SECONDS: f64 = 3.0;
/// 判僵死时要求时钟已前进多少秒，避免把缓冲慢当卡住。
const STALL_ADVANCE: f64 = 1.2;
/// 原地重新对齐的次数上限，超过才重开读者。
const RESYNC_LIMIT: u32 = 2;

pub struct VideoSession {
    /// 预读队列，按时间升序。
    queue: Arc<Mutex<VecDeque<(f64, Arc<RenderImage>)>>>,
    error: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    /// UI 拖动下发的定位请求（秒）。
    seek_request: Arc<Mutex<Option<f64>>>,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Clone)]
pub enum VideoSource {
    File(PathBuf),
    Stream(Arc<crate::net::StreamingProxy>),
}

impl VideoSession {
    pub fn open(source: VideoSource, clock: Arc<Mutex<PlaybackState>>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let error = Arc::new(Mutex::new(String::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seek_request = Arc::new(Mutex::new(None));
        let worker = {
            let worker = Worker {
                source,
                clock,
                queue: queue.clone(),
                error: error.clone(),
                stop: stop.clone(),
                seek_request: seek_request.clone(),
                emits: std::cell::Cell::new(0),
            };
            thread::spawn(move || worker.run())
        };
        Self {
            queue,
            error,
            stop,
            seek_request,
            worker: Some(worker),
        }
    }

    /// 跳转到 `seconds`：清空队列，由解码线程换一路新读者定位。
    pub fn seek(&self, seconds: f64) {
        if let Ok(mut request) = self.seek_request.lock() {
            *request = Some(seconds.max(0.0));
        }
        if let Ok(mut queue) = self.queue.lock() {
            queue.clear();
        }
    }

    /// 取 `clock` 该显示的那一帧，顺手丢掉过期帧。
    pub fn frame_at(&self, clock: f64) -> Option<Arc<RenderImage>> {
        let mut queue = self.queue.lock().ok()?;
        let mut chosen = None;
        while queue
            .front()
            .map(|(timestamp, _)| *timestamp <= clock + 0.02)
            .unwrap_or(false)
        {
            if let Some((_, frame)) = queue.pop_front() {
                chosen = Some(frame);
            }
        }
        chosen
    }

    /// 队列里还有几帧、队尾时间戳。UI 调试信息用。
    pub fn stats(&self) -> (usize, Option<f64>) {
        self.queue
            .lock()
            .map(|queue| (queue.len(), queue.back().map(|(timestamp, _)| *timestamp)))
            .unwrap_or((0, None))
    }

    pub fn error(&self) -> String {
        self.error.lock().map(|error| error.clone()).unwrap_or_default()
    }

    /// 解码线程还活着吗？退出后 UI 可以重开一路。
    pub fn alive(&self) -> bool {
        self.worker
            .as_ref()
            .map(|worker| !worker.is_finished())
            .unwrap_or(false)
    }
}

impl Drop for VideoSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 一路读者失败后的恢复方式。
enum Recover {
    /// 重开一路读者，位置沿用当前播放时钟。
    Reopen,
    /// 拖动：重开读者，并在读第一帧前定位到指定秒数。
    /// 原地 `SetCurrentPosition` 实测不可靠（返回成功但画面仍从原处开始）。
    SeekTo(f64),
    /// 无法恢复，把原因交给 UI。
    Fatal(String),
}

struct Worker {
    source: VideoSource,
    clock: Arc<Mutex<PlaybackState>>,
    queue: Arc<Mutex<VecDeque<(f64, Arc<RenderImage>)>>>,
    error: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    seek_request: Arc<Mutex<Option<f64>>>,
    /// 累计出图数，用来判断一路读者能不能用。
    emits: std::cell::Cell<u32>,
}

/// 把解码线程降到低于正常优先级，别抢 UI 和声卡回调的 CPU。
fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

impl Worker {
    fn run(self) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            lower_thread_priority();
            // 要通过本地 HTTP 代理读流，NOSOCKET 会关掉媒体框架的网络栈。
            match MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                Ok(()) => {
                    if let Err(error) = self.drive() {
                        if let Ok(mut slot) = self.error.lock() {
                            *slot = error;
                        }
                    }
                    let _ = MFShutdown();
                }
                Err(error) => {
                    if let Ok(mut slot) = self.error.lock() {
                        *slot = format!("媒体框架启动失败：{error}");
                    }
                }
            }
            CoUninitialize();
        }
    }

    /// 外层循环：一路读者坏了就换一路，连续失败才放弃。
    fn drive(&self) -> Result<(), String> {
        let mut restarts = 0u32;
        let mut total = 0u32;
        let mut last_emits = self.emits.get();
        // 下一路读者创建后直接落到哪个位置（秒）。
        let mut start_at: Option<f64> = None;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            match self.decode_once(start_at.take()) {
                Ok(()) => return Ok(()),
                Err(Recover::Fatal(message)) => return Err(message),
                Err(Recover::SeekTo(target)) => {
                    // 拖动是用户动作，不算读者故障：重置连续失败额度，立即重开。
                    start_at = Some(target);
                    restarts = 0;
                    last_emits = self.emits.get();
                    continue;
                }
                Err(Recover::Reopen) => {
                    // 正常出过图说明流本身没坏，把连续失败额度还回去。
                    let emits = self.emits.get();
                    if emits != last_emits {
                        last_emits = emits;
                        restarts = 0;
                    }
                    restarts += 1;
                    total += 1;
                    if restarts > REOPEN_LIMIT || total > REOPEN_TOTAL_LIMIT {
                        return Err("视频画面反复中断，已停止解码（拖动进度条可重试）".to_string());
                    }
                    if self.stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    fn decode_once(&self, start_at: Option<f64>) -> Result<(), Recover> {
        unsafe {
            let reader = open_reader(&self.source).map_err(Recover::Fatal)?;
            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let media_type = reader
                .GetCurrentMediaType(stream)
                .map_err(|error| Recover::Fatal(format!("视频轨读取失败：{error}")))?;
            let packed = media_type
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|error| Recover::Fatal(format!("视频尺寸读取失败：{error}")))?;
            let width = (packed >> 32) as u32;
            let height = (packed & 0xFFFF_FFFF) as u32;
            if width == 0 || height == 0 {
                return Err(Recover::Fatal("视频轨没有可用的画面尺寸".to_string()));
            }
            let frame_bytes = width as usize * height as usize * 4;
            let capacity = (QUEUE_BUDGET_BYTES / frame_bytes.max(1)).clamp(6, 60);

            // 先定位再读第一帧：新读者里没有旧位置的残留帧，定位才准。
            let (clock_position, _, _, duration) = clock_state(&self.clock);
            let mut last_position = start_at.unwrap_or(clock_position);
            if start_at.is_some() && duration > 0.5 {
                // 超出片长的定位会报 MF_E_INVALID_POSITION。
                last_position = last_position.clamp(0.0, duration - 0.05);
            }
            // 定位后给时钟 1 秒宽限：音频 seek 是异步的，别误判成又跳了一次。
            let position_grace = start_at.map(|_| Instant::now());
            // 用第一帧核对定位是否生效。
            let mut verify_seek = start_at.is_some();
            if last_position > 0.5 {
                // 定位失败不致命，由后面的追帧逻辑逼近目标。
                let _ = seek_reader(&reader, last_position);
            }
            self.clear_queue();

            let mut buffer = vec![0u8; frame_bytes];
            let mut empty_reads = 0u32;
            let mut seeks_without_frame = 0u32;
            let mut resyncs = 0u32;
            let mut last_push = Instant::now();
            let mut push_clock = last_position;
            let mut tail_time = last_position;
            let mut primed = false;
            // 从这里开始连续解到远落后于时钟的帧（长 GOP 的正常追赶，不算 seek 失败）。
            let mut behind_since: Option<Instant> = None;
            loop {
                if self.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let (position, paused, finished, duration) = clock_state(&self.clock);
                if finished {
                    return Ok(());
                }
                let request = self
                    .seek_request
                    .lock()
                    .ok()
                    .and_then(|mut request| request.take());
                if let Some(target) = request {
                    self.clear_queue();
                    return Err(Recover::SeekTo(target));
                }
                // 位置被外部改掉（快捷键、恢复播放等）时同样换读者重新定位。
                let in_grace = position_grace
                    .map(|at| at.elapsed() < Duration::from_secs(1))
                    .unwrap_or(false);
                if !in_grace && (position - last_position).abs() > 0.75 {
                    self.clear_queue();
                    return Err(Recover::SeekTo(position));
                }
                last_position = position;
                if paused && primed {
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }
                // 预读够了就停手。
                let tail = tail_time.max(position);
                if queue_len(&self.queue) >= capacity || tail - position > LEAD_SECONDS {
                    thread::sleep(Duration::from_millis(8));
                    continue;
                }
                // 队列空着却久久不出新帧：先原地重新对齐抢救。
                if queue_len(&self.queue) == 0
                    && !paused
                    && last_push.elapsed().as_secs_f64() > STALL_SECONDS
                    && position - push_clock > STALL_ADVANCE
                {
                    resyncs += 1;
                    if resyncs > RESYNC_LIMIT {
                        return Err(Recover::Reopen);
                    }
                    seek_reader(&reader, position).map_err(|_| Recover::Reopen)?;
                    last_push = Instant::now();
                    push_clock = position;
                    tail_time = position;
                    primed = false;
                    continue;
                }

                let mut flags = 0u32;
                let mut timestamp = 0i64;
                let mut sample = None;
                reader
                    .ReadSample(stream, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample))
                    .map_err(|_| Recover::Reopen)?;
                if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                    return Err(Recover::Reopen);
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    // 时钟没到片尾却 EOS：流被截断或 seek 越界，换一路接着放。
                    if !paused && duration > 0.0 && position < duration - 2.0 {
                        return Err(Recover::Reopen);
                    }
                    if queue_len(&self.queue) > 0 {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    return Ok(());
                }
                let Some(sample) = sample else {
                    // 没有样本只是流事件，连续空读太久才认定读者死了。
                    empty_reads += 1;
                    if empty_reads > 200 {
                        return Err(Recover::Reopen);
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                empty_reads = 0;

                let frame_time = timestamp as f64 / TICKS;
                let ahead = frame_time - position;
                // 定位后第一帧就落后一个 GOP 以上：定位没生效，补一次原地定位。
                if verify_seek {
                    verify_seek = false;
                    if position - frame_time > 8.0 {
                        let _ = seek_reader(&reader, position);
                        continue;
                    }
                }
                // 落后多是 seek 落在前面的关键帧，顺着解完 GOP 就能追上；
                // 连续追 4 秒还追不上才认定 seek 失败，原地重新对齐。
                if ahead < -2.0 {
                    let since = *behind_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(4) {
                        seeks_without_frame += 1;
                        if seeks_without_frame > SEEK_LIMIT {
                            return Err(Recover::Reopen);
                        }
                        seek_reader(&reader, position).map_err(|_| Recover::Reopen)?;
                        self.clear_queue();
                        last_push = Instant::now();
                        push_clock = position;
                        tail_time = position;
                        primed = false;
                        behind_since = None;
                    }
                    continue;
                }
                behind_since = None;
                // 过期的帧直接丢，但 120ms 没出过帧就强制放行，避免画面定住。
                if ahead < -0.1 && last_push.elapsed() < Duration::from_millis(120) {
                    continue;
                }

                let mut data: *mut u8 = std::ptr::null_mut();
                let mut length = 0u32;
                let mut stride = (width * 4) as i32;
                let mut two_d: Option<IMF2DBuffer> = None;
                // 优先锁样本自带缓冲，`ConvertToContiguousBuffer` 会多拷一遍整帧。
                let mut media_buffer = None;
                if let Ok(buffer) = sample.GetBufferByIndex(0) {
                    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
                        let mut scanline: *mut u8 = std::ptr::null_mut();
                        let mut pitch = 0i32;
                        if buffer2d.Lock2D(&mut scanline, &mut pitch).is_ok() {
                            data = scanline;
                            if pitch != 0 {
                                stride = pitch;
                            }
                            two_d = Some(buffer2d);
                            media_buffer = Some(buffer);
                        }
                    }
                }
                if media_buffer.is_none() {
                    let buffer = match sample.ConvertToContiguousBuffer() {
                        Ok(buffer) => buffer,
                        Err(_) => return Err(Recover::Reopen),
                    };
                    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
                        let mut scanline: *mut u8 = std::ptr::null_mut();
                        let mut pitch = 0i32;
                        if buffer2d.Lock2D(&mut scanline, &mut pitch).is_ok() {
                            data = scanline;
                            if pitch != 0 {
                                stride = pitch;
                            }
                            two_d = Some(buffer2d);
                        }
                    }
                    if two_d.is_none()
                        && buffer.Lock(&mut data, None, Some(&mut length)).is_err()
                    {
                        return Err(Recover::Reopen);
                    }
                    media_buffer = Some(buffer);
                }
                let media_buffer = media_buffer.expect("buffer is set above");
                copy_frame(data as *const u32, width, height, stride, &mut buffer);
                if let Some(buffer2d) = &two_d {
                    let _ = buffer2d.Unlock2D();
                }
                let _ = media_buffer.Unlock();

                let bytes = std::mem::take(&mut buffer);
                if let Some(pixels) = image::RgbaImage::from_raw(width, height, bytes) {
                    let frame = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
                    if let Ok(mut queue) = self.queue.lock() {
                        queue.push_back((frame_time, frame));
                    }
                    self.emits.set(self.emits.get() + 1);
                    tail_time = frame_time;
                    last_push = Instant::now();
                    push_clock = position;
                    seeks_without_frame = 0;
                    resyncs = 0;
                    primed = true;
                }
                buffer = vec![0u8; frame_bytes];
            }
        }
    }

    fn clear_queue(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.clear();
        }
    }
}

fn queue_len(queue: &Arc<Mutex<VecDeque<(f64, Arc<RenderImage>)>>>) -> usize {
    queue.lock().map(|queue| queue.len()).unwrap_or(0)
}

fn clock_state(clock: &Arc<Mutex<PlaybackState>>) -> (f64, bool, bool, f64) {
    clock
        .lock()
        .map(|state| (state.live_position(), state.paused, state.finished, state.duration))
        .unwrap_or((0.0, true, false, 0.0))
}

/// `guidTimeFormat` 必须给 `GUID_NULL` 的地址，时间单位 100ns；传空指针会让 MF 崩。
unsafe fn seek_reader(reader: &IMFSourceReader, seconds: f64) -> Result<(), String> {
    use std::mem::ManuallyDrop;

    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };

    let mut value = PROPVARIANT::default();
    value.Anonymous = PROPVARIANT_0 {
        Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
            vt: VT_I8,
            wReserved1: 0,
            wReserved2: 0,
            wReserved3: 0,
            Anonymous: PROPVARIANT_0_0_0 {
                hVal: (seconds.max(0.0) * TICKS) as i64,
            },
        }),
    };
    let format = windows::core::GUID::zeroed();
    reader
        .SetCurrentPosition(&format, &value)
        .map_err(|error| format!("视频定位失败：{error}"))
}

unsafe fn open_reader(source: &VideoSource) -> Result<IMFSourceReader, String> {
    // 基础视频处理是经典管线（解码器 → 软件色彩转换 → RGB32），拖动定位可靠；
    // 高级视频处理会插入 GPU 视频处理器，实测定位后画面仍从原处开始，只作兜底。
    match open_reader_with(source, false) {
        Ok(reader) => Ok(reader),
        Err(_) => open_reader_with(source, true),
    }
}

unsafe fn open_reader_with(
    source: &VideoSource,
    advanced: bool,
) -> Result<IMFSourceReader, String> {
    let mut attributes = None;
    MFCreateAttributes(&mut attributes, 2).map_err(hresult)?;
    let attributes = attributes.ok_or("媒体框架属性创建失败")?;
    if advanced {
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
            .map_err(hresult)?;
    } else {
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(hresult)?;
    }

    let url = match source {
        VideoSource::File(path) => path.to_string_lossy().into_owned(),
        VideoSource::Stream(proxy) => proxy.url().to_string(),
    };
    let reader =
        MFCreateSourceReaderFromURL(&HSTRING::from(url), &attributes).map_err(hresult)?;
    let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    reader
        .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
        .map_err(hresult)?;
    reader.SetStreamSelection(video, true).map_err(hresult)?;

    let output: IMFMediaType = MFCreateMediaType().map_err(hresult)?;
    output
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(hresult)?;
    output
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
        .map_err(hresult)?;
    reader
        .SetCurrentMediaType(video, None, &output)
        .map_err(hresult)?;
    Ok(reader)
}

/// MF 的 RGB32 在内存里是 BGRA，把 X 位填成不透明；stride 为负表示自下而上存储。
unsafe fn copy_frame(source: *const u32, width: u32, height: u32, stride: i32, target: &mut [u8]) {
    let row = width as usize;
    let dst = target.as_mut_ptr() as *mut u32;
    let mut step = (stride as isize) / 4;
    if step < 0 {
        step = -step;
    }
    if step == 0 {
        step = row as isize;
    }
    for y in 0..height as usize {
        let source_row = if stride >= 0 {
            y
        } else {
            height as usize - 1 - y
        };
        let src = source.offset(source_row as isize * step);
        let dst_row = dst.add(y * row);
        for x in 0..row {
            *dst_row.add(x) = *src.add(x) | 0xFF00_0000;
        }
    }
}

fn hresult(error: windows::core::Error) -> String {
    format!("视频解码失败：{error}")
}
