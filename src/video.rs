//! B 站视频页的播放内核。
//!
//! 视频轨交给系统自带的 Media Foundation（`IMFSourceReader` 输出 RGB32），
//! 音频仍由 `AudioEngine` 播同一个 mp4，因此音量、暂停、seek、EQ 全部复用主播放器。
//!
//! 在播放时钟上的处理：解码线程**不**跟着时钟一帧一帧地等，而是尽量往前解，
//! 把画面按时间戳塞进一个小队列（预读约 1.2 秒 / 受内存上限约束），
//! UI 每帧从队列里取“时间戳不超过播放位置的最新一帧”。这样网络抖一下、
//! 解码慢一帧，都还有几帧余量顶着，不会立刻卡住。
//!
//! 网络流上的 `SourceReader` 很脆：seek 越界、连接被掐、EOS 提前返回都会让同一个
//! 读者再也吐不出帧，而声音照旧在放——现象就是「画面卡住、声音正常」。所以这里
//! 把读者当成可抛弃对象：先原地重新对齐，对不上再重开一路，连续失败才写错误交给 UI。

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
    MFSTARTUP_NOSOCKET, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VT_I8;

use crate::audio::PlaybackState;

/// Media Foundation 的时间单位是 100ns。
const TICKS: f64 = 10_000_000.0;
/// 画面最多预读到时时钟之后多少秒。太小起不到缓冲作用，太大会拖慢 seek 的响应，
/// 而且会让解码线程一直满负荷跑、抢渲染的 CPU。
const LEAD_SECONDS: f64 = 3.0;
/// 预读队列占用的内存上限（按帧尺寸换算成帧数，再夹在 6~60 帧之间）。
/// 720p 一帧 3.5MB，192MB 能攒 50 多帧（约 2 秒）；1080p 也能有 20 帧。
const QUEUE_BUDGET_BYTES: usize = 192 * 1024 * 1024;
/// 连续重开解码器的次数上限，超过就认输并把原因交给 UI。
const REOPEN_LIMIT: u32 = 5;
/// 但一路读者只要正常出过图，额度就会还回去；这里给一个总量上限兜底，
/// 免得「出一帧就卡」的流把我们带进无限重开的循环。
const REOPEN_TOTAL_LIMIT: u32 = 24;
/// 在同一个位置上反复 seek 却一帧都没出，超过这个次数就重开。
const SEEK_LIMIT: u32 = 3;
/// 队列空着、时钟在走，多久没进来新帧就判定读者僵住（秒）。
const STALL_SECONDS: f64 = 3.0;
/// 判僵死时要求时钟已经往前走了多少秒，避免把「缓冲慢」当卡住。
const STALL_ADVANCE: f64 = 1.2;
/// 原地重新对齐（不换连接）的次数上限，超过才真的重开读者。
const RESYNC_LIMIT: u32 = 2;

pub struct VideoSession {
    /// 预读队列：时间戳 → 画面，按时间升序。
    queue: Arc<Mutex<VecDeque<(f64, Arc<RenderImage>)>>>,
    error: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Clone)]
pub enum VideoSource {
    File(PathBuf),
    Stream(Arc<crate::net::StreamingProxy>),
}

impl VideoSession {
    /// `clock` 是主播放器的状态，画面的节奏完全跟着它。
    pub fn open(source: VideoSource, clock: Arc<Mutex<PlaybackState>>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let error = Arc::new(Mutex::new(String::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let worker = Worker {
                source,
                clock,
                queue: queue.clone(),
                error: error.clone(),
                stop: stop.clone(),
                emits: std::cell::Cell::new(0),
            };
            thread::spawn(move || worker.run())
        };
        Self {
            queue,
            error,
            stop,
            worker: Some(worker),
        }
    }

    /// 取播放位置 `clock` 该显示的那一帧：队列里最后一个时间戳不超过它的。
    ///
    /// 顺手把过期的帧丢掉（它们已经没机会显示了，留着只占内存）。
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

    /// 预读状态：队列里还有几帧、队尾的时间戳。UI 的调试信息用。
    pub fn stats(&self) -> (usize, Option<f64>) {
        self.queue
            .lock()
            .map(|queue| (queue.len(), queue.back().map(|(timestamp, _)| *timestamp)))
            .unwrap_or((0, None))
    }

    pub fn error(&self) -> String {
        self.error.lock().map(|error| error.clone()).unwrap_or_default()
    }

    /// 解码线程还活着吗？已经退出（出错或被卡死）时，UI 可以重开一路。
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
    /// 换一个新的 SourceReader 接着放（位置沿用当前播放时钟）
    Reopen,
    /// 再重开也没意义，把原因报给 UI
    Fatal(String),
}

struct Worker {
    source: VideoSource,
    clock: Arc<Mutex<PlaybackState>>,
    queue: Arc<Mutex<VecDeque<(f64, Arc<RenderImage>)>>>,
    error: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    /// 累计出过多少张图：用来判断一路读者到底能不能用
    emits: std::cell::Cell<u32>,
}

impl Worker {
    fn run(self) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            match MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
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
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            match self.decode_once() {
                Ok(()) => return Ok(()),
                Err(Recover::Fatal(message)) => return Err(message),
                Err(Recover::Reopen) => {
                    // 这一路只要正常出过图，就说明流本身没坏（只是偶发卡顿），
                    // 把连续失败额度还回去，否则几次小卡就彻底放弃了。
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
                    // 给网络和解复用器一点恢复时间
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    fn decode_once(&self) -> Result<(), Recover> {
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
            // 预读深度：按内存预算换算，避免 4K 时把内存吃爆
            let capacity = (QUEUE_BUDGET_BYTES / frame_bytes.max(1)).clamp(6, 60);

            // 重开一路读者时先对齐到当前播放位置，否则会从第一帧重新解码
            let mut last_position = clock_state(&self.clock).0;
            if last_position > 0.5 {
                seek_reader(&reader, last_position).map_err(Recover::Fatal)?;
            }
            self.clear_queue();

            let mut buffer = vec![0u8; frame_bytes];
            let mut empty_reads = 0u32;
            // 同一个位置上反复 seek 却一帧都没出：多半是读者已经不认偏移量了
            let mut seeks_without_frame = 0u32;
            // 队列空着却久久不出新帧时的原地抢救次数
            let mut resyncs = 0u32;
            // 上一次真正塞进队列的时刻 / 当时的播放位置
            let mut last_push = Instant::now();
            let mut push_clock = last_position;
            // 队尾时间戳：判断预读是不是已经够深
            let mut tail_time = last_position;
            // 本次读者是否已经出过帧（暂停时要靠它决定还要不要继续解）
            let mut primed = false;
            loop {
                if self.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let (position, paused, finished, duration) = clock_state(&self.clock);
                if finished {
                    return Ok(());
                }
                // 用户拖动进度条或切了位置：解码器跟着跳，队列里的旧画面作废
                if (position - last_position).abs() > 0.75 {
                    seek_reader(&reader, position).map_err(|_| Recover::Reopen)?;
                    self.clear_queue();
                    last_position = position;
                    empty_reads = 0;
                    seeks_without_frame = 0;
                    resyncs = 0;
                    last_push = Instant::now();
                    push_clock = position;
                    tail_time = position;
                    primed = false;
                    continue;
                }
                last_position = position;
                if paused && primed {
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }
                // 预读够了就停手：队列满，或者队尾已经超前播放位置太多。
                // 这里是卡顿和内存的平衡点——1.2 秒的余量足够顶住常见的网络抖动。
                let tail = tail_time.max(position);
                if queue_len(&self.queue) >= capacity || tail - position > LEAD_SECONDS {
                    thread::sleep(Duration::from_millis(8));
                    continue;
                }
                // 队列空着、时钟还在走，却久久等不到新帧：读者僵住了。
                // 先用原地重新对齐抢救（不动连接、不丢已缓冲的数据）。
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
                    // 时钟还没到片尾却报 EOS：网络流被截断或 seek 越界，
                    // 换一路读者从当前位置接着放，否则画面就永远停在最后一帧。
                    if !paused && duration > 0.0 && position < duration - 2.0 {
                        return Err(Recover::Reopen);
                    }
                    // 正常到片尾：队列里剩下的帧让 UI 播完再收工
                    if queue_len(&self.queue) > 0 {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    return Ok(());
                }
                let Some(sample) = sample else {
                    // 没有样本只是流事件（缓冲、重连），连续空读太久才认定读者死了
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
                // 这一帧比时钟落后太多：说明 seek 没落到目标位置，重新对齐。
                // 必须限次——读者要是不认偏移量，无限重试就是「画面永远定住」。
                if ahead < -2.0 {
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
                    continue;
                }
                // 略微过期的帧（拖地/追赶时常见）直接丢掉，不进队列
                if ahead < -0.1 {
                    continue;
                }

                let media_buffer = match sample.ConvertToContiguousBuffer() {
                    Ok(buffer) => buffer,
                    Err(_) => return Err(Recover::Reopen),
                };
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut length = 0u32;
                let mut stride = (width * 4) as i32;
                // 优先用 2D 缓冲接口，能拿到真实的每行字节数（可能带对齐填充）
                let mut two_d: Option<IMF2DBuffer> = None;
                if let Ok(buffer2d) = media_buffer.cast::<IMF2DBuffer>() {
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
                if two_d.is_none() {
                    if media_buffer.Lock(&mut data, None, Some(&mut length)).is_err() {
                        return Err(Recover::Reopen);
                    }
                }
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
        .map(|state| (state.position, state.paused, state.finished, state.duration))
        .unwrap_or((0.0, true, false, 0.0))
}

/// SourceReader 的 seek 要传 PROPVARIANT，时间单位固定 100ns。
///
/// 注意 `guidTimeFormat` 必须给 `GUID_NULL` 的地址，传空指针会让 Media Foundation 崩掉。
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
    let mut attributes = None;
    MFCreateAttributes(&mut attributes, 2).map_err(hresult)?;
    let attributes = attributes.ok_or("媒体框架属性创建失败")?;
    attributes
        .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
        .map_err(hresult)?;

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

/// 把 Media Foundation 的 RGB32（内存里是 BGRA）拷进连续缓冲，顺手把 X 位填成不透明。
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
        // stride 为负表示图像自下而上存储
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