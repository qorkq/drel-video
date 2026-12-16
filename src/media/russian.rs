//! Prefer existing language tracks. Only run speech processing when the
//! requested result cannot be built directly from the site's video and SRT.
use super::*;
use crate::{captions, flags::Flags};

const TOTAL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(240);
const MAX_SPEECH_SECONDS: u32 = 600;
const DEFAULT_SPEECH_DIR: &str = "/opt/drel-video/speech";

fn is_ru(lang: &str) -> bool {
    let base = lang.split(['-', '_']).next().unwrap_or_default();
    base.eq_ignore_ascii_case("ru") || base.eq_ignore_ascii_case("rus")
}

fn russian_audio(meta: &Value) -> Option<&str> {
    meta["formats"]
        .as_array()?
        .iter()
        .filter(|f| f["acodec"].as_str().is_some_and(|codec| codec != "none"))
        .filter_map(|f| {
            let language = f["language"].as_str()?;
            if !valid_lang(language) || !is_ru(language) {
                return None;
            }
            let note = f["format_note"].as_str().unwrap_or("").to_ascii_lowercase();
            // The original or studio dub, if available, precedes machine dubs.
            let auto = note.contains("auto-dub") || note.contains("auto dub");
            Some(((auto, !language.eq_ignore_ascii_case("ru")), language))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, lang)| lang)
}

fn caption_tracks(meta: &Value) -> Vec<&str> {
    let mut result = Vec::new();
    for key in ["subtitles", "automatic_captions"] {
        let Some(tracks) = meta[key].as_object() else {
            continue;
        };
        let mut candidates: Vec<_> = tracks
            .keys()
            .map(String::as_str)
            .filter(|lang| valid_subtitle_id(lang) && is_ru(lang))
            .collect();
        candidates.sort_by_key(|&s| match (key, s) {
            ("subtitles", "ru") | ("automatic_captions", "ru-orig") => 0,
            (_, "ru" | "ru-orig") => 1,
            _ => 2,
        });
        // Bound retries even when the extractor reports many alternate tracks.
        for lang in candidates.into_iter().take(2) {
            if !result.contains(&lang) {
                result.push(lang);
            }
        }
    }
    if meta.is_null() {
        result.extend(["ru", "ru-orig"]);
    }
    result
}

async fn localized_video(
    url: &str,
    proxy: &str,
    budget: u64,
    meta: &Value,
    flags: Flags,
) -> Result<(Video, bool)> {
    // Burning captions requires a complete re-encode. Keep it practical on
    // a one-core server, including for portrait sources.
    let height = if flags.subs { 720 } else { 1080 };
    let track = flags.dub.then(|| russian_audio(meta)).flatten();
    if let Some(lang) = track {
        match download_lang(url, proxy, budget, DOWNLOAD_TIMEOUT, height, Some(lang)).await {
            Ok(video) => return Ok((video, true)),
            // A platform can withdraw a specific dub between metadata lookup
            // and download. Try the original with local translation instead.
            Err(MediaError::Unavailable | MediaError::Restricted | MediaError::Processing) => {}
            Err(other) => return Err(other),
        }
    }
    let video = download(url, proxy, budget, DOWNLOAD_TIMEOUT, height).await?;
    // Only use this as a hint for speech recognition. The default rendition
    // must not be passed off as a verified dub.
    Ok((video, false))
}

fn russian_dialogue(ass: &str) -> bool {
    ass.lines()
        .filter(|line| line.starts_with("Dialogue: "))
        .any(|line| line.chars().any(|c| matches!(c, 'А'..='я' | 'ё' | 'Ё')))
}

async fn fetch_captions(url: &str, proxy: &str, meta: &Value, video: &Video) -> Result<bool> {
    for lang in caption_tracks(meta) {
        let Ok(track) = subtitles(url, proxy, lang, Duration::from_secs(45)).await else {
            continue;
        };
        let Ok(text) = fs::read_to_string(&track.path).await else {
            continue;
        };
        if !captions::render(&text, video.width, video.height)
            .is_ok_and(|ass| russian_dialogue(&ass))
        {
            continue;
        }
        fs::write(video._dir.path().join("captions.srt"), text)
            .await
            .map_err(|_| MediaError::Worker)?;
        return Ok(true);
    }
    Ok(false)
}

// Human-written English transcripts can preserve names and noisy dialogue
// that the small local speech model would otherwise need to guess.
async fn english_transcript(url: &str, proxy: &str, meta: &Value, video: &Video) {
    let Some(lang) = meta["subtitles"].as_object().and_then(|tracks| {
        tracks
            .keys()
            .map(String::as_str)
            .filter(|s| {
                valid_subtitle_id(s) && (s.eq_ignore_ascii_case("en") || s.starts_with("en-"))
            })
            .min_by_key(|s| s.len())
    }) else {
        return;
    };
    if let Ok(track) = subtitles(url, proxy, lang, Duration::from_secs(30)).await {
        let _ = fs::copy(&track.path, video._dir.path().join("english.srt")).await;
    }
}

fn speech_error(code: Option<i32>) -> MediaError {
    match code {
        Some(3) => MediaError::NoSpeech,
        Some(4) => MediaError::SpeechTooLong,
        Some(5) => MediaError::SpeechFailed,
        _ => MediaError::SpeechUnavailable,
    }
}

fn speech_mode(
    flags: Flags,
    has_dub: bool,
    has_captions: bool,
    original_ru: bool,
) -> Option<&'static str> {
    if flags.dub && !has_dub {
        Some("dub")
    } else if flags.subs && !has_captions {
        Some(if has_dub || original_ru {
            "ru-subs"
        } else {
            "subs"
        })
    } else {
        None
    }
}

async fn speech(video: &Video, mode: &str) -> Result<bool> {
    if video.duration > MAX_SPEECH_SECONDS {
        return Err(MediaError::SpeechTooLong);
    }
    let dir = video._dir.path();
    let input = dir.join("input.mp4");
    if fs::hard_link(&video.path, &input).await.is_err() {
        fs::copy(&video.path, &input)
            .await
            .map_err(|_| MediaError::Worker)?;
    }
    let runtime = env::var_os("SPEECH_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SPEECH_DIR));
    let mut cmd = Command::new(runtime.join("env/bin/python"));
    cmd.arg(runtime.join("worker.py")).arg(mode);
    let out = run(cmd, dir, 160 * MIB)
        .await
        .map_err(|_| MediaError::SpeechUnavailable)?;
    let _ = fs::remove_file(input).await;
    if !out.success() {
        return Err(speech_error(out.status.code()));
    }
    if mode != "dub" || dir.join("original.ru").is_file() {
        return Ok(false);
    }
    let voice = dir.join("voice.wav");
    if !voice.is_file() || size(&voice).await? <= 44 {
        return Err(MediaError::SpeechFailed);
    }
    Ok(true)
}

async fn process(url: &str, proxy: &str, max_bytes: u64, flags: Flags) -> Result<Video> {
    if !flags.dub && !flags.subs {
        return download(url, proxy, max_bytes, DOWNLOAD_TIMEOUT, 1080).await;
    }
    let meta = match metadata(url, proxy, Duration::from_secs(45)).await {
        Ok(meta) => meta,
        Err(MediaError::LiveOrLong) => return Err(MediaError::LiveOrLong),
        // Some extractors allow the media download even if they cannot
        // supply the menu fields. Speech processing can still use the file.
        Err(_) => Value::Null,
    };
    let (video, has_dub) = localized_video(url, proxy, max_bytes, &meta, flags).await?;
    if has_dub && !flags.subs {
        return Ok(video);
    }
    let has_captions = fetch_captions(url, proxy, &meta, &video).await?;
    let original_ru = meta["language"].as_str().is_some_and(is_ru);
    if !has_dub && !original_ru && !has_captions && video.duration <= MAX_SPEECH_SECONDS {
        english_transcript(url, proxy, &meta, &video).await;
    }
    let voice = match speech_mode(flags, has_dub, has_captions, original_ru) {
        Some(mode) => speech(&video, mode).await?,
        None => false,
    };
    if !voice && !flags.subs {
        return Ok(video);
    }
    if flags.subs {
        let dir = video._dir.path();
        let path = dir.join("captions.srt");
        if !path.is_file() || size(&path).await? > 8 * MIB {
            return Err(MediaError::NoSubtitles);
        }
        let text = fs::read_to_string(path)
            .await
            .map_err(|_| MediaError::NoSubtitles)?;
        let ass = captions::render(&text, video.width, video.height)
            .map_err(|_| MediaError::NoSubtitles)?;
        if !russian_dialogue(&ass) {
            return Err(MediaError::NoSubtitles);
        }
        fs::write(dir.join("captions.ass"), ass)
            .await
            .map_err(|_| MediaError::Worker)?;
    }
    normalize_with(
        video._dir,
        video.path,
        max_bytes,
        if flags.subs { 720 } else { 1080 },
        Effects {
            captions: flags.subs,
            voice,
            russian_audio: flags.dub,
        },
    )
    .await
}

pub async fn russian(url: &str, proxy: &str, max_bytes: u64, flags: Flags) -> Result<Video> {
    tokio::time::timeout(TOTAL_TIMEOUT, process(url, proxy, max_bytes, flags))
        .await
        .map_err(|_| MediaError::TranslationTimeout)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn russian_dub_must_include_audio_and_respect_language_boundaries() {
        let mut data = json!({"formats":[
            {"language":"ru","acodec":"none"},
            {"language":"run","acodec":"opus"},
            {"language":"en","acodec":"aac"},
            {"language":"ru-RU","acodec":"opus","format_note":"Russian auto-dubbed"}
        ]});
        assert_eq!(russian_audio(&data), Some("ru-RU"));
        data["formats"]
            .as_array_mut()
            .unwrap()
            .push(json!({"language":"ru","acodec":"aac"}));
        assert_eq!(russian_audio(&data), Some("ru"));
        assert_eq!(
            russian_audio(&json!({"formats":[{"language":"ru","acodec":"none"}]})),
            None
        );
    }

    #[test]
    fn prefer_human_caption_ids_then_original_then_translation() {
        let data = json!({
            "subtitles":{"en":null, "ru-C8jZSvmvoCc":null, "ru":null, "ru.*":null},
            "automatic_captions":{"ru-orig":null,"ru":null, "run":null}
        });
        assert_eq!(caption_tracks(&data), ["ru", "ru-C8jZSvmvoCc", "ru-orig"]);
        assert_eq!(
            caption_tracks(&json!({"automatic_captions":{"ru":null,"ru-orig":null}})),
            ["ru-orig", "ru"]
        );
        assert!(valid_subtitle_id("ru-xX__9OK1f-z"));
        for bad in ["all", "ru,all", "ru/../en", "--exec", "ru|en", "ru.*"] {
            assert!(!valid_subtitle_id(bad));
        }
    }

    #[test]
    fn mislabeled_or_empty_captions_require_local_recognition() {
        assert!(!russian_dialogue("Dialogue: 0,hello"));
        assert!(!russian_dialogue("Title: Заголовок"));
        assert!(russian_dialogue("Dialogue: 0,Привет"));
    }

    #[test]
    fn generate_only_missing_tracks() {
        let both = Flags {
            dub: true,
            subs: true,
        };
        let captions = Flags {
            dub: false,
            subs: true,
        };
        assert_eq!(speech_mode(both, true, true, false), None);
        assert_eq!(speech_mode(both, false, true, false), Some("dub"));
        assert_eq!(speech_mode(both, true, false, false), Some("ru-subs"));
        assert_eq!(speech_mode(captions, false, false, false), Some("subs"));
        assert_eq!(speech_mode(captions, false, false, true), Some("ru-subs"));
        assert_eq!(speech_mode(captions, false, true, false), None);
        assert_eq!(speech_error(Some(3)), MediaError::NoSpeech);
        assert_eq!(speech_error(Some(4)), MediaError::SpeechTooLong);
        assert_eq!(speech_error(Some(5)), MediaError::SpeechFailed);
    }
}
