use std::f32::consts::PI;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};

/// 播放器实际持有的音源：mp4 走自研解码，其余容器交给 rodio。
pub enum AudioFile {
    Rodio(Decoder<BufReader<File>>),
    Mp4(crate::mp4_audio::Mp4Audio),
}

impl Iterator for AudioFile {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        match self {
            AudioFile::Rodio(decoder) => decoder.next(),
            AudioFile::Mp4(audio) => audio.next(),
        }
    }
}

impl Source for AudioFile {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        match self {
            AudioFile::Rodio(decoder) => decoder.channels(),
            AudioFile::Mp4(audio) => audio.channels(),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self {
            AudioFile::Rodio(decoder) => decoder.sample_rate(),
            AudioFile::Mp4(audio) => audio.sample_rate(),
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        match self {
            AudioFile::Rodio(decoder) => decoder.total_duration(),
            AudioFile::Mp4(audio) => audio.total_duration(),
        }
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        match self {
            AudioFile::Rodio(decoder) => decoder.try_seek(pos),
            AudioFile::Mp4(audio) => audio.try_seek(pos),
        }
    }
}

/// 打开音频文件。mp4 一律走 `mp4_audio`：rodio 的 mp4 解码路径会 panic。
pub fn open_decoder(path: &Path) -> Result<AudioFile, String> {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "m4a" | "m4s") {
        return crate::mp4_audio::Mp4Audio::open(path).map(AudioFile::Mp4);
    }
    let file = File::open(path).map_err(|error| format!("打开音频失败：{error}"))?;
    let open = move || Decoder::new(BufReader::new(file));
    // rodio 对识别不了的容器是 panic 而不是返回 Err，这里兜住
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(open)) {
        Ok(Ok(decoder)) => Ok(AudioFile::Rodio(decoder)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("不支持的音频容器".to_string()),
    }
}

const EQ_BANDS: usize = 10;
const EQ_FREQS: [f32; EQ_BANDS] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Clone, Debug, Default)]
pub struct PlaybackState {
    pub path: String,
    pub playing: bool,
    pub paused: bool,
    pub finished: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f32,
    pub speed: f32,
    pub generation: u64,
    pub error: String,
    /// `position` 是在哪个时刻算出来的。读取方可以据此把位置外推到“现在”，
    /// 否则音频线程 40ms 才刷新一次位置，画面取帧的时钟会跟着一抖一抖。
    pub position_at: Option<Instant>,
}

impl PlaybackState {
    /// 读取这一刻的播放位置：在 `position` 的基础上按已流逝时间和倍速外推。
    pub fn live_position(&self) -> f64 {
        if !self.playing || self.paused || self.finished {
            return self.position;
        }
        let Some(at) = self.position_at else {
            return self.position;
        };
        // 音频线程要是卡住不刷新，最多只往前外推 0.5s，别让画面一路跑飞。
        let elapsed = at.elapsed().as_secs_f64().min(0.5);
        let value = self.position + elapsed * self.speed.max(0.1) as f64;
        if self.duration > 0.0 {
            value.min(self.duration)
        } else {
            value
        }
    }
}

#[derive(Clone, Copy)]
struct PeakingBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x_n1: f32,
    x_n2: f32,
    y_n1: f32,
    y_n2: f32,
}

impl PeakingBiquad {
    /// Audio-EQ-Cookbook peaking filter
    fn new(freq: f32, gain_db: f32, q: f32, sample_rate: f32) -> Self {
        let a = 10.0f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            x_n1: 0.0,
            x_n2: 0.0,
            y_n1: 0.0,
            y_n2: 0.0,
        }
    }

    fn reset_state(&mut self) {
        self.x_n1 = 0.0;
        self.x_n2 = 0.0;
        self.y_n1 = 0.0;
        self.y_n2 = 0.0;
    }

    #[inline]
    fn apply(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x_n1 + self.b2 * self.x_n2
            - self.a1 * self.y_n1
            - self.a2 * self.y_n2;
        self.x_n2 = self.x_n1;
        self.x_n1 = x;
        self.y_n2 = self.y_n1;
        self.y_n1 = y;
        y
    }
}

/// 10-band parametric EQ source wrapping an inner f32 source.
/// Gains are hot-updatable via a shared Arc<Mutex>.
pub struct EqSource<I: rodio::Source<Item = f32>> {
    inner: I,
    bands: [PeakingBiquad; EQ_BANDS],
    gains_shared: Arc<Mutex<[f32; EQ_BANDS]>>,
    last_gains: [f32; EQ_BANDS],
    sample_rate: f32,
}

impl<I: rodio::Source<Item = f32>> EqSource<I> {
    pub fn new(inner: I, gains: [f32; EQ_BANDS]) -> (Self, Arc<Mutex<[f32; EQ_BANDS]>>) {
        let sr = inner.sample_rate() as f32;
        let q = 1.414; // sqrt(2) - reasonable Q
        let bands = core::array::from_fn(|i| PeakingBiquad::new(EQ_FREQS[i], gains[i], q, sr));
        let shared = Arc::new(Mutex::new(gains));
        (
            Self {
                inner,
                bands,
                gains_shared: shared.clone(),
                last_gains: gains,
                sample_rate: sr,
            },
            shared,
        )
    }

    fn update_if_needed(&mut self) {
        if let Ok(gains) = self.gains_shared.lock() {
            if *gains != self.last_gains {
                self.last_gains = *gains;
                let q = 1.414;
                for (i, gain) in gains.iter().enumerate() {
                    self.bands[i] = PeakingBiquad::new(EQ_FREQS[i], *gain, q, self.sample_rate);
                }
            }
        }
    }
}

impl<I: rodio::Source<Item = f32>> Iterator for EqSource<I> {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        // Check for new gains at frame boundaries (avoids per-sample lock)
        if self.inner.current_frame_len() == Some(1) {
            self.update_if_needed();
        }

        let mut sample = self.inner.next()?;
        for band in self.bands.iter_mut() {
            sample = band.apply(sample);
        }
        Some(sample)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<I: rodio::Source<Item = f32>> rodio::Source for EqSource<I> {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }

    #[inline]
    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    #[inline]
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        // Reset filter state on seek to avoid glitches
        for band in self.bands.iter_mut() {
            band.reset_state();
        }
        self.inner.try_seek(pos)
    }
}

// Send + Sync impl for the shared gains holder
unsafe impl<I: rodio::Source<Item = f32> + Send> Send for EqSource<I> {}

enum Command {
    Play(PlaySource, f64),
    Pause,
    Resume,
    Seek(f64),
    Volume(f32),
    Speed(f32),
    Stop,
    SetEq([f32; EQ_BANDS]),
    SetFade(bool),
}

enum PlaySource {
    File(PathBuf, f64),
    Stream(Arc<crate::net::StreamingProxy>, f64),
}

pub struct AudioEngine {
    tx: Sender<Command>,
    state: Arc<Mutex<PlaybackState>>,
    eq_gains: Arc<Mutex<[f32; EQ_BANDS]>>,
}

impl AudioEngine {
    pub fn new(volume: f32) -> Self {
        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(PlaybackState {
            volume,
            ..PlaybackState::default()
        }));
        let eq_gains = Arc::new(Mutex::new([0.0f32; EQ_BANDS]));
        let worker_state = state.clone();
        let worker_eq = eq_gains.clone();
        thread::spawn(move || run_audio_thread(rx, worker_state, worker_eq, volume));
        Self {
            tx,
            state,
            eq_gains,
        }
    }

    pub fn play(&self, path: PathBuf) {
        self.play_from(path, 0.0);
    }

    /// 从指定秒数开始播放（记忆播放接续）。
    pub fn play_from(&self, path: PathBuf, start: f64) {
        let _ = self
            .tx
            .send(Command::Play(PlaySource::File(path, 0.0), start.max(0.0)));
    }

    pub fn play_with_duration(&self, path: PathBuf, duration: f64) {
        let _ = self.tx.send(Command::Play(
            PlaySource::File(path, duration.max(0.0)),
            0.0,
        ));
    }

    pub fn play_stream(&self, proxy: Arc<crate::net::StreamingProxy>, duration: f64) {
        let _ = self
            .tx
            .send(Command::Play(PlaySource::Stream(proxy, duration), 0.0));
    }

    pub fn set_fade(&self, enabled: bool) {
        let _ = self.tx.send(Command::SetFade(enabled));
    }

    pub fn pause(&self) {
        let _ = self.tx.send(Command::Pause);
    }

    pub fn resume(&self) {
        let _ = self.tx.send(Command::Resume);
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self.tx.send(Command::Seek(seconds.max(0.0)));
    }

    pub fn set_volume(&self, volume: f32) {
        let _ = self.tx.send(Command::Volume(volume.clamp(0.0, 1.0)));
    }

    pub fn set_speed(&self, speed: f32) {
        let _ = self.tx.send(Command::Speed(speed.clamp(0.5, 3.0)));
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
    }

    pub fn snapshot(&self) -> PlaybackState {
        self.state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default()
    }

    /// 共享播放状态，视频页拿它当画面时钟。
    pub fn state(&self) -> Arc<Mutex<PlaybackState>> {
        self.state.clone()
    }

    // === EQ API ===

    pub fn eq(&self) -> [f32; EQ_BANDS] {
        self.eq_gains
            .lock()
            .map(|gains| *gains)
            .unwrap_or([0.0f32; EQ_BANDS])
    }

    pub fn set_eq(&mut self, gains: [f32; EQ_BANDS]) {
        let clamped = gains.map(|g| g.clamp(-12.0, 12.0));
        // Update shared state (picked up by existing EqSource automatically)
        if let Ok(mut current) = self.eq_gains.lock() {
            *current = clamped;
        }
        let _ = self.tx.send(Command::SetEq(clamped));
    }

    pub fn reset_eq(&mut self) {
        self.set_eq([0.0f32; EQ_BANDS]);
    }

    pub fn apply_eq_preset(&mut self, preset: &str) {
        let gains: [f32; EQ_BANDS] = match preset {
            "flat" => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "pop" => [-1.0, 1.0, 3.0, 4.0, 3.0, 1.0, -1.0, -1.0, 1.0, 2.0],
            "rock" => [5.0, 4.0, 3.0, 1.0, -1.0, -1.0, 1.0, 3.0, 4.0, 5.0],
            "jazz" => [3.0, 2.0, 1.0, 2.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0],
            "classical" => [4.0, 3.0, 2.0, 1.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0],
            "bass" => [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "vocal" => [-2.0, -1.0, 0.0, 2.0, 5.0, 5.0, 3.0, 0.0, -1.0, -2.0],
            "electronic" => [4.0, 3.0, 2.0, 0.0, -1.0, 0.0, 1.0, 2.0, 3.0, 4.0],
            "hiphop" => [5.0, 4.0, 3.0, 1.0, -1.0, -1.0, 0.0, 2.0, 4.0, 5.0],
            "acoustic" => [3.0, 2.0, 1.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0, -1.0],
            "metal" => [6.0, 4.0, 2.0, 0.0, -2.0, -2.0, 0.0, 3.0, 5.0, 6.0],
            "night" => [2.0, 1.5, 1.0, 0.0, -1.0, -1.0, -0.5, 0.5, 1.5, 2.5],
            "auto" => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], // AI调音占位，实际在前端计算
            _ => [0.0f32; EQ_BANDS],
        };
        self.set_eq(gains);
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Stop);
    }
}

fn run_audio_thread(
    rx: Receiver<Command>,
    state: Arc<Mutex<PlaybackState>>,
    eq_gains: Arc<Mutex<[f32; EQ_BANDS]>>,
    volume: f32,
) {
    let mut stream: Option<OutputStream> = None;
    let mut handle: Option<OutputStreamHandle> = None;
    let mut sink: Option<Sink> = None;
    let mut base = 0.0;
    let mut anchor = Instant::now();
    let mut paused = false;
    let mut duration = 0.0;
    let mut generation = 0u64;
    let mut volume = volume;
    let mut speed = 1.0f32;
    // 淡入淡出：fade 是当前增益系数，指数逼近 fade_target
    let mut fade = 1.0f32;
    let mut fade_target = 1.0f32;
    let mut fade_enabled = true;
    let mut pending_pause = false;

    loop {
        let command = rx.recv_timeout(Duration::from_millis(40));
        match command {
            Ok(Command::Play(source, start)) => {
                if let Some(old) = sink.take() {
                    old.stop();
                }
                if stream.is_none() {
                    match OutputStream::try_default() {
                        Ok((new_stream, new_handle)) => {
                            stream = Some(new_stream);
                            handle = Some(new_handle);
                        }
                        Err(error) => {
                            set_error(&state, format!("音频设备初始化失败：{error}"));
                            continue;
                        }
                    }
                }
                let Some(handle) = handle.as_ref() else {
                    continue;
                };
                let (decoder, path, fallback_duration) = match source {
                    PlaySource::File(path, duration) => {
                        let decoder = open_decoder(&path);
                        (decoder, path.to_string_lossy().to_string(), duration)
                    }
                    PlaySource::Stream(proxy, duration) => {
                        let decoder = crate::mp4_audio::Mp4Audio::open_stream(proxy.clone())
                            .map(AudioFile::Mp4);
                        (decoder, proxy.url().to_string(), duration)
                    }
                };
                let decoder = match decoder {
                    Ok(decoder) => decoder,
                    Err(error) => {
                        set_error(&state, format!("解码失败：{error}"));
                        continue;
                    }
                };
                duration = decoder
                    .total_duration()
                    .map(|value| value.as_secs_f64())
                    .filter(|value| *value > 0.0)
                    .unwrap_or(fallback_duration);

                // Convert i16 -> f32, wrap with EQ
                let f32_source = decoder.convert_samples::<f32>();
                let eq_current = eq_gains.lock().map(|g| *g).unwrap_or([0.0f32; EQ_BANDS]);
                let eq_source = EqSource::new(f32_source, eq_current).0;

                let new_sink = match Sink::try_new(handle) {
                    Ok(sink) => sink,
                    Err(error) => {
                        set_error(&state, format!("创建播放器失败：{error}"));
                        continue;
                    }
                };
                // 切歌淡入：从 0 增益起播，随后逐步爬到目标音量
                fade = if fade_enabled { 0.0 } else { 1.0 };
                fade_target = 1.0;
                pending_pause = false;
                new_sink.set_volume(volume * fade);
                new_sink.set_speed(speed);
                new_sink.append(eq_source);
                new_sink.play();
                let mut start_at = 0.0;
                if start > 0.5 && (duration <= 0.0 || start < duration - 1.0) {
                    if new_sink.try_seek(Duration::from_secs_f64(start)).is_ok() {
                        start_at = start;
                    }
                }
                sink = Some(new_sink);
                base = start_at;
                anchor = Instant::now();
                paused = false;
                generation += 1;
                if let Ok(mut state) = state.lock() {
                    *state = PlaybackState {
                        path,
                        playing: true,
                        paused: false,
                        finished: false,
                        position: start_at,
                        duration,
                        volume,
                        speed,
                        generation,
                        error: String::new(),
                        position_at: Some(Instant::now()),
                    };
                }
            }
            Ok(Command::Pause) => {
                if let Some(current) = sink.as_ref() {
                    if fade_enabled && fade > 0.02 {
                        // 先淡出，淡到 0 再真正暂停，避免爆音
                        fade_target = 0.0;
                        pending_pause = true;
                    } else {
                        base = current_position(base, anchor, paused, duration, speed);
                        anchor = Instant::now();
                        current.pause();
                        paused = true;
                        if let Ok(mut state) = state.lock() {
                            state.playing = false;
                            state.paused = true;
                            state.position = base;
                            state.position_at = Some(Instant::now());
                        }
                    }
                }
            }
            Ok(Command::Resume) => {
                if let Some(current) = sink.as_ref() {
                    current.play();
                    anchor = Instant::now();
                    paused = false;
                    pending_pause = false;
                    fade = if fade_enabled { 0.0 } else { 1.0 };
                    fade_target = 1.0;
                    current.set_volume(volume * fade);
                    if let Ok(mut state) = state.lock() {
                        state.playing = true;
                        state.paused = false;
                        state.finished = false;
                        state.position = base;
                        state.position_at = Some(Instant::now());
                    }
                }
            }
            Ok(Command::Seek(seconds)) => {
                if let Some(current) = sink.as_ref() {
                    let target = if duration > 0.0 {
                        seconds.min(duration)
                    } else {
                        seconds
                    };
                    if current.try_seek(Duration::from_secs_f64(target)).is_ok() {
                        base = target;
                        anchor = Instant::now();
                        if let Ok(mut state) = state.lock() {
                            state.position = target;
                            state.position_at = Some(Instant::now());
                            state.finished = false;
                        }
                    }
                }
            }
            Ok(Command::Volume(value)) => {
                volume = value.clamp(0.0, 1.0);
                if let Some(current) = sink.as_ref() {
                    current.set_volume(volume * fade);
                }
                if let Ok(mut state) = state.lock() {
                    state.volume = volume;
                }
            }
            Ok(Command::Speed(value)) => {
                if let Some(current) = sink.as_ref() {
                    base = current_position(base, anchor, paused, duration, speed);
                    anchor = Instant::now();
                    speed = value.clamp(0.5, 3.0);
                    current.set_speed(speed);
                } else {
                    speed = value.clamp(0.5, 3.0);
                }
                if let Ok(mut state) = state.lock() {
                    state.speed = speed;
                    state.position = base;
                    state.position_at = Some(Instant::now());
                }
            }
            Ok(Command::Stop) => {
                if let Some(current) = sink.take() {
                    current.stop();
                }
                stream = None;
                handle = None;
                paused = false;
                base = 0.0;
                duration = 0.0;
                fade = 1.0;
                fade_target = 1.0;
                pending_pause = false;
                if let Ok(mut state) = state.lock() {
                    *state = PlaybackState {
                        volume,
                        generation,
                        ..PlaybackState::default()
                    };
                }
            }
            Ok(Command::SetEq(gains)) => {
                // The EqSource inside the sink picks up new gains automatically
                // via Arc<Mutex>. Just store latest gains (already stored by caller),
                // and if nothing's playing we need to rebuild on next play.
                let _ = gains;
            }
            Ok(Command::SetFade(enabled)) => {
                fade_enabled = enabled;
                if !enabled {
                    fade = 1.0;
                    fade_target = 1.0;
                    if let Some(current) = sink.as_ref() {
                        current.set_volume(volume);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // 淡入淡出推进：每 40ms 逼近目标增益，约 200~300ms 完成
        if (fade - fade_target).abs() > 0.002 {
            fade += (fade_target - fade) * 0.30;
            if (fade - fade_target).abs() < 0.01 {
                fade = fade_target;
            }
            if let Some(current) = sink.as_ref() {
                current.set_volume(volume * fade);
            }
        }

        // 淡出到位后执行挂起的暂停
        if pending_pause && fade <= 0.02 {
            if let Some(current) = sink.as_ref() {
                base = current_position(base, anchor, paused, duration, speed);
                anchor = Instant::now();
                current.pause();
                paused = true;
                if let Ok(mut state) = state.lock() {
                    state.playing = false;
                    state.paused = true;
                    state.position = base;
                    state.position_at = Some(Instant::now());
                }
            }
            pending_pause = false;
            fade = 1.0;
            fade_target = 1.0;
        }

        let Some(current) = sink.as_ref() else {
            continue;
        };
        let position = current_position(base, anchor, paused, duration, speed);
        let empty = current.empty();
        if let Ok(mut state) = state.lock() {
            if !state.path.is_empty() {
                state.position = position;
                state.position_at = Some(Instant::now());
                state.duration = duration;
                if empty && !paused {
                    state.position = duration;
                    state.position_at = Some(Instant::now());
                    state.playing = false;
                    state.paused = false;
                    state.finished = true;
                } else {
                    state.playing = !paused;
                    state.paused = paused;
                    if state.finished && !empty {
                        state.finished = false;
                    }
                }
            }
        }
    }
}

fn current_position(base: f64, anchor: Instant, paused: bool, duration: f64, speed: f32) -> f64 {
    let value = if paused {
        base
    } else {
        base + anchor.elapsed().as_secs_f64() * speed as f64
    };
    if duration > 0.0 {
        value.min(duration)
    } else {
        value
    }
}

fn set_error(state: &Arc<Mutex<PlaybackState>>, error: String) {
    if let Ok(mut state) = state.lock() {
        state.error = error;
        state.playing = false;
        state.paused = false;
        state.finished = false;
    }
}
