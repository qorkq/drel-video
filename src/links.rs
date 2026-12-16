//! Validate the user-facing page before giving it to the downloader. CDN and
//! redirect destinations are checked independently by the egress proxy.
use std::fmt;
use url::Url;

pub const PLATFORMS: &str = "YouTube и Shorts, TikTok, Instagram и Reels, VK Видео и Клипы, \
RUTUBE, Дзен, ОК, X (Twitter), Facebook, Vimeo, Twitch, Reddit, Pinterest, \
Telegram (публичные посты), Likee, Coub, Dailymotion, Bilibili и другие";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    Missing,
    Unsupported,
    Invalid,
    Multiple,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "Пришлите ссылку на открытое видео.",
            Self::Unsupported => "Пока не поддерживаю этот сайт. Список площадок есть в /help.",
            Self::Invalid => {
                "Нужна прямая ссылка на страницу одного видео. Скопируйте её через «Поделиться»."
            }
            Self::Multiple => "Пришлите по одной ссылке в каждом сообщении.",
        })
    }
}

impl std::error::Error for LinkError {}

/// Accept a link on its own or inside a caption/share message. Do not scan
/// *inside* other URLs: their path or query may itself contain a trusted host.
pub fn extract(text: &str) -> Result<String, LinkError> {
    let mut found = None;
    for word in text.split_whitespace() {
        let token = word
            .trim_start_matches(['(', '[', '{', '<', '«', '„', '“', '"', '\'', '`', '🔗'])
            .trim_end_matches([
                ')', ']', '}', '>', '»', '”', '“', '"', '\'', '`', ',', '.', '!', ';', '…', '。',
            ]);
        let head = token.split(['/', '?', '#']).next().unwrap_or_default();
        let explicit = head.ends_with(':') && token.contains("://")
            || head.eq_ignore_ascii_case("https:")
            || head.eq_ignore_ascii_case("http:");
        if !explicit && (!head.contains('.') || !head.is_ascii() || !token.contains('/')) {
            continue;
        }
        let result = parse(token, explicit);
        // Ordinary prose may contain periods, version numbers and filenames.
        if !explicit && matches!(result, Err(LinkError::Unsupported)) {
            continue;
        }
        if found.replace(result).is_some() {
            return Err(LinkError::Multiple);
        }
    }
    found.unwrap_or(Err(LinkError::Missing))
}

fn parse(token: &str, explicit: bool) -> Result<String, LinkError> {
    let input = if explicit {
        token.to_owned()
    } else {
        format!("https://{token}")
    };
    let (scheme, rest) = input.split_once("://").ok_or(LinkError::Invalid)?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return Err(LinkError::Invalid);
    }
    // Reject even empty credentials and URL-parser rewrites such as encoded
    // hostnames, backslashes, extra slashes and non-ASCII domain lookalikes.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || !authority.is_ascii()
        || authority.contains(['@', '%'])
        || authority.ends_with(':')
        || input.contains('\\')
        || input.chars().any(char::is_control)
        || input.len() > 8192
    {
        return Err(LinkError::Invalid);
    }
    let mut url = Url::parse(&input).map_err(|_| LinkError::Invalid)?;
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err(LinkError::Invalid);
    }
    let host = url.domain().ok_or(LinkError::Unsupported)?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    // Pinterest shares use country subdomains, e.g. ru.pinterest.com.
    let localized_pin = host
        .strip_suffix(".pinterest.com")
        .is_some_and(|region| region.len() == 2 && region.bytes().all(|c| c.is_ascii_lowercase()));
    let host = if localized_pin { "pinterest.com" } else { host };
    let path = url.path().trim_matches('/');
    let first = path.split('/').next().unwrap_or_default();
    let starts = |prefix: &str| path.starts_with(prefix) && path.len() > prefix.len();
    let query = |key: &str| url.query_pairs().any(|(k, v)| k == key && !v.is_empty());
    let single = !path.is_empty() && !path.contains('/');
    // Only video/post routes, not search pages or general-purpose redirectors.
    // Leave video ID and availability validation to up-to-date extractors.
    let allowed = match host {
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            (path == "watch" && query("v"))
                || ["shorts/", "embed/", "live/", "clip/", "v/"]
                    .iter()
                    .any(|p| starts(p))
        }
        "youtu.be" | "vm.tiktok.com" | "vt.tiktok.com" | "fb.watch" | "pin.it" | "dai.ly"
        | "redd.it" | "b23.tv" | "v.douyin.com" | "xhslink.com" => single,
        "tiktok.com" | "m.tiktok.com" => {
            starts("t/")
                || starts("embed/")
                || (first.starts_with('@')
                    && (path.contains("/video/") || path.contains("/photo/")))
        }
        "instagram.com" | "m.instagram.com" => {
            matches!(first, "reel" | "reels" | "p" | "tv" | "stories" | "share")
                && path.contains('/')
                || path.contains("/reel/")
                || path.contains("/p/")
        }
        "vk.com" | "vk.ru" | "vkvideo.ru" | "m.vk.com" | "m.vk.ru" | "m.vkvideo.ru" => {
            let video = |s: &str| {
                ["video", "clip", "wall"].iter().any(|p| {
                    s.strip_prefix(p).is_some_and(|id| {
                        id.trim_start_matches('-')
                            .starts_with(|c: char| c.is_ascii_digit())
                            && id.contains('_')
                    })
                })
            };
            video(path)
                || (path == "video_ext.php" && query("oid") && query("id"))
                || url
                    .query_pairs()
                    .any(|(k, v)| matches!(&*k, "z" | "w") && video(&v))
        }
        "vkplay.live" | "live.vkplay.ru" | "live.vkvideo.ru" => path.contains("/record/"),
        "rutube.ru" => ["video/", "shorts/", "embed/", "play/embed/", "live/video/"]
            .iter()
            .any(|p| starts(p)),
        "dzen.ru" | "zen.yandex.ru" => {
            starts("video/watch/") || starts("watch/") || starts("media/") || starts("shorts/")
        }
        "ok.ru" | "m.ok.ru" | "mobile.ok.ru" | "odnoklassniki.ru" | "m.odnoklassniki.ru" => {
            starts("video/")
                || starts("videoembed/")
                || starts("live/")
                || (path == "dk" && query("st.mvId"))
        }
        "yandex.ru" => {
            starts("video/preview/")
                || (path == "video/preview" && query("filmId"))
                || (matches!(path, "portal/video" | "portal/efir" | "efir") && query("stream_id"))
        }
        "smotrim.ru" | "player.smotrim.ru" => starts("video/") || starts("iframe/video/"),
        "my.mail.ru" | "m.my.mail.ru" => starts("video/") || path.contains("/video/"),
        "x.com" | "twitter.com" | "mobile.twitter.com" | "mobile.x.com" | "m.twitter.com"
        | "m.x.com" => path.contains("/status/") || starts("statuses/") || starts("i/broadcasts/"),
        "facebook.com" | "m.facebook.com" | "web.facebook.com" => {
            starts("reel/")
                || starts("share/v/")
                || starts("share/r/")
                || path.contains("/videos/")
                || (matches!(path, "video.php" | "watch") && query("v"))
        }
        "vimeo.com" | "player.vimeo.com" => path
            .split('/')
            .any(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
        "twitch.tv" | "m.twitch.tv" => {
            starts("videos/") || starts("clip/") || path.contains("/clip/")
        }
        "clips.twitch.tv" => single || (path == "embed" && query("clip")),
        "kick.com" => path.contains("/videos/") || path.contains("/clips/") || query("clip"),
        "reddit.com" | "old.reddit.com" | "m.reddit.com" => {
            starts("comments/") || path.contains("/comments/") || path.contains("/s/")
        }
        "pinterest.com" | "pinterest.ru" | "pinterest.co.uk" | "pinterest.de" | "pinterest.fr"
        | "pinterest.es" | "pinterest.it" | "pinterest.ca" | "pinterest.jp"
        | "pinterest.com.au" => starts("pin/"),
        "telegram.me" | "t.me" => path.split_once('/').is_some_and(|(channel, id)| {
            !channel.is_empty()
                && channel != "c"
                && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
        }),
        "likee.video" => starts("v/") || path.contains("/video/"),
        "coub.com" => starts("view/") || starts("embed/") || starts("coubs/"),
        "dailymotion.com" => starts("video/") || starts("embed/video/"),
        "bilibili.com" | "m.bilibili.com" | "douyin.com" => starts("video/"),
        "xiaohongshu.com" => starts("explore/") || starts("discovery/item/"),
        "bsky.app" => starts("profile/") && path.contains("/post/"),
        "streamable.com" => single || starts("e/") || starts("s/"),
        "loom.com" => starts("share/") || starts("embed/"),
        "snapchat.com" => starts("spotlight/"),
        "linkedin.com" => starts("posts/") || starts("feed/update/urn:li:activity:"),
        "ted.com" => starts("talks/"),
        "nicovideo.jp" | "sp.nicovideo.jp" => starts("watch/"),
        "9gag.com" => starts("gag/"),
        "rumble.com" => starts("embed/") || (single && path.starts_with('v')),
        _ => return Err(LinkError::Unsupported),
    };
    if !allowed {
        return Err(LinkError::Invalid);
    }
    // Some extractors only match the canonical desktop hostname.
    let canonical = match host {
        "m.tiktok.com" | "tiktok.com" => Some("www.tiktok.com"),
        "m.instagram.com" => Some("www.instagram.com"),
        "m.bilibili.com" => Some("www.bilibili.com"),
        "telegram.me" => Some("t.me"),
        "pinterest.com" if localized_pin => Some("www.pinterest.com"),
        "rutube.ru" | "dzen.ru" | "vk.com" | "vk.ru" | "vkvideo.ru" | "coub.com" | "t.me" => {
            Some(host)
        }
        _ => None,
    };
    let replacement = path.strip_prefix("shorts/").and_then(|id| match host {
        "rutube.ru" if id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) => {
            Some(format!("/video/{id}/"))
        }
        "dzen.ru" if id.bytes().all(|c| c.is_ascii_alphanumeric()) => {
            Some(format!("/video/watch/{id}"))
        }
        _ => None,
    });
    if let Some(domain) = canonical.map(str::to_owned) {
        url.set_host(Some(&domain))
            .map_err(|_| LinkError::Invalid)?;
    }
    if let Some(path) = replacement {
        url.set_path(&path);
    }
    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_from_shared_text_and_preserves_query() {
        assert_eq!(
            extract(
                "Смотри выпуск 1.2 видео.mp4\n«HTTPS://YouTube.COM:443/watch?v=abc&list=PL42&t=2s»!"
            )
            .unwrap(),
            "https://youtube.com/watch?v=abc&list=PL42&t=2s"
        );
        assert_eq!(
            extract("🔗(youtu.be/jNQXAC9IVRw?si=123).").unwrap(),
            "https://youtu.be/jNQXAC9IVRw?si=123"
        );
        assert_eq!(
            extract("tiktok.com/@author/video/1234").unwrap(),
            "https://www.tiktok.com/@author/video/1234"
        );
        assert_eq!(
            extract("https://ru.pinterest.com/pin/1234/").unwrap(),
            "https://www.pinterest.com/pin/1234/"
        );
        assert_eq!(
            extract("http://telegram.me/news/123").unwrap(),
            "http://t.me/news/123"
        );
    }

    #[test]
    fn normalizes_vertical_video_pages() {
        assert_eq!(
            extract("https://rutube.ru/shorts/3eac3b4561676c17df9132a9a1e62e3e/").unwrap(),
            "https://rutube.ru/video/3eac3b4561676c17df9132a9a1e62e3e/"
        );
        assert_eq!(
            extract("https://dzen.ru/shorts/641ac75d4124d0146c96ce00").unwrap(),
            "https://dzen.ru/video/watch/641ac75d4124d0146c96ce00"
        );
    }

    #[test]
    fn accepts_platform_pages_and_short_links() {
        for url in [
            "https://youtube.com/shorts/abc",
            "https://music.youtube.com/watch?v=abc",
            "https://www.tiktok.com/@author/photo/1234",
            "https://vm.tiktok.com/ABC/",
            "https://vt.tiktok.com/ABC/",
            "https://www.instagram.com/reel/ABC/",
            "https://vkvideo.ru/video-77521_162222515",
            "https://m.vk.com/clip-77521_162222515",
            "https://vk.com/videos-77521?z=video-77521_162222515%2Fclub77521",
            "https://vk.ru/video_ext.php?oid=-1&id=123",
            "https://rutube.ru/video/3eac3b4561676c17df9132a9a1e62e3e/",
            "https://dzen.ru/video/watch/abcdef",
            "https://ok.ru/video/1484130554189",
            "https://x.com/author/status/123456",
            "https://www.facebook.com/watch/?v=123",
            "https://vimeo.com/56015672",
            "https://clips.twitch.tv/FaintLightGullWholeWheat",
            "https://www.reddit.com/r/videos/comments/6rrwyj/that_small_heart_attack/",
            "https://pin.it/xyz",
            "https://www.pinterest.com/pin/664281013778109217/",
            "https://t.me/author/1234",
            "https://coub.com/view/5u5n1",
            "https://www.dailymotion.com/video/x5kesuj",
            "https://www.bilibili.com/video/BV13x41117TL",
            "https://streamable.com/dnd1",
            "https://www.loom.com/share/0123456789abcdef0123456789abcdef",
        ] {
            assert_eq!(extract(url).as_deref(), Ok(url), "{url}");
        }
    }

    #[test]
    fn rejects_bad_authority_schemes_and_redirectors() {
        for text in [
            "https://youtube.com.example.org/watch?v=abc",
            "https://subdomain.youtube.com/watch?v=abc",
            "https://youtube.com./watch?v=abc",
            "https://notyoutube.com/watch?v=abc",
            "https://yоutube.com/watch?v=abc", // Cyrillic о
            "https://%79outube.com/watch?v=abc",
            "https://youtube.com@evil.example/watch?v=abc",
            "https://user:@youtube.com/watch?v=abc",
            "https://@youtube.com/watch?v=abc",
            "https://youtube.com:8080/watch?v=abc",
            "https://youtube.com:80/watch?v=abc",
            "http://127.1/watch?v=abc",
            "http://[::1]/watch?v=abc",
            "file:///etc/passwd",
            "ftp://youtube.com/watch?v=abc",
            "javascript:https://youtu.be/abc",
            "https://youtube.com\\@127.0.0.1/watch?v=abc",
            "https:///youtube.com/watch?v=abc",
            "https://youtube.com/redirect?q=https://youtu.be/abc",
            "https://vk.com/away.php?to=https://127.0.0.1",
            "https://example.org/?url=https://youtu.be/abc",
            "ytsearch:some_search",
            "--exec=echo",
            "https://youtube.com/playlist?list=abc",
            "https://t.me/c/123/456",
        ] {
            assert!(extract(text).is_err(), "{text}");
        }
    }

    #[test]
    fn distinguishes_invalid_missing_unknown_and_multiple() {
        assert_eq!(extract("Классное видео!"), Err(LinkError::Missing));
        assert_eq!(
            extract("https://example.org/path"),
            Err(LinkError::Unsupported)
        );
        assert_eq!(
            extract("https://youtube.com/watch"),
            Err(LinkError::Invalid)
        );
        assert_eq!(
            extract("youtu.be/abc\nhttps://youtu.be/def"),
            Err(LinkError::Multiple)
        );
        assert!(extract(&format!("https://youtu.be/{}", "a".repeat(8192))).is_err());
    }
}
