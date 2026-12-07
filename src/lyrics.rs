#[derive(Clone, Debug, Default, PartialEq)]
pub struct WordSpan {
    /// 起始时间（秒）
    pub time: f64,
    /// 结束时间（秒）。YRC 中没有显式结束时间，解析时用相邻字起始时间或下一行作为兜底。
    pub end_time: f64,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct LyricLine {
    pub time: f64,
    pub text: String,
    /// 括号里的翻译/音译，主行下方的副行。空字符串表示无副行。
    pub sub: String,
    /// 逐字时间戳。空表示行级歌词（无逐字数据）。
    pub words: Vec<WordSpan>,
}

#[derive(Clone, Debug, Default)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    pub synced: bool,
}

#[derive(Clone, Debug, Default)]
pub struct LyricsBundle {
    /// 合并后的行级歌词（含主+副翻译）
    pub lyric: Lyrics,
    /// 全局逐字列表（按时间排序），供活跃行内高亮
    pub words: Vec<WordSpan>,
    /// 是否来源于 YRC/逐字格式
    pub ttml: bool,
}

impl Lyrics {
    /// 兼容旧调用路径 —— 纯 LRC 解析。
    pub fn parse(raw: &str) -> Self {
        Self::parse_lrc(raw)
    }

    /// 标准 LRC 解析（时间标签 + offset）。原 `parse` 逻辑。
    pub fn parse_lrc(raw: &str) -> Self {
        let mut lines = Vec::new();
        let mut plain = Vec::new();
        let mut has_time = false;
        let mut offset = 0.0;
        for raw_line in raw.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let mut times = Vec::new();
            let mut rest = line;
            while rest.starts_with('[') {
                let Some(end) = rest.find(']') else {
                    break;
                };
                let tag = &rest[1..end];
                if let Some(value) = tag.strip_prefix("offset:") {
                    offset = value.trim().parse::<f64>().unwrap_or(0.0) / 1000.0;
                } else if let Some(time) = parse_time_tag(tag) {
                    times.push(time);
                }
                rest = &rest[end + 1..];
            }
            let text = rest.trim();
            if text.is_empty() {
                continue;
            }
            if times.is_empty() {
                plain.push(text.to_string());
                continue;
            }
            has_time = true;
            let (main, sub) = split_parens(text);
            for time in times {
                lines.push(LyricLine {
                    time: (time + offset).max(0.0),
                    text: main.clone(),
                    sub: sub.clone(),
                    words: Vec::new(),
                });
            }
        }
        if !has_time {
            let lines = plain
                .into_iter()
                .map(|text| {
                    let (main, sub) = split_parens(&text);
                    LyricLine { time: 0.0, text: main, sub, words: Vec::new() }
                })
                .collect();
            return Self { lines, synced: false };
        }
        lines.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        lines.dedup_by(|a, b| (a.time - b.time).abs() < 0.01 && a.text == b.text && a.sub == b.sub);
        Self { lines, synced: true }
    }

    /// 解析 YRC 逐字歌词（网易云逐字格式）。
    ///
    /// YRC 格式示例：
    /// ```text
    /// [yrc]
    /// [00:00.00]第一条歌词
    /// [00:05.00]第二{00:05.50|0}字{00:06.00|0}条
    /// ```
    /// 大括号里的 `时间|类型` 是每个字的毫秒级时间戳。
    pub fn parse_yrc(raw: &str) -> LyricsBundle {
        let mut lines: Vec<LyricLine> = Vec::new();
        let mut global_words: Vec<WordSpan> = Vec::new();

        for raw_line in raw.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            // 跳过 [yrc] / [ttml] 等元信息标签
            if line.starts_with('[') {
                let Some(end) = line.find(']') else { continue; };
                let tag = &line[1..end];
                // 只有看起来像时间标签的才处理（包含 : 和数字）
                let is_time_tag = tag.contains(':') && tag.chars().any(|c| c.is_ascii_digit());
                if !is_time_tag {
                    continue;
                }
                let Some(time) = parse_time_tag(tag) else { continue; };
                let rest = line[end + 1..].trim();
                if rest.is_empty() {
                    continue;
                }

                // 先剥离 YRC 字级时间戳 {时间|0}，拿到纯文字
                let plain_text = strip_yrc_tags(&rest);
                // 再从原始 rest 提取逐字时间
                let words = extract_yrc_words(&rest, time);
                // 纯文字里再分主行/副行（处理翻译括号）
                let (text, sub) = split_parens(&plain_text);
                let mut words = words;
                if let Some(last_word) = words.last_mut() {
                    // 最后一个字的结束时间暂用行尾 +500ms 兜底，后面会根据下一行补齐
                    if last_word.end_time <= last_word.time {
                        last_word.end_time = last_word.time + 0.5;
                    }
                }
                global_words.extend(words.iter().cloned());
                lines.push(LyricLine {
                    time,
                    text,
                    sub,
                    words,
                });
            }
        }

        // 向后补 end_time：让每个字的 end_time 指向下一字/下一行的起始
        for i in 0..lines.len() {
            if lines[i].words.is_empty() {
                continue;
            }
            let this_line_end = if i + 1 < lines.len() {
                lines[i + 1].time
            } else {
                f64::INFINITY
            };
            let words = lines[i].words.clone();
            let n = words.len();
            for j in 0..n {
                let next_time = if j + 1 < n {
                    words[j + 1].time
                } else {
                    this_line_end
                };
                let end = next_time.min(this_line_end);
                if end > words[j].time {
                    lines[i].words[j].end_time = end;
                }
            }
            if let Some(last) = lines[i].words.last_mut() {
                if last.end_time <= last.time {
                    last.end_time = this_line_end;
                }
            }
        }

        global_words.clear();
        for line in &lines {
            global_words.extend(line.words.iter().cloned());
        }
        global_words.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let synced = !lines.is_empty();
        LyricsBundle {
            lyric: Lyrics { lines, synced },
            words: global_words,
            ttml: true,
        }
    }

    /// 完整的网易云歌词 JSON 响应解析。
    ///
    /// 优先级：yrc → lrc → 纯文本。翻译副行在有 lrc 时合并进 sub。
    pub fn parse_netease_response(json: &str) -> LyricsBundle {
        let data: serde_json::Value = match serde_json::from_str(json) {
            Ok(v) => v,
            Err(_) => return LyricsBundle::default(),
        };

        let yrc_raw = data
            .get("yrc")
            .and_then(|v| {
                v.get("lyric")
                    .and_then(|s| s.as_str())
                    .or_else(|| v.as_str())
            })
            .map(|s| s.to_string());

        let lrc_raw = data
            .get("lrc")
            .and_then(|v| {
                v.get("lyric")
                    .and_then(|s| s.as_str())
                    .or_else(|| v.as_str())
            })
            .map(|s| s.to_string())
            .unwrap_or_default();

        let tlyric_raw = data
            .get("tlyric")
            .and_then(|v| {
                v.get("lyric")
                    .and_then(|s| s.as_str())
                    .or_else(|| v.as_str())
            })
            .map(|s| s.to_string())
            .unwrap_or_default();

        // 1) 优先用 YRC
        if let Some(yrc) = yrc_raw {
            if !yrc.trim().is_empty() {
                let mut bundle = Self::parse_yrc(&yrc);
                // 翻译副行合并进 sub
                if !tlyric_raw.is_empty() {
                    bundle.lyric = merge_tlyric(bundle.lyric, &tlyric_raw);
                }
                if let Some(romalrc) = data.get("romalrc") {
                    let romalrc = romalrc
                        .get("lyric")
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    if !romalrc.is_empty() {
                        bundle.lyric = merge_tlyric(bundle.lyric, romalrc);
                    }
                }
                return bundle;
            }
        }

        // 2) 回退 LRC + 翻译合并
        let merged = if tlyric_raw.is_empty() {
            lrc_raw
        } else {
            let translations: std::collections::HashMap<&str, &str> = tlyric_raw
                .lines()
                .filter_map(|line| {
                    let pos = line.find(']')?;
                    Some((&line[..=pos], line[pos + 1..].trim()))
                })
                .collect();
            let mut out = String::new();
            for line in lrc_raw.lines() {
                out.push_str(line);
                let trimmed = line.trim();
                if let Some(pos) = trimmed.find(']') {
                    let key = &trimmed[..=pos];
                    if let Some(trans) = translations.get(key) {
                        let trans = trans.trim();
                        if !trans.is_empty() && trans != "//" {
                            out.push_str(" (");
                            out.push_str(trans);
                            out.push(')');
                        }
                    }
                }
                out.push('\n');
            }
            out
        };
        let lyric = Self::parse_lrc(&merged);
        LyricsBundle {
            lyric,
            words: Vec::new(),
            ttml: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn index_at(&self, seconds: f64) -> Option<usize> {
        if self.lines.is_empty() || !self.synced {
            return None;
        }
        let index = self
            .lines
            .partition_point(|line| line.time <= seconds + 0.02);
        index.checked_sub(1)
    }
}

/// 从网易云 tlyric LRC 合并翻译到已有歌词的 sub 字段。
/// 支持多次叠加（tlyric + romalrc）。
fn merge_tlyric(mut lyric: Lyrics, tlyric_raw: &str) -> Lyrics {
    let translations: std::collections::HashMap<String, String> = tlyric_raw
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let pos = line.find(']')?;
            let key = line[..=pos].to_string();
            let value = line[pos + 1..].trim().to_string();
            if value.is_empty() || value == "//" {
                return None;
            }
            Some((key, value))
        })
        .collect();
    if translations.is_empty() {
        return lyric;
    }
    for line in &mut lyric.lines {
        // 根据行时间戳匹配翻译标签
        let tag = format!("[{:02.0}:{:05.2}]", line.time as i64 / 60, line.time % 60.0);
        if let Some(trans) = translations.get(&tag) {
            if line.sub.is_empty() {
                line.sub = trans.clone();
            } else {
                line.sub = format!("{} {}", line.sub, trans);
            }
        }
    }
    lyric
}

/// 从一行 YRC 文本里剥离所有 `{时间|类型}` 标签，只保留纯文字。
fn strip_yrc_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            // 跳过 { ... } 直到找到 } 或耗尽
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// 从一行 YRC 主歌词里提取每个字的时间戳。
/// 输入是去掉行级时间标签（比如 [00:05.00]）之后的文本。
///
/// 网易云 YRC 语义：`字{时间|类型}` 里的 `{时间}` 是**前面那个字**的时间戳。
/// 没有 `{}` 标签的行直接返回空 words。
fn extract_yrc_words(text: &str, default_start: f64) -> Vec<WordSpan> {
    if !text.contains('{') {
        return Vec::new();
    }

    // 第一步：收集 token（字 or 时间戳）
    #[derive(Clone, Debug)]
    enum Token {
        Char(char),
        Time(f64),
    }
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            let mut inner = String::new();
            let mut found_close = false;
            while let Some(&next) = chars.peek() {
                chars.next();
                if next == '}' {
                    found_close = true;
                    break;
                }
                inner.push(next);
            }
            if found_close {
                if let Some(ms_str) = inner.split('|').next() {
                    if let Some(secs) = parse_yrc_time(ms_str) {
                        tokens.push(Token::Time(secs));
                        continue;
                    }
                }
                // 解析失败，忽略
            } else {
                tokens.push(Token::Char('{'));
            }
        } else {
            tokens.push(Token::Char(ch));
        }
    }

    // 第二步：Time token 赋值给**上一个 Char**（前面那个字）的时间戳
    let mut words: Vec<WordSpan> = Vec::new();
    let mut default_time = default_start;
    for tok in tokens {
        match tok {
            Token::Char(c) => {
                words.push(WordSpan {
                    text: c.to_string(),
                    time: default_time,
                    end_time: default_time,
                });
            }
            Token::Time(t) => {
                // 前面那个字的时间戳 = t
                if let Some(last) = words.last_mut() {
                    last.time = t;
                }
                // 同时 default_time 更新，后面没显式时间的字用这个
                default_time = t;
            }
        }
    }

    // 补齐 end_time：每个字的 end_time 指向下一字的 time
    for i in 0..words.len().saturating_sub(1) {
        words[i].end_time = words[i + 1].time;
    }
    // 最后一个字的 end_time 在 parse_yrc 里补

    words
}

/// YRC 字级时间：可能是 `mm:ss.sss`，也可能是纯毫秒数。
fn parse_yrc_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if let (Some(m), Some(rest)) = (s.find(':'), s.rfind('.')) {
        // 形如 00:05.500
        if m < rest {
            let minutes = s[..m].trim().parse::<f64>().ok()?;
            let seconds = s[m + 1..].trim().parse::<f64>().ok()?;
            return Some(minutes * 60.0 + seconds);
        }
    }
    // 纯毫秒
    let ms: f64 = s.parse().ok()?;
    Some(ms / 1000.0)
}

/// 拆分一行歌词里的括号内容。
/// 中英文括号都算：`()`、`（）`、`[]`、`【】`、`《》`。
/// 所有括号内的文本合并成副行，主行只保留括号外的文字。
/// 如果整行都在括号里，副行就地转正，避免主行空白。
pub fn split_parens(text: &str) -> (String, String) {
    let s = text.trim();
    if s.is_empty() {
        return (String::new(), String::new());
    }

    let open_chars: &[char] = &['(', '（', '[', '【', '《'];
    let close_chars: &[char] = &[')', '）', ']', '】', '》'];

    let mut has_paren = false;
    let mut depth = 0usize;
    let mut main = String::new();
    let mut sub = String::new();

    for ch in s.chars() {
        if open_chars.contains(&ch) {
            has_paren = true;
            if depth == 0 && !sub.is_empty() && !sub.ends_with(' ') {
                sub.push(' ');
            }
            depth += 1;
            continue;
        }
        if close_chars.contains(&ch) {
            if depth > 0 {
                depth -= 1;
                continue;
            }
            // 未配对的右括号按普通字符保留
        }
        if depth > 0 {
            sub.push(ch);
        } else {
            main.push(ch);
        }
    }

    if !has_paren {
        return (s.to_string(), String::new());
    }

    let main = collapse_spaces(&main);
    let sub = collapse_spaces(&sub);

    // 整行都在括号里时，副行就地转正
    if main.is_empty() && !sub.is_empty() {
        return (sub, String::new());
    }
    (main, sub)
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true; // trim leading
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

fn parse_time_tag(tag: &str) -> Option<f64> {
    let (minutes, rest) = tag.split_once(':')?;
    let minutes = minutes.trim().parse::<f64>().ok()?;
    let seconds = rest.trim().replace(',', ".");
    let seconds = seconds.parse::<f64>().ok()?;
    Some(minutes * 60.0 + seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_basic() {
        assert_eq!(split_parens("月光洒在脸上（Moonlight on face）"), ("月光洒在脸上".to_string(), "Moonlight on face".to_string()));
    }

    #[test]
    fn split_multiple_parens() {
        let (main, sub) = split_parens("我（me）爱（love）你（you）");
        assert_eq!(main, "我爱你");
        assert_eq!(sub, "me love you");
    }

    #[test]
    fn split_no_parens() {
        assert_eq!(split_parens("纯中文歌词"), ("纯中文歌词".to_string(), String::new()));
    }

    #[test]
    fn split_all_in_parens() {
        assert_eq!(split_parens("（整行都是翻译）"), ("整行都是翻译".to_string(), String::new()));
    }

    #[test]
    fn split_other_brackets() {
        let (main, sub) = split_parens("命运【Fate】的齿轮《gear》");
        assert_eq!(main, "命运的齿轮");
        assert_eq!(sub, "Fate gear");
    }

    #[test]
    fn split_nested_parens() {
        // 嵌套括号：深度 > 0 都算副行
        let (main, sub) = split_parens("主歌（翻译（嵌套）继续）");
        assert_eq!(main, "主歌");
        assert_eq!(sub, "翻译嵌套继续");
    }

    #[test]
    fn split_empty() {
        assert_eq!(split_parens(""), (String::new(), String::new()));
    }

    #[test]
    fn split_music_tag() {
        let (main, sub) = split_parens("Hello（你好）");
        assert_eq!(main, "Hello");
        assert_eq!(sub, "你好");
    }

    // ===== LRC =====

    #[test]
    fn lrc_simple() {
        let raw = "[00:05.00]第一行\n[00:10.50]第二行";
        let l = Lyrics::parse_lrc(raw);
        assert!(l.synced);
        assert_eq!(l.lines.len(), 2);
        assert!((l.lines[0].time - 5.0).abs() < 0.01);
        assert!((l.lines[1].time - 10.5).abs() < 0.01);
        assert_eq!(l.lines[0].text, "第一行");
        assert!(l.lines[0].words.is_empty());
    }

    #[test]
    fn lrc_offset() {
        let raw = "[offset:+500]\n[00:00.00]A";
        let l = Lyrics::parse_lrc(raw);
        assert!((l.lines[0].time - 0.5).abs() < 0.01);
    }

    // ===== YRC =====

    #[test]
    fn yrc_simple_line_no_per_word() {
        let raw = "[yrc]\n[00:00.00]第一条歌词";
        let bundle = Lyrics::parse_yrc(raw);
        assert!(bundle.ttml);
        assert_eq!(bundle.lyric.lines.len(), 1);
        assert_eq!(bundle.lyric.lines[0].text, "第一条歌词");
        // 没有字级时间戳，words 应该为空
        assert!(bundle.lyric.lines[0].words.is_empty());
    }

    #[test]
    fn yrc_per_word() {
        let raw = r#"[yrc]
[00:05.00]第二{00:05.50|0}字{00:06.00|0}条"#;
        let bundle = Lyrics::parse_yrc(raw);
        assert!(bundle.ttml);
        assert_eq!(bundle.lyric.lines.len(), 1);
        assert_eq!(bundle.lyric.lines[0].text, "第二字条");
        let words = &bundle.lyric.lines[0].words;
        // 应该有 4 个字："第" "二" "字" "条"
        assert_eq!(words.len(), 4);
        assert_eq!(words[0].text, "第");
        assert_eq!(words[1].text, "二");
        assert_eq!(words[2].text, "字");
        assert_eq!(words[3].text, "条");
        // 检查时间
        assert!((words[0].time - 5.0).abs() < 0.01); // 默认行级时间
        assert!((words[1].time - 5.5).abs() < 0.01); // 显式 {00:05.50|0}
        assert!((words[2].time - 6.0).abs() < 0.01); // 显式 {00:06.00|0}
        // global_words 应该等于所有行的 words 之和
        assert_eq!(bundle.words.len(), 4);
    }

    #[test]
    fn yrc_multiline() {
        let raw = r#"[yrc]
[00:00.00]第一{00:00.50|0}条
[00:02.00]第二{00:02.50|0}条"#;
        let bundle = Lyrics::parse_yrc(raw);
        assert_eq!(bundle.lyric.lines.len(), 2);
        // global_words 应该合并
        assert_eq!(bundle.words.len(), 4);
        // 最后一个字的 end_time 应该被下一行 time 补齐
        let last_of_first = &bundle.lyric.lines[0].words[1]; // "条"
        assert!((last_of_first.end_time - 2.0).abs() < 0.01);
    }

    #[test]
    fn yrc_ignore_headers() {
        let raw = "[yrc]\n[ar:测试]\n[00:00.00]A";
        let bundle = Lyrics::parse_yrc(raw);
        assert_eq!(bundle.lyric.lines.len(), 1);
        assert_eq!(bundle.lyric.lines[0].text, "A");
    }

    // ===== parse_netease_response =====

    #[test]
    fn netease_pure_lrc() {
        let json = r#"{
            "lrc": {"version": 0, "lyric": "[00:00.00]A\n[00:05.00]B"},
            "tlyric": {"version": 0, "lyric": "[00:00.00]翻译A\n[00:05.00]翻译B"},
            "yrc": null
        }"#;
        let bundle = Lyrics::parse_netease_response(json);
        assert!(!bundle.ttml);
        assert_eq!(bundle.lyric.lines.len(), 2);
        assert_eq!(bundle.lyric.lines[0].sub, "翻译A");
    }

    #[test]
    fn netease_with_yrc() {
        let json = r#"{
            "lrc": {"version": 0, "lyric": ""},
            "tlyric": {"version": 0, "lyric": "[00:00.00]翻译A"},
            "yrc": {"version": 0, "lyric": "[yrc]\n[00:00.00]A{00:00.50|0}B"}
        }"#;
        let bundle = Lyrics::parse_netease_response(json);
        assert!(bundle.ttml);
        assert_eq!(bundle.lyric.lines.len(), 1);
        assert_eq!(bundle.lyric.lines[0].text, "AB");
        assert_eq!(bundle.lyric.lines[0].sub, "翻译A");
        assert_eq!(bundle.words.len(), 2);
    }

    #[test]
    fn netease_invalid_json() {
        let bundle = Lyrics::parse_netease_response("not-json");
        assert!(bundle.lyric.is_empty());
    }

    #[test]
    fn netease_empty() {
        let bundle = Lyrics::parse_netease_response("{}");
        assert!(bundle.lyric.is_empty());
    }
}
