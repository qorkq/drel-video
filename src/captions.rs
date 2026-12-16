//! Convert a UTF-8 SRT track into bounded, non-overlapping libass events.
//! All ASS syntax, including the line breaks, is generated here.
use std::fmt::Write;

#[derive(Debug)]
struct Cue {
    // ASS timestamps have centisecond precision.
    start: u32,
    end: u32,
    text: String,
}

fn time(input: &str) -> Option<u32> {
    let (hms, fraction) = input.split_once([',', '.'])?;
    let mut fields = hms.rsplit(':');
    let seconds: u32 = fields.next()?.parse().ok()?;
    let minutes: u32 = fields.next()?.parse().ok()?;
    let hours: u32 = fields.next().unwrap_or("0").parse().ok()?;
    if fields.next().is_some()
        || hours > 9
        || minutes >= 60
        || seconds >= 60
        || !(1..=3).contains(&fraction.len())
        || !fraction.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let ms = fraction.parse::<u32>().ok()? * 10u32.pow(3 - fraction.len() as u32);
    let result = (hours * 3600 + minutes * 60 + seconds) * 100 + (ms + 5) / 10;
    (result < 3_600_000).then_some(result)
}

fn timing(line: &str) -> Option<(u32, u32)> {
    let (a, b) = line.split_once("-->")?;
    let (start, end) = (time(a.trim())?, time(b.split_whitespace().next()?)?);
    (end > start).then_some((start, end))
}

fn stamp(t: u32) -> String {
    format!(
        "{}:{:02}:{:02}.{:02}",
        t / 360_000,
        t / 6000 % 60,
        t / 100 % 60,
        t % 100
    )
}

fn entity(s: &str) -> Option<char> {
    Some(match s {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "lrm" | "rlm" => ' ',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "laquo" => '«',
        "raquo" => '»',
        _ => {
            let code = s.strip_prefix('#')?;
            let n = if let Some(hex) = code.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                code.parse().ok()?
            };
            char::from_u32(n)?
        }
    })
}

// Limit each lookahead even on malformed text containing many '<' and '&'.
fn bounded_prefix(s: &str, max: usize) -> &str {
    let mut n = max.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

fn plain(mut src: &str) -> String {
    let mut out = String::new();
    while let Some(mut c) = src.chars().next() {
        src = &src[c.len_utf8()..];
        if c == '<'
            && let Some((tag, _)) = bounded_prefix(src, 256).split_once('>')
        {
            let name = tag
                .trim_start_matches('/')
                .split([' ', '.', '/'])
                .next()
                .unwrap_or("");
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "font" | "i" | "b" | "u" | "s" | "c" | "v" | "lang" | "ruby" | "rt" | "br" | "span"
            ) || time(tag).is_some()
            {
                src = &src[tag.len() + 1..];
                if name.eq_ignore_ascii_case("br") {
                    out.push(' ');
                }
                continue;
            }
        }
        if c == '{'
            && src.starts_with('\\')
            && let Some((style, _)) = bounded_prefix(src, 128).split_once('}')
        {
            src = &src[style.len() + 1..];
            continue;
        }
        if c == '&'
            && let Some((name, _)) = bounded_prefix(src, 16).split_once(';')
            && let Some(ch) = entity(name)
        {
            c = ch;
            src = &src[name.len() + 1..];
        }
        // Filter *after* decoding: encoded braces, line breaks and backslashes
        // are otherwise able to inject override tags, drawings or ASS events.
        out.push(match c {
            '{' => '(',
            '}' => ')',
            '\\' => '∖',
            '\u{feff}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => continue,
            ch if ch.is_control() || ch.is_whitespace() => ' ',
            _ => c,
        });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse(input: &str) -> Result<Vec<Cue>, &'static str> {
    if input.len() > 8 * 1024 * 1024 {
        return Err("Слишком большой файл субтитров");
    }
    let mut result = Vec::new();
    let mut lines = input
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .peekable();
    while let Some(mut line) = lines.next() {
        if line.is_empty() {
            continue;
        }
        if line.bytes().all(|c| c.is_ascii_digit()) {
            line = lines.next().unwrap_or("");
        }
        let Some((start, end)) = timing(line) else {
            continue;
        };
        let mut raw = String::new();
        while let Some(&next) = lines.peek() {
            if next.is_empty() || timing(next).is_some() {
                break;
            }
            if raw.len() + next.len() > 32_768 {
                return Err("Слишком длинная реплика");
            }
            raw.push_str(next);
            raw.push(' ');
            lines.next();
        }
        let text = plain(&raw);
        if !text.is_empty() {
            if result.len() >= 40_000 {
                return Err("Слишком много реплик в субтитрах");
            }
            result.push(Cue { start, end, text });
        }
    }
    if result.is_empty() {
        return Err("Нет читаемых субтитров");
    }
    result.sort_by_key(|cue| (cue.start, cue.end));
    Ok(result)
}

// YouTube auto-captions often repeat the previous line above the next one,
// separated by a one-frame duplicate. Compare against the original full cue.
fn clean(cues: Vec<Cue>) -> Vec<Cue> {
    let mut out: Vec<Cue> = Vec::new();
    let mut previous = String::new();
    for cue in cues {
        let mut text = cue.text.as_str();
        if let Some(last) = out.last_mut() {
            if cue.start <= last.end + 20 {
                if text == previous || text == last.text {
                    last.end = last.end.max(cue.end);
                    continue;
                }
                let before: Vec<_> = previous.split_whitespace().rev().take(64).collect();
                let after: Vec<_> = text.split_whitespace().take(64).collect();
                // One repeated word by itself can be intentional.
                for n in (2..=before.len().min(after.len())).rev() {
                    if before[..n].iter().rev().eq(after[..n].iter()) {
                        let offset = after[..n].iter().map(|w| w.len()).sum::<usize>() + n - 1;
                        text = text[offset..].trim_start();
                        break;
                    }
                }
                if text.is_empty() {
                    last.end = last.end.max(cue.end);
                    continue;
                }
            }
            if cue.start <= last.start + 4 {
                if cue.text.starts_with(&previous) {
                    last.text = cue.text.clone();
                } else {
                    last.text.push(' ');
                    last.text.push_str(text);
                }
                last.end = last.end.max(cue.end);
                previous = cue.text;
                continue;
            }
            if last.end > cue.start || cue.start - last.end <= 8 {
                last.end = cue.start;
            }
        }
        out.push(Cue {
            start: cue.start,
            end: cue.end,
            text: text.to_owned(),
        });
        previous = cue.text;
    }
    out
}

// Widths in hundredths of an em. Conservative estimates for DejaVu Sans Bold
// leave room for spacing, accents and the outline at the safe-area edges.
fn width(c: char) -> u32 {
    match c {
        ' ' | '.' | ',' | ':' | ';' | '!' | '\'' | 'i' | 'l' | 'I' | '|' => 37,
        'Ж' | 'Ш' | 'Щ' | 'Ю' | 'Ф' | 'Ы' | 'ж' | 'ш' | 'щ' | 'ю' | 'М' | 'W' | 'M' | 'w' | 'm' => {
            100
        }
        c if c as u32 >= 0x2e80 => 105,
        c if c.is_uppercase() => 80,
        _ => 67,
    }
}

fn lines(text: &str, limit: u32) -> Vec<String> {
    let mut rows = vec![];
    let mut row = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        let size: u32 = word.chars().map(width).sum();
        if !row.is_empty() && used + width(' ') + size > limit {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        if !row.is_empty() {
            row.push(' ');
            used += width(' ');
        }
        for ch in word.chars() {
            if used + width(ch) > limit {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push(ch);
            used += width(ch);
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// Return UTF-8 ASS for an already oriented video. Do not pass user text as
/// part of the ffmpeg filter expression; use a fixed local ASS filename.
pub fn render(srt: &str, width: u32, height: u32) -> Result<String, &'static str> {
    if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
        return Err("Некорректный размер видео");
    }
    let cues = clean(parse(srt)?);
    let short = width.min(height);
    let x = (width * 720 / short).min(2160);
    let y = (height * 720 / short).min(2160);
    let portrait = y > x;
    let font = if portrait {
        44
    } else if x < 950 {
        39
    } else {
        43
    };
    let margin = x * 6 / 100;
    let bottom = y * if portrait { 12 } else { 7 } / 100;
    let limit = (x - 2 * margin - 12) * 100 / font;
    let mut ass = format!(
        "[Script Info]\nScriptType: v4.00+\nWrapStyle: 2\nScaledBorderAndShadow: yes\nPlayResX: {x}\nPlayResY: {y}\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Caption,DejaVu Sans,{font},&H00FFFFFF,&H00FFFFFF,&H18000000,&H7F000000,-1,0,0,0,100,100,0,0,1,2.6,1,2,{margin},{margin},{bottom},1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    );
    for cue in cues {
        let rows = lines(&cue.text, limit);
        let pages = rows.len().div_ceil(2);
        let duration = cue.end - cue.start;
        if pages > 64 || pages as u32 > duration {
            return Err("Слишком плотные субтитры");
        }
        let offset = |index: usize| cue.start + duration * index as u32 / pages as u32;
        for (i, pair) in rows.chunks(2).enumerate() {
            let text = pair.join("\\N");
            writeln!(
                ass,
                "Dialogue: 0,{},{},Caption,,0,0,0,,{text}",
                stamp(offset(i)),
                stamp(offset(i + 1))
            )
            .unwrap();
        }
    }
    Ok(ass)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn russian_and_html() {
        let s = "\u{feff}1\r\n00:00:00,500 --> 00:00:02,340\r\n<i>Привет</i> &amp; <c.yellow>пока!</c>\r\n\r\n2\r\n00:00:03.250 --> 00:00:06.45 align:start\r\nВторой пример";
        let result = render(s, 1920, 1080).unwrap();
        assert!(result.contains("0:00:00.50,0:00:02.34,Caption,,0,0,0,,Привет & пока!"));
        assert!(result.contains("0:00:03.25,0:00:06.45"));
        assert!(result.contains("PlayResX: 1280\nPlayResY: 720"));
        assert!(result.contains("DejaVu Sans"));
    }
    #[test]
    fn no_ass_injection() {
        let text = plain(r"{\an8}Пример &#123;&#92;pos(1,2)&#125;\N&#10;Dialogue: 0,<b>test</b>");
        assert!(!text.contains(['{', '}', '\\', '\n', '\r']));
        assert!(text.contains("Пример") && text.ends_with("test"));
    }
    #[test]
    fn overlapping_rollups() {
        let s = "1\n00:00:00,000 --> 00:00:02,000\nДва слова\n\n2\n00:00:01,990 --> 00:00:02,000\nДва слова\n\n3\n00:00:02,000 --> 00:00:04,500\nДва слова\nЕщё пример\n\n4\n00:00:04,000 --> 00:00:06,000\nЕщё пример\nПоследняя строка";
        let result = render(s, 1280, 720).unwrap();
        assert_eq!(result.matches("Dialogue:").count(), 3);
        assert_eq!(result.matches("Два слова").count(), 1);
        assert_eq!(result.matches("Ещё пример").count(), 1);
        assert!(result.contains("0:00:02.00,0:00:04.00"));
    }
    #[test]
    fn portrait_pages_have_at_most_two_rows() {
        let s = format!(
            "00:00:01,000 --> 00:00:18,000\n{}",
            "Это длинная реплика на русском языке. ".repeat(5)
        );
        let result = render(&s, 1080, 1920).unwrap();
        assert!(result.contains("PlayResX: 720\nPlayResY: 1280"));
        let events: Vec<_> = result
            .lines()
            .filter(|s| s.starts_with("Dialogue:"))
            .collect();
        assert!(events.len() > 1 && events.iter().all(|x| x.matches("\\N").count() <= 1));
        assert!(events.first().unwrap().contains("0:00:01.00"));
        assert!(events.last().unwrap().contains("0:00:18.00"));
        assert_eq!(lines(&"П".repeat(300), 1400).join(""), "П".repeat(300));
    }
    #[test]
    fn malformed_input() {
        for s in [
            "",
            "broken",
            "00:99:00,000 --> 01:00:01,000\nno",
            "00:00:02,000 --> 00:00:01,000\nнет",
            "00:00:00,000 --> 00:00:01,000\n<i></i>",
        ] {
            assert!(render(s, 720, 1280).is_err());
        }
        assert!(render("00:00:00,000 --> 00:00:03,000\nда", 0, 1080).is_err());
    }
}
