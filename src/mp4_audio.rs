//! 用 symphonia 直接解码 mp4 / m4a 音轨。
//!
//! rodio 0.20 解码 mp4 时会把数据源包成内部的 `ReadSeekSource`，其 `byte_len()`
//! 返回 `None`，symphonia 的 isomp4 读取器定位 moov 失败后，rodio 会走到
//! `unreachable!()` 直接 panic。B 站和汽水下载的都是 mp4 容器，所以这里自己搭
//! `MediaSourceStream`（本地文件和远程 Range 源都能给出长度），解出来的样本仍按
//! `rodio::Source` 输出，播放链路其它部分不用改。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rodio::Source;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_NULL};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::net::StreamingProxy;

/// 带长度的文件源：`byte_len` 有值，isomp4 才能正常定位 moov。
struct FileSource {
    file: File,
    len: u64,
}

impl Read for FileSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

impl Seek for FileSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(pos)
    }
}

impl MediaSource for FileSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

struct HttpRangeSource {
    proxy: Arc<StreamingProxy>,
    agent: ureq::Agent,
    len: u64,
    position: u64,
    reader: Mutex<Option<Box<dyn Read + Send>>>,
}

impl HttpRangeSource {
    fn open(proxy: Arc<StreamingProxy>) -> Result<Self, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(20))
            .timeout_read(Duration::from_secs(60))
            .build();
        let url = proxy.url();
        let len = agent
            .head(url)
            .call()
            .ok()
            .and_then(|response| response.header("Content-Length")?.parse::<u64>().ok())
            .or_else(|| {
                let response = agent.get(url).set("Range", "bytes=0-0").call().ok()?;
                response
                    .header("Content-Range")
                    .and_then(|value| value.rsplit('/').next())
                    .and_then(|value| value.parse::<u64>().ok())
                    .or_else(|| response.header("Content-Length")?.parse::<u64>().ok())
            })
            .filter(|len| *len > 0)
            .ok_or_else(|| "无法读取视频流长度".to_string())?;
        Ok(Self {
            proxy,
            agent,
            len,
            position: 0,
            reader: Mutex::new(None),
        })
    }

    fn open_range(&self) -> std::io::Result<Box<dyn Read + Send>> {
        let range = format!("bytes={}-", self.position);
        let response = self
            .agent
            .get(self.proxy.url())
            .set("Range", &range)
            .call()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error.to_string()))?;
        if response.status() != 206 && self.position != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "视频流服务器不支持定位读取",
            ));
        }
        Ok(response.into_reader())
    }
}

impl Read for HttpRangeSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.position >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let reader_missing = self
            .reader
            .lock()
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::Other, "range reader lock poisoned")
            })?
            .is_none();
        if reader_missing {
            let reader = self.open_range()?;
            *self.reader.lock().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::Other, "range reader lock poisoned")
            })? = Some(reader);
        }
        let limit = buf.len().min((self.len - self.position) as usize);
        let mut reader = self.reader.lock().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::Other, "range reader lock poisoned")
        })?;
        let reader = reader.as_mut().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                "range reader was not initialized",
            )
        })?;
        let read = reader.read(&mut buf[..limit])?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for HttpRangeSource {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let target = match position {
            SeekFrom::Start(value) => value as i128,
            SeekFrom::Current(value) => self.position as i128 + value as i128,
            SeekFrom::End(value) => self.len as i128 + value as i128,
        };
        if target < 0 || target > self.len as i128 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "视频流定位超出范围",
            ));
        }
        self.position = target as u64;
        *self.reader.lock().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::Other, "range reader lock poisoned")
        })? = None;
        Ok(self.position)
    }
}

impl MediaSource for HttpRangeSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

pub struct Mp4Audio {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    channels: u16,
    sample_rate: u32,
    total_duration: Option<Duration>,
    sample_buffer: Option<SampleBuffer<i16>>,
    sample_index: usize,
}

impl Mp4Audio {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|error| format!("打开音频失败：{error}"))?;
        let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Self::open_source(Box::new(FileSource { file, len }))
    }

    pub fn open_stream(proxy: Arc<StreamingProxy>) -> Result<Self, String> {
        let source = HttpRangeSource::open(proxy)?;
        Self::open_source(Box::new(source))
    }

    fn open_source(source: Box<dyn MediaSource>) -> Result<Self, String> {
        let stream = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        hint.with_extension("m4a");

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                stream,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|error| format!("无法识别音频容器：{error}"))?;
        let track = find_audio_track(probed.format.tracks())
            .ok_or_else(|| "MP4 容器里没有可解码的音频轨道".to_string())?;
        let track_id = track.id;
        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|error| format!("不支持的音频编码：{error}"))?;
        let total_duration = track
            .codec_params
            .time_base
            .zip(track.codec_params.n_frames)
            .map(|(base, frames)| {
                let time = base.calc_time(frames);
                Duration::from_secs_f64(time.seconds as f64 + time.frac)
            });
        let channels = track
            .codec_params
            .channels
            .map(|value| value.count() as u16)
            .unwrap_or(2);
        let sample_rate = track.codec_params.sample_rate.unwrap_or(44100);

        let mut audio = Self {
            format: probed.format,
            decoder,
            track_id,
            channels,
            sample_rate,
            total_duration,
            sample_buffer: None,
            sample_index: 0,
        };
        // 先解一帧：真实声道数与采样率以解码结果为准
        let _ = audio.fill();
        Ok(audio)
    }

    /// 解一个包到可复用的样本缓冲区；读到结尾返回 false。
    fn fill(&mut self) -> Result<bool, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(_)) => return Ok(false),
                Err(error) => return Err(format!("读取音频包失败：{error}")),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    if self.sample_buffer.is_none() {
                        let spec = *decoded.spec();
                        self.channels = spec.channels.count() as u16;
                        self.sample_rate = spec.rate;
                        self.sample_buffer =
                            Some(SampleBuffer::<i16>::new(decoded.capacity() as u64, spec));
                    }
                    if let Some(buffer) = self.sample_buffer.as_mut() {
                        buffer.copy_interleaved_ref(decoded);
                        self.sample_index = 0;
                        if !buffer.samples().is_empty() {
                            return Ok(true);
                        }
                    }
                }
                // 单个坏包跳过，交给下一包
                Err(Error::DecodeError(_)) => continue,
                Err(error) => return Err(format!("解码音频失败：{error}")),
            }
        }
    }
}

fn find_audio_track(tracks: &[Track]) -> Option<&Track> {
    tracks.iter().find(|track| {
        let params = &track.codec_params;
        params.codec != CODEC_TYPE_NULL
            && (params.channels.is_some()
                || params.sample_rate.is_some()
                || params.codec == CODEC_TYPE_AAC)
    })
}

impl Iterator for Mp4Audio {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        loop {
            if let Some(buffer) = self.sample_buffer.as_ref() {
                if let Some(sample) = buffer.samples().get(self.sample_index).copied() {
                    self.sample_index += 1;
                    return Some(sample);
                }
            }
            match self.fill() {
                Ok(true) => {}
                Ok(false) | Err(_) => return None,
            }
        }
    }
}

impl Source for Mp4Audio {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    /// 定位到指定时间。视频页的进度条、±10s 和键盘跳转都靠它。
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let seek_to = SeekTo::Time {
            time: pos.into(),
            track_id: Some(self.track_id),
        };
        self.format.seek(SeekMode::Accurate, seek_to).map_err(|_| {
            rodio::source::SeekError::NotSupported {
                underlying_source: std::any::type_name::<Self>(),
            }
        })?;
        self.decoder.reset();
        self.sample_index = self
            .sample_buffer
            .as_ref()
            .map_or(0, |buffer| buffer.samples().len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;
    use symphonia::core::codecs::{decl_codec_type, CodecParameters, CODEC_TYPE_AAC};

    #[test]
    fn selects_audio_track_in_video_container() {
        let mut video_params = CodecParameters::new();
        video_params.codec = decl_codec_type(b"h264");
        let video = Track::new(1, video_params);

        let mut audio_params = CodecParameters::new();
        audio_params.codec = CODEC_TYPE_AAC;
        audio_params.sample_rate = Some(44_100);
        let audio = Track::new(2, audio_params);

        assert_eq!(
            find_audio_track(&[video, audio]).map(|track| track.id),
            Some(2)
        );
    }

    #[test]
    fn http_audio_source_reads_and_seeks_by_range() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_url = format!("http://{}/audio.mp4", upstream.local_addr().unwrap());
        let server = thread::spawn(move || {
            // 落盘下载器会整段拉一次，HttpRangeSource 的 Range 全由本地文件应答；
            // 多留几个连接额度，避免并发时把假上游卡住。
            for _ in 0..6 {
                let (mut stream, _) = upstream.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut range = None;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("range") {
                            range = Some(value.trim().to_string());
                        }
                    }
                }
                drop(reader);
                if request_line.starts_with("HEAD ") {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                    continue;
                }

                let (start, body) = if range.as_deref() == Some("bytes=2-") {
                    (2, &b"cdef"[..])
                } else {
                    (0, &b"abcdef"[..])
                };
                let end = start + body.len() as u64 - 1;
                let headers = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/6\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(headers.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });

        let proxy = Arc::new(
            StreamingProxy::start(vec![upstream_url], "test-agent", &[]).unwrap(),
        );
        let mut source = HttpRangeSource::open(proxy).unwrap();
        let mut first = [0; 3];
        source.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"abc");
        source.seek(SeekFrom::Start(2)).unwrap();
        let mut after_seek = [0; 4];
        source.read_exact(&mut after_seek).unwrap();
        assert_eq!(&after_seek, b"cdef");
        // 假上游的 accept 循环是阻塞的，直接放它自己结束，别把测试卡住
        drop(server);
    }
}
