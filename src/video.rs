//! B 站视频页的播放内核。
//!
//! 视频轨交给系统自带的 Media Foundation（`IMFSourceReader` 输出 RGB32），
//! 音频仍由 `AudioEngine` 播同一个 mp4，因此音量、暂停、seek、EQ 全部复用主播放器。
//! 画面跟着音频时钟走：落后就丢帧，超前就等；`seek` 直接把解码器跳到新位置。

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
/// 时钟和帧时间差在这个范围内就不再等，直接出图。
const SYNC_TOLERANCE: f64 = 0.004;

pub struct VideoSession {
    frame: Arc<Mutex<Option<Arc<RenderImage>>>>,
    error: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
}

pub enum VideoSource {
    File(PathBuf),
    Stream(Arc<crate::net::StreamingProxy>),
}

impl VideoSession {
    /// `clock` 是主播放器的状态，画面的节奏完全跟着它。
    pub fn open(source: VideoSource, clock: Arc<Mutex<PlaybackState>>) -> Self {
        let session = Self {
            frame: Arc::new(Mutex::new(None)),
            error: Arc::new(Mutex::new(String::new())),
            stop: Arc::new(AtomicBool::new(false)),
        };
        let worker = Worker {
            source,
            clock,
            frame: session.frame.clone(),
            error: session.error.clone(),
            stop: session.stop.clone(),
        };
        thread::spawn(move || worker.run());
        session
    }

    /// 当前这一帧，UI 每帧取一次。
    pub fn frame(&self) -> Option<Arc<RenderImage>> {
        self.frame.lock().ok().and_then(|frame| frame.clone())
    }

    pub fn error(&self) -> String {
        self.error.lock().map(|error| error.clone()).unwrap_or_default()
    }
}

impl Drop for VideoSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Worker {
    source: VideoSource,
    clock: Arc<Mutex<PlaybackState>>,
    frame: Arc<Mutex<Option<Arc<RenderImage>>>>,
    error: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    fn run(self) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            match MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                Ok(()) => {
                    if let Err(error) = self.decode() {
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

    fn decode(&self) -> Result<(), String> {
        unsafe {
            let reader = open_reader(&self.source)?;
            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let media_type = reader.GetCurrentMediaType(stream).map_err(hresult)?;
            let packed = media_type.GetUINT64(&MF_MT_FRAME_SIZE).map_err(hresult)?;
            let width = (packed >> 32) as u32;
            let height = (packed & 0xFFFF_FFFF) as u32;
            if width == 0 || height == 0 {
                return Err("视频轨没有可用的画面尺寸".to_string());
            }

            let mut buffer = vec![0u8; width as usize * height as usize * 4];
            let mut last_position = 0.0f64;
            let mut empty_reads = 0u32;
            // 解码跟不上时用来兜底：丢掉若干帧后必须放行一帧，否则画面会停住
            let mut last_emit = Instant::now();
            // 暂停状态进场（比如从进度条接回画面）时，也要先解出一帧，
            // 否则页面一直停在「正在缓冲第一帧…」。
            let mut primed = false;
            loop {
                if self.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let (position, paused, finished) = clock_state(&self.clock);
                if finished {
                    return Ok(());
                }
                // 用户拖动进度条或切了位置：解码器跟着跳
                if (position - last_position).abs() > 0.75 {
                    seek_reader(&reader, position)?;
                    last_position = position;
                    empty_reads = 0;
                    last_emit = Instant::now();
                    continue;
                }
                last_position = position;
                if paused && primed {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }

                let mut flags = 0u32;
                let mut timestamp = 0i64;
                let mut sample = None;
                reader
                    .ReadSample(stream, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample))
                    .map_err(hresult)?;
                if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                    return Err("视频解码出错".to_string());
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(());
                }
                let Some(sample) = sample else {
                    // 没有样本只是流事件，连续空读说明该停了
                    empty_reads += 1;
                    if empty_reads > 64 {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                empty_reads = 0;

                let frame_time = timestamp as f64 / TICKS;
                let mut wait = frame_time - clock_state(&self.clock).0;
                // 帧时间远在时钟之后（超过 1 秒）：说明 seek 没落到目标位置，
                // 干等下去画面会一直定住，直接重新对齐播放时钟。
                if wait > 1.0 {
                    let (position, _, _) = clock_state(&self.clock);
                    seek_reader(&reader, position)?;
                    last_position = position;
                    last_emit = Instant::now();
                    continue;
                }
                // 落后太多：这帧已经过期。但不能一路丢下去——解码速度跟不上时
                // 那样会一帧都出不来，画面就定住了；120ms 没出过图就强制放行。
                if wait < -0.2 && last_emit.elapsed() < Duration::from_millis(120) {
                    continue;
                }
                // 等这帧到点。注意上限：等待期间用户可能把进度条往回拖，
                // 时钟一下退到几百秒前，wait 会变成几百秒——在这里傻等就是
                // 「声音在走、画面卡死」。遇到这种失步立刻退出，交给下面重新对齐。
                while wait > SYNC_TOLERANCE && wait <= 1.0 && !self.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis((wait * 1000.0).min(20.0) as u64));
                    let (position, paused, _) = clock_state(&self.clock);
                    if paused {
                        break;
                    }
                    wait = frame_time - position;
                }
                if self.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if wait > 1.0 {
                    let (position, _, _) = clock_state(&self.clock);
                    seek_reader(&reader, position)?;
                    last_position = position;
                    last_emit = Instant::now();
                    continue;
                }

                let media_buffer = sample.ConvertToContiguousBuffer().map_err(hresult)?;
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
                    media_buffer
                        .Lock(&mut data, None, Some(&mut length))
                        .map_err(hresult)?;
                }
                copy_frame(data as *const u32, width, height, stride, &mut buffer);
                if let Some(buffer2d) = &two_d {
                    let _ = buffer2d.Unlock2D();
                }
                let _ = media_buffer.Unlock();

                let bytes = std::mem::take(&mut buffer);
                if let Some(buffer) = image::RgbaImage::from_raw(width, height, bytes) {
                    let image = RenderImage::new(vec![image::Frame::new(buffer)]);
                    if let Ok(mut slot) = self.frame.lock() {
                        *slot = Some(Arc::new(image));
                    }
                }
                buffer = vec![0u8; width as usize * height as usize * 4];
                last_emit = Instant::now();
                primed = true;
            }
        }
    }
}

fn clock_state(clock: &Arc<Mutex<PlaybackState>>) -> (f64, bool, bool) {
    clock
        .lock()
        .map(|state| (state.position, state.paused, state.finished))
        .unwrap_or((0.0, true, false))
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
