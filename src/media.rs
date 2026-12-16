//! Per-job extraction, MP4/M4A normalization, subtitles and Telegram album splitting.
mod russian;
pub use russian::russian;

use std::{
    env, fmt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

const MIB: u64 = 1024 * 1024;
const MAX_SECONDS: f64 = 7200.0;
const DEMUXERS: &str =
    "mov,matroska,webm,mpegts,flv,live_flv,avi,mpeg,ogg,asf,h264,hevc,av1,mp3,aac,flac,wav";
const PROTOCOLS: &str = "[protocol~='^(https?|http_dash_segments|m3u8(_native)?)$']";

/// Keep this value alive until the upload has completed.
pub struct Video {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub duration: u32,
    pub size: u64,
    _dir: TempDir,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MediaError {
    Timeout,
    TooLarge,
    Restricted,
    Unavailable,
    LiveOrLong,
    Processing,
    Worker,
    NoSubtitles,
    NoSpeech,
    SpeechTooLong,
    SpeechFailed,
    SpeechUnavailable,
    TranslationTimeout,
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "Скачивание заняло слишком много времени. Попробуйте выбрать качество ниже.",
            Self::TooLarge => "Ролик слишком большой. Попробуйте качество ниже или более короткое видео.",
            Self::Restricted => "Площадка ограничила доступ. Проверьте, что видео открывается без входа в аккаунт.",
            Self::Unavailable => "Не удалось получить видео. Проверьте ссылку или попробуйте ещё раз позже.",
            Self::LiveOrLong => "Поддерживаются только записи длительностью до двух часов. Эфиры в реальном времени недоступны.",
            Self::Processing => "Не удалось подготовить видео для Telegram. Попробуйте другую ссылку.",
            Self::NoSubtitles => "Субтитры на этом языке недоступны. Выберите другой язык.",
            Self::NoSpeech => "Не удалось распознать речь. Проверьте, что в видео есть разборчивый голос.",
            Self::SpeechTooLong => "Готовой русской дорожки или субтитров нет. Для создания перевода пришлите видео до 10 минут.",
            Self::SpeechFailed => "Не удалось перевести речь или создать озвучку. Попробуйте ещё раз позже.",
            Self::SpeechUnavailable => "Сервис распознавания и озвучки временно недоступен. Попробуйте позже.",
            Self::TranslationTimeout => "Перевод занял больше 15 минут. Попробуйте отправить более короткий ролик.",
            Self::Worker => "Сервис обработки видео временно недоступен. Попробуйте позже.",
        })
    }
}

impl std::error::Error for MediaError {}

type Result<T> = std::result::Result<T, MediaError>;

fn job_dir() -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix("drel-")
        .tempdir()
        .map_err(|_| MediaError::Worker)
}

fn valid_lang(lang: &str) -> bool {
    let mut parts = lang.split('-');
    let first = parts.next().unwrap_or_default();
    lang.len() <= 35
        && (2..=3).contains(&first.len())
        && first.bytes().all(|c| c.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|c| c.is_ascii_alphanumeric())
        })
}

pub async fn download(
    url: &str,
    proxy: &str,
    max_bytes: u64,
    timeout: Duration,
    max_height: u32,
) -> Result<Video> {
    download_lang(url, proxy, max_bytes, timeout, max_height, None).await
}

pub async fn download_lang(
    url: &str,
    proxy: &str,
    max_bytes: u64,
    timeout: Duration,
    max_height: u32,
    lang: Option<&str>,
) -> Result<Video> {
    tokio::time::timeout(timeout, async {
        if !(1..=1080).contains(&max_height) {
            return Err(MediaError::Worker);
        }
        let dir = job_dir()?;
        let source = fetch(dir.path(), url, proxy, max_bytes, Some(max_height), lang).await?;
        normalize(dir, source, max_bytes, max_height).await
    })
    .await
    .map_err(|_| MediaError::Timeout)?
}

pub async fn audio(url: &str, proxy: &str, max_bytes: u64, timeout: Duration) -> Result<Video> {
    audio_lang(url, proxy, max_bytes, timeout, None).await
}

pub async fn audio_lang(
    url: &str,
    proxy: &str,
    max_bytes: u64,
    timeout: Duration,
    lang: Option<&str>,
) -> Result<Video> {
    tokio::time::timeout(timeout, async {
        let dir = job_dir()?;
        let source = fetch(dir.path(), url, proxy, max_bytes, None, lang).await?;
        normalize_audio(dir, source, max_bytes).await
    })
    .await
    .map_err(|_| MediaError::Timeout)?
}

// YouTube can append a caption-track ID, including underscores and hyphens.
// Do not accept regex syntax or comma-separated yt-dlp language selectors.
fn valid_subtitle_id(id: &str) -> bool {
    let base = id.split(['-', '_']).next().unwrap_or_default();
    id.len() <= 45
        && !id.eq_ignore_ascii_case("all")
        && valid_lang(base)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub async fn subtitles(url: &str, proxy: &str, lang: &str, timeout: Duration) -> Result<Video> {
    tokio::time::timeout(timeout, async {
        if !valid_subtitle_id(lang) {
            return Err(MediaError::NoSubtitles);
        }
        let dir = job_dir()?;
        let mut cmd = yt_dlp(proxy)?;
        cmd.args([
            "--skip-download",
            "--write-subs",
            "--write-auto-subs",
            "--sub-langs",
            lang,
            "--sub-format",
            "srt/vtt/best",
            "--convert-subs",
            "srt",
            "--output",
            "subtitle.%(ext)s",
        ]);
        let out = run_extractor(cmd, dir.path(), url, 8 * MIB).await?;
        let path = dir.path().join(format!("subtitle.{lang}.srt"));
        if !out.success() || !path.is_file() {
            return Err(match extract_error(&out) {
                MediaError::Unavailable => MediaError::NoSubtitles,
                error => error,
            });
        }
        let bytes = size(&path).await?;
        if bytes == 0 || bytes > 8 * MIB {
            return Err(MediaError::NoSubtitles);
        }
        Ok(Video {
            path,
            size: bytes,
            duration: 0,
            width: 0,
            height: 0,
            _dir: dir,
        })
    })
    .await
    .map_err(|_| MediaError::Timeout)?
}

pub async fn metadata(url: &str, proxy: &str, timeout: Duration) -> Result<Value> {
    // Project the fields inside yt-dlp. Full format objects also contain signed
    // fragment URLs and headers for every individual segment of a recording.
    const MENU_JSON: &str = concat!(
        r#"{"info":%(.{title,duration,uploader,extractor,thumbnail,width,height,id,language,subtitles,automatic_captions})j,"#,
        r#""formats":%(formats.:.{height,width,filesize,filesize_approx,format_id,format_note,language,vcodec,acodec,ext,url,protocol})j}"#
    );
    tokio::time::timeout(timeout, async {
        let dir = job_dir()?;
        let mut cmd = yt_dlp(proxy)?;
        cmd.args([
            "--skip-download",
            "--output-na-placeholder",
            "null",
            "--print-to-file",
            MENU_JSON,
            "meta.json",
        ]);
        let out = run_extractor(cmd, dir.path(), url, 24 * MIB).await?;
        let path = dir.path().join("meta.json");
        if !out.success() || !path.is_file() {
            return Err(extract_error(&out));
        }
        let bytes = fs::read(&path).await.map_err(|_| MediaError::Worker)?;
        let mut menu: Value =
            serde_json::from_slice(&bytes).map_err(|_| MediaError::Unavailable)?;
        let mut data = menu["info"].take();
        if !data.is_object() {
            return Err(MediaError::Unavailable);
        }
        data["formats"] = menu["formats"].take();
        for key in ["subtitles", "automatic_captions"] {
            if let Some(languages) = data[key].as_object_mut() {
                languages.retain(|lang, _| valid_subtitle_id(lang));
                for value in languages.values_mut() {
                    *value = Value::Null;
                }
            }
        }
        if let Some(formats) = data["formats"].as_array_mut() {
            for format in formats.iter_mut().filter_map(Value::as_object_mut) {
                if format
                    .get("language")
                    .and_then(Value::as_str)
                    .is_some_and(|lang| !valid_lang(lang))
                {
                    format.remove("language");
                }
            }
        }
        Ok(data)
    })
    .await
    .map_err(|_| MediaError::Timeout)?
}

// Prefer a format that already fits. Unknown sizes (common with HLS) are
// permitted, then measured locally. Keep a last fallback for silent clips.
fn formats(budget: u64, source_limit: u64, video: bool, lang: Option<&str>) -> Result<String> {
    if lang.is_some_and(|lang| !valid_lang(lang)) {
        return Err(MediaError::Unavailable);
    }
    let language = lang.map(|s| format!("[language={s}]")).unwrap_or_default();
    let v = budget.saturating_mul(85) / 100;
    let a = budget.saturating_sub(v);
    let at_most = |n| format!("{PROTOCOLS}[filesize<=?{n}][filesize_approx<=?{n}]");
    let (picture, audio, combined, source) = (
        at_most(v),
        at_most(a),
        at_most(budget),
        at_most(source_limit),
    );
    if !video {
        return Ok(format!("ba{source}{language}/b{source}{language}"));
    }
    let best = if lang.is_some() { "bv" } else { "bv*" };
    let silent = if lang.is_some() {
        String::new()
    } else {
        format!("/bv{source}")
    };
    Ok(format!(
        "{best}{picture}+ba{audio}{language}/b{combined}{language}/{best}{source}+ba{source}{language}/b{source}{language}{silent}"
    ))
}

fn yt_dlp(proxy: &str) -> Result<Command> {
    if !proxy.starts_with("http://") {
        return Err(MediaError::Worker);
    }
    let mut cmd = Command::new("yt-dlp");
    cmd.args([
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-cache-dir",
        "--no-remote-components",
        "--js-runtimes",
        "node",
        "--no-playlist",
        "--playlist-end",
        "1",
        "--match-filters",
        "!is_live & duration<=?7200",
        "--no-progress",
        "--no-warnings",
        "--socket-timeout",
        "15",
        "--retries",
        "2",
        "--extractor-retries",
        "1",
        "--fragment-retries",
        "2",
        "--abort-on-unavailable-fragments",
        "--proxy",
        proxy,
        "--downloader",
        "native",
        // If a manifest is incompatible with the native downloader, fail closed.
        "--downloader-args",
        "ffmpeg_i:-protocol_whitelist file",
        "--postprocessor-args",
        "ffmpeg_i:-protocol_whitelist file",
    ]);
    Ok(cmd)
}

// Keep signed links out of argv and reject line breaks in the one-item batch.
async fn run_extractor(mut cmd: Command, dir: &Path, url: &str, limit: u64) -> Result<Output> {
    if url.chars().any(char::is_control)
        || !(url.starts_with("https://") || url.starts_with("http://"))
    {
        return Err(MediaError::Unavailable);
    }
    let input = dir.join("request.txt");
    fs::write(&input, url)
        .await
        .map_err(|_| MediaError::Worker)?;
    cmd.args(["--batch-file", "request.txt"]);
    let out = run(cmd, dir, limit).await;
    let _ = fs::remove_file(input).await;
    out
}

async fn fetch(
    dir: &Path,
    url: &str,
    proxy: &str,
    budget: u64,
    height: Option<u32>,
    lang: Option<&str>,
) -> Result<PathBuf> {
    // Leave room for quality selection and transcoding, even for the hosted Bot API.
    let limit = budget.saturating_mul(4).clamp(512 * MIB, 2048 * MIB);
    let mut cmd = yt_dlp(proxy)?;
    let sort = match height {
        Some(height) => format!("res:{height},vcodec:h264,acodec:aac"),
        None => "abr:192,acodec:aac,res:360".to_owned(),
    };
    cmd.args([
        "--merge-output-format",
        "mkv",
        "--max-filesize",
        &limit.to_string(),
        "--format",
        &formats(budget, limit, height.is_some(), lang)?,
        "--format-sort",
        &sort,
        "--output",
        "source.%(ext)s",
    ]);
    let out = run_extractor(cmd, dir, url, limit).await?;
    if out.success() {
        let mut files = fs::read_dir(dir).await.map_err(|_| MediaError::Worker)?;
        while let Some(file) = files.next_entry().await.map_err(|_| MediaError::Worker)? {
            let path = file.path();
            if path.file_stem().is_some_and(|s| s == "source")
                && file.file_type().await.is_ok_and(|t| t.is_file())
                && !matches!(
                    path.extension().and_then(|s| s.to_str()),
                    Some("part" | "ytdl")
                )
            {
                if size(&path).await? > limit {
                    return Err(MediaError::TooLarge);
                }
                return Ok(path);
            }
        }
    }
    Err(extract_error(&out))
}

fn extract_error(out: &Output) -> MediaError {
    // Never log or return subprocess text. It can contain signed CDN URLs.
    let diagnostic = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
    .to_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|m| diagnostic.contains(m));
    if out.too_large() || has(&["max-filesize", "file too large", "larger than max"]) {
        MediaError::TooLarge
    } else if has(&[
        "does not pass filter",
        "live event will begin",
        "is offline",
    ]) {
        MediaError::LiveOrLong
    } else if has(&[
        "sign in",
        "login",
        "log in",
        "private video",
        "is private",
        "cookies",
        "http error 403",
        "http error 429",
        "not available in your country",
        "drm protected",
    ]) {
        MediaError::Restricted
    } else {
        MediaError::Unavailable
    }
}

async fn size(path: &Path) -> Result<u64> {
    fs::metadata(path)
        .await
        .map(|m| m.len())
        .map_err(|_| MediaError::Worker)
}

#[derive(Debug)]
struct Info {
    width: u32,
    height: u32,
    seconds: f64,
    h264: bool,
    has_audio: bool,
    aac: bool,
}

fn parse_info(json: &[u8]) -> Result<Info> {
    let data: Value = serde_json::from_slice(json).map_err(|_| MediaError::Processing)?;
    let streams = data["streams"].as_array().ok_or(MediaError::Processing)?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .ok_or(MediaError::Processing)?;
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    let dimension = |key: &str| {
        video[key]
            .as_u64()
            .filter(|n| (1..=8192).contains(n))
            .map(|n| n as u32)
            .ok_or(MediaError::Processing)
    };
    let (mut width, mut height) = (dimension("width")?, dimension("height")?);
    if video["side_data_list"].as_array().is_some_and(|list| {
        list.iter().any(|v| {
            v["rotation"]
                .as_i64()
                .is_some_and(|r| r.rem_euclid(180) == 90)
        })
    }) {
        std::mem::swap(&mut width, &mut height);
    }
    // Matroska stores stream duration in a tag. An audio track may be
    // substantially longer than the actual video (e.g. looping clips).
    let duration = |v: &Value| {
        v.as_str()?
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.0)
    };
    let seconds = duration(&video["duration"])
        .or_else(|| {
            let mut t = video["tags"]["DURATION"].as_str()?.split(':');
            let (h, m, s) = (
                t.next()?.parse::<f64>().ok()?,
                t.next()?.parse::<f64>().ok()?,
                t.next()?.parse::<f64>().ok()?,
            );
            Some(h * 3600.0 + m * 60.0 + s).filter(|n| n.is_finite() && *n > 0.0)
        })
        .or_else(|| duration(&data["format"]["duration"]))
        .ok_or(MediaError::Processing)?;
    if seconds > MAX_SECONDS + 0.5 {
        return Err(MediaError::LiveOrLong);
    }
    Ok(Info {
        width,
        height,
        seconds,
        h264: video["codec_name"] == "h264"
            && matches!(video["pix_fmt"].as_str(), Some("yuv420p" | "yuvj420p")),
        has_audio: audio.is_some(),
        aac: audio
            .is_some_and(|s| s["codec_name"] == "aac" && s["channels"].as_u64().unwrap_or(2) <= 2),
    })
}

fn local_input(cmd: &mut Command, path: &Path) {
    cmd.args([
        "-v",
        "error",
        "-max_alloc",
        "134217728",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        DEMUXERS,
        "-threads",
        "2",
        "-i",
    ])
    .arg(path);
}

async fn probe_json(dir: &Path, path: &Path) -> Result<Vec<u8>> {
    let mut cmd = Command::new("ffprobe");
    // FFprobe 4.4 does not accept stream_side_data as a section selector.
    cmd.args(["-of", "json", "-show_format", "-show_streams"]);
    local_input(&mut cmd, path);
    let out = run(cmd, dir, MIB).await?;
    if !out.success() {
        return Err(MediaError::Processing);
    }
    Ok(out.stdout)
}

async fn probe(dir: &Path, path: &Path) -> Result<Info> {
    parse_info(&probe_json(dir, path).await?)
}

async fn audio_info(dir: &Path, path: &Path) -> Result<(f64, bool)> {
    let json: Value = serde_json::from_slice(&probe_json(dir, path).await?)
        .map_err(|_| MediaError::Processing)?;
    let audio = json["streams"]
        .as_array()
        .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "audio"))
        .ok_or(MediaError::Processing)?;
    let seconds = [&audio["duration"], &json["format"]["duration"]]
        .into_iter()
        .filter_map(|s| s.as_str()?.parse::<f64>().ok())
        .find(|n| n.is_finite() && *n > 0.0)
        .ok_or(MediaError::Processing)?;
    if seconds > MAX_SECONDS + 0.5 {
        return Err(MediaError::LiveOrLong);
    }
    let aac = audio["codec_name"] == "aac" && audio["channels"].as_u64().unwrap_or(2) <= 2;
    Ok((seconds, aac))
}

async fn normalize_audio(dir: TempDir, source: PathBuf, max_bytes: u64) -> Result<Video> {
    let (seconds, aac) = audio_info(dir.path(), &source).await?;
    let kbps = (max_bytes as f64 * 8.0 * 0.9 / seconds.max(1.0) / 1000.0).min(192.0) as u64;
    let path = dir.path().join("audio.m4a");
    for copy in [true, false] {
        if copy && (!aac || size(&source).await? > max_bytes) {
            continue;
        }
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-y"]);
        local_input(&mut cmd, &source);
        cmd.args([
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-vn",
        ]);
        if copy {
            cmd.args(["-c:a", "copy"]);
        } else {
            if kbps < 32 {
                return Err(MediaError::TooLarge);
            }
            cmd.args(["-c:a", "aac", "-ac", "2", "-b:a", &format!("{kbps}k")]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&path);
        let out = run(cmd, dir.path(), max_bytes).await?;
        if !out.success() {
            if copy || out.too_large() {
                continue;
            }
            return Err(MediaError::Processing);
        }
        let bytes = size(&path).await?;
        if bytes > max_bytes {
            continue;
        }
        let (actual, valid) = audio_info(dir.path(), &path).await?;
        if actual + 1.0 < seconds || !valid {
            return Err(MediaError::Processing);
        }
        if source.parent() == Some(dir.path()) {
            let _ = fs::remove_file(&source).await;
        }
        return Ok(Video {
            path,
            size: bytes,
            duration: actual.ceil() as u32,
            width: 0,
            height: 0,
            _dir: dir,
        });
    }
    Err(MediaError::TooLarge)
}

struct Encode {
    video_kbps: u64,
    audio_kbps: u64,
    height: u32,
}

fn encoding(info: &Info, budget: u64, max_height: u32, retry: bool) -> Result<Encode> {
    // Reserve room for the MP4 container, audio and short bitrate spikes.
    let margin = if retry { 0.68 } else { 0.90 };
    let kbps = (budget as f64 * 8.0 * margin / info.seconds.max(1.0) / 1000.0) as u64;
    let audio_kbps = if !info.has_audio {
        0
    } else if kbps < 480 {
        64
    } else {
        96
    };
    let video_kbps = kbps.saturating_sub(audio_kbps).min(6000);
    let height = max_height.min(match video_kbps {
        0..=119 => return Err(MediaError::TooLarge),
        120..=299 => 240,
        300..=599 => 360,
        600..=999 => 480,
        1000..=1999 => 720,
        _ => 1080,
    });
    Ok(Encode {
        video_kbps,
        audio_kbps,
        height,
    })
}

async fn normalize(
    dir: TempDir,
    source: PathBuf,
    max_bytes: u64,
    max_height: u32,
) -> Result<Video> {
    normalize_with(dir, source, max_bytes, max_height, Effects::default()).await
}

#[derive(Default)]
struct Effects {
    captions: bool,
    voice: bool,
    russian_audio: bool,
}

async fn normalize_with(
    dir: TempDir,
    source: PathBuf,
    max_bytes: u64,
    max_height: u32,
    effects: Effects,
) -> Result<Video> {
    let mut info = probe(dir.path(), &source).await?;
    let original_audio = info.has_audio;
    info.has_audio |= effects.voice;
    let path = dir.path().join(if effects.voice || effects.captions {
        "translated.mp4"
    } else {
        "video.mp4"
    });
    let can_copy = !effects.captions
        && info.h264
        && info.width.min(info.height) <= max_height
        && info.width.max(info.height) <= max_height * 2
        && size(&source).await? <= max_bytes;
    for attempt in 0..=2 {
        let copy = attempt == 0;
        if copy && !can_copy {
            continue;
        }
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-y", "-filter_threads", "1"]);
        local_input(&mut cmd, &source);
        if effects.voice {
            local_input(&mut cmd, &dir.path().join("voice.wav"));
        }
        cmd.args(["-map", "0:V:0"]);
        if effects.voice && original_audio {
            // Keep ambience and music under the synchronized narration. Padding
            // and the video duration limit also handle clips ending in silence.
            cmd.args([
                "-filter_complex",
                "[1:a:0]apad[narration];[0:a:0][narration]amix=inputs=2:duration=longest:dropout_transition=0:weights='0.16 1'[dub]",
                "-map", "[dub]",
            ]);
        } else if effects.voice {
            cmd.args(["-map", "1:a:0", "-af", "apad"]);
        } else {
            cmd.args(["-map", "0:a:0?"]);
        }
        cmd.args([
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-sn",
            "-dn",
            "-t",
            &format!("{:.3}", info.seconds),
        ]);
        let audio_kbps = if copy {
            cmd.args(["-c:v", "copy"]);
            96
        } else {
            let spec = encoding(&info, max_bytes, max_height, attempt == 2)?;
            let (short, long) = (spec.height, spec.height * 2);
            let mut scale = format!(
                "scale=w='min(iw,if(gt(iw,ih),{long},{short}))':h='min(ih,if(gt(iw,ih),{short},{long}))':force_original_aspect_ratio=decrease:force_divisible_by=2"
            );
            if effects.captions {
                scale.push_str(",ass=filename=captions.ass");
            }
            cmd.args([
                "-vf",
                &scale,
                "-c:v",
                "libx264",
                "-threads",
                "2",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
                "-crf",
                "22",
                "-maxrate",
                &format!("{}k", spec.video_kbps),
                "-bufsize",
                &format!("{}k", spec.video_kbps),
                "-fpsmax",
                "60",
            ]);
            spec.audio_kbps
        };
        if info.has_audio {
            if effects.russian_audio {
                cmd.args(["-metadata:s:a:0", "language=rus"]);
            }
            if !effects.voice && info.aac && (copy || (effects.captions && attempt == 1)) {
                cmd.args(["-c:a", "copy"]);
            } else {
                cmd.args(["-c:a", "aac", "-ac", "2", "-b:a", &format!("{audio_kbps}k")]);
            }
        }
        cmd.args(["-movflags", "+faststart"]).arg(&path);
        let out = run(cmd, dir.path(), max_bytes).await?;
        if !out.success() {
            if copy || out.too_large() {
                continue;
            }
            return Err(MediaError::Processing);
        }
        let bytes = size(&path).await?;
        if bytes > max_bytes || bytes == 0 {
            continue;
        }
        let final_info = probe(dir.path(), &path).await?;
        if !final_info.h264
            || (info.has_audio && !final_info.aac)
            || final_info.seconds + 1.0 < info.seconds
        {
            return Err(MediaError::Processing);
        }
        let _ = fs::remove_file(&source).await;
        return Ok(Video {
            path,
            size: bytes,
            duration: final_info.seconds.ceil() as u32,
            width: final_info.width,
            height: final_info.height,
            _dir: dir,
        });
    }
    Err(MediaError::TooLarge)
}

/// Segment an already normalized recording. The segment muxer cuts before the
/// next video keyframe. Explicit cut points bound the number of album entries.
pub async fn split(video: &Video, max_bytes: u64, timeout: Duration) -> Result<Vec<Video>> {
    tokio::time::timeout(timeout, split_video(video, max_bytes))
        .await
        .map_err(|_| MediaError::Timeout)?
}

async fn starts_with_keyframe(dir: &Path, path: &Path) -> Result<bool> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-select_streams",
        "V:0",
        "-read_intervals",
        "%+#1",
        "-show_entries",
        "packet=flags",
        "-of",
        "csv=p=0",
    ]);
    local_input(&mut cmd, path);
    let out = run(cmd, dir, MIB).await?;
    Ok(out.success() && out.stdout.starts_with(b"K"))
}

async fn split_video(video: &Video, max_bytes: u64) -> Result<Vec<Video>> {
    if max_bytes == 0 || video.size > max_bytes.saturating_mul(10) {
        return Err(MediaError::TooLarge);
    }
    let dir = job_dir()?;
    let info = probe(dir.path(), &video.path).await?;
    if video.size <= max_bytes {
        let path = dir.path().join("video.mp4");
        fs::copy(&video.path, &path)
            .await
            .map_err(|_| MediaError::Worker)?;
        return Ok(vec![Video {
            path,
            size: video.size,
            width: video.width,
            height: video.height,
            duration: video.duration,
            _dir: dir,
        }]);
    }
    let target = (max_bytes.saturating_mul(9) / 10).max(1);
    let n = video.size.div_ceil(target).clamp(2, 10);
    let cuts = (1..n)
        .map(|i| format!("{:.6}", info.seconds * i as f64 / n as f64))
        .collect::<Vec<_>>()
        .join(",");
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-y"]);
    local_input(&mut cmd, &video.path);
    cmd.args([
        "-map",
        "0:V:0",
        "-map",
        "0:a:0?",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-c",
        "copy",
        "-f",
        "segment",
        "-segment_format",
        "mp4",
        "-segment_format_options",
        "movflags=+faststart",
        "-reset_timestamps",
        "1",
        "-segment_times",
        &cuts,
        "part-%02d.mp4",
    ]);
    let out = run(cmd, dir.path(), video.size.saturating_add(MIB)).await?;
    if !out.success() {
        return Err(MediaError::Processing);
    }
    let mut result = Vec::new();
    let mut covered = 0.0;
    for i in 0..n {
        let path = dir.path().join(format!("part-{i:02}.mp4"));
        if !path.is_file() {
            break;
        }
        let part_dir = job_dir()?;
        let source = part_dir.path().join("part.mp4");
        fs::rename(path, &source)
            .await
            .map_err(|_| MediaError::Worker)?;
        let bytes = size(&source).await?;
        let part = probe(part_dir.path(), &source).await?;
        covered += part.seconds;
        // Variable bitrate and long GOPs can make an individual part larger
        // than predicted. Preserve the original streams in all other parts.
        let clip = if bytes > max_bytes {
            normalize(
                part_dir,
                source,
                max_bytes,
                info.width.min(info.height).min(1080),
            )
            .await?
        } else {
            Video {
                path: source,
                size: bytes,
                duration: part.seconds.ceil() as u32,
                width: part.width,
                height: part.height,
                _dir: part_dir,
            }
        };
        if !starts_with_keyframe(clip._dir.path(), &clip.path).await? {
            return Err(MediaError::Processing);
        }
        result.push(clip);
    }
    if result.is_empty() || covered + 1.0 < info.seconds {
        return Err(MediaError::Processing);
    }
    Ok(result)
}

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    fn success(&self) -> bool {
        self.status.success()
    }
    fn too_large(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if self.status.signal() == Some(libc::SIGXFSZ) {
                return true;
            }
        }
        String::from_utf8_lossy(&self.stderr)
            .to_ascii_lowercase()
            .contains("file too large")
    }
}

// Read to EOF even after the retained sample fills, or a verbose child can
// block on a full pipe. Samples are internal only, never surfaced to callers.
async fn sample(mut reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&buf[..n.min(512 * 1024 - bytes.len())]);
    }
}

#[cfg(unix)]
struct ProcessGroup(Option<u32>);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: this child leads its own process group. On cancellation
            // terminate the nested merger/JS runtime as well as yt-dlp.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

async fn run(mut cmd: Command, dir: &Path, file_limit: u64) -> Result<Output> {
    cmd.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("PYTHONUTF8", "1")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
        // SAFETY: only set a kernel resource limit between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let limit = libc::rlimit {
                    rlim_cur: file_limit,
                    rlim_max: file_limit,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().map_err(|_| MediaError::Worker)?;
    #[cfg(unix)]
    let mut group = ProcessGroup(child.id());
    let stdout = child.stdout.take().ok_or(MediaError::Worker)?;
    let stderr = child.stderr.take().ok_or(MediaError::Worker)?;
    let (status, stdout, stderr) = tokio::try_join!(child.wait(), sample(stdout), sample(stderr))
        .map_err(|_| MediaError::Worker)?;
    #[cfg(unix)]
    {
        group.0 = None;
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_uses_real_video_not_cover_or_longer_audio() {
        let data = json!({
            "streams": [
                {"codec_type":"video","disposition":{"attached_pic":1},"width":12,"height":12},
                {"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p",
                 "width":1280,"height":720,"tags":{"DURATION":"00:00:04.625"},
                 "side_data_list":[{"rotation":-90}]},
                {"codec_type":"audio","codec_name":"mp3","duration":"294.139"}
            ],
            "format":{"duration":"294.139"}
        });
        let info = parse_info(data.to_string().as_bytes()).unwrap();
        assert_eq!((info.width, info.height, info.seconds), (720, 1280, 4.625));
        assert!(info.h264 && info.has_audio && !info.aac);
    }

    #[test]
    fn rejects_invalid_durations_and_unreasonable_dimensions() {
        for (width, seconds, expected) in [
            (0, "20", MediaError::Processing),
            (99999, "20", MediaError::Processing),
            (720, "NaN", MediaError::Processing),
            (720, "0", MediaError::Processing),
            (720, "7201", MediaError::LiveOrLong),
        ] {
            let data = json!({"streams":[{"codec_type":"video","width":width,"height":720,"duration":seconds}]});
            assert_eq!(
                parse_info(data.to_string().as_bytes()).unwrap_err(),
                expected
            );
        }
    }

    #[test]
    fn audio_language_is_constrained_to_one_track() {
        for lang in ["ru", "en", "en-orig", "pt-BR", "zh-Hant", "es-419"] {
            let fmt = formats(49_000_000, 512 * MIB, true, Some(lang)).unwrap();
            assert!(
                fmt.split('/')
                    .all(|f| f.contains(&format!("[language={lang}]")))
            );
        }
        for lang in [
            "", ".*", "--help", "../ru", "a", "en,ru", "en]/b", "en--US", "а-я",
        ] {
            assert!(formats(49_000_000, 512 * MIB, true, Some(lang)).is_err());
        }
    }

    #[test]
    fn encoder_obeys_budget_and_requested_resolution() {
        let mut info = Info {
            width: 1920,
            height: 1080,
            seconds: 60.0,
            h264: true,
            has_audio: true,
            aac: true,
        };
        let spec = encoding(&info, 49_000_000, 360, false).unwrap();
        assert_eq!(spec.height, 360);
        info.seconds = 600.0;
        let spec = encoding(&info, 49_000_000, 1080, false).unwrap();
        assert!(spec.height <= 480);
        assert!((spec.video_kbps + spec.audio_kbps) * 1000 * 600 / 8 < 49_000_000);
        info.seconds = 7200.0;
        assert!(matches!(
            encoding(&info, 49_000_000, 1080, false),
            Err(MediaError::TooLarge)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_job_stops_descendants() {
        let dir = job_dir().unwrap();
        let working = dir.path().to_owned();
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "(sleep 0.4; echo leaked > orphan) & echo ok > started; wait",
        ]);
        let task = tokio::spawn(async move { run(cmd, &working, MIB).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !dir.path().join("started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(!dir.path().join("orphan").exists());
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and ffprobe"]
    async fn portrait_video_and_audio_fit_and_are_removed_on_drop() {
        let dir = job_dir().unwrap();
        let path = dir.path().join("sample.mkv");
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=480x854:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "2",
            "-threads",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
        ])
        .arg(&path);
        assert!(run(cmd, dir.path(), 5 * MIB).await.unwrap().success());
        let audio_dir = job_dir().unwrap();
        let audio = normalize_audio(audio_dir, path.clone(), MIB).await.unwrap();
        assert!(audio.size > 0 && audio.size < MIB && audio.duration >= 2);
        let video = normalize(dir, path, 240_000, 360).await.unwrap();
        assert!(video.size > 0 && video.size <= 240_000);
        assert!(video.width <= 360 && video.width < video.height);
        let paths = [video.path.clone(), audio.path.clone()];
        drop((audio, video));
        assert!(
            paths
                .iter()
                .all(|p| !p.exists() && !p.parent().unwrap().exists())
        );
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and ffprobe"]
    async fn split_produces_independently_decodable_mp4s() {
        let dir = job_dir().unwrap();
        let path = dir.path().join("input.mp4");
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=480x270:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "8",
            "-threads",
            "2",
            "-c:v",
            "libx264",
            "-g",
            "15",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
        ])
        .arg(&path);
        assert!(run(cmd, dir.path(), 8 * MIB).await.unwrap().success());
        let video = normalize(dir, path, 8 * MIB, 720).await.unwrap();
        let cap = video.size / 3;
        let parts = split(&video, cap, Duration::from_secs(30)).await.unwrap();
        assert!((2..=10).contains(&parts.len()));
        let mut duration = 0.0;
        for clip in &parts {
            assert!(clip.size <= cap);
            let dir = clip.path.parent().unwrap();
            let info = probe(dir, &clip.path).await.unwrap();
            assert!(info.h264 && info.aac);
            duration += info.seconds;
            let mut decode = Command::new("ffmpeg");
            decode.args(["-nostdin", "-xerror"]);
            local_input(&mut decode, &clip.path);
            decode.args(["-f", "null", "-"]);
            assert!(run(decode, dir, MIB).await.unwrap().success());
        }
        assert!((duration - 8.0).abs() < 0.5);
    }
}
