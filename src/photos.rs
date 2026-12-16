//! Photo-only fallbacks for public posts that have no downloadable video.
//! No cookies or credentials. All metadata requests use the same local proxy
//! as yt-dlp, and only platform CDN URLs can be handed to the Bot API.
use crate::links;
use reqwest::{Client, RequestBuilder, redirect::Policy};
use scraper::{Html, Selector};
use serde_json::Value;
use std::time::Duration;
use url::Url;

pub struct Gallery {
    pub images: Vec<String>,
    pub title: String,
    pub animated: bool,
}

const MAX_IMAGES: usize = 30;
const MAX_PAGE: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Platform {
    Tiktok,
    Pinterest,
    Instagram,
    Twitter,
}

fn platform(url: &Url) -> Option<Platform> {
    let host = url.domain()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    match host {
        "tiktok.com" | "vm.tiktok.com" | "vt.tiktok.com" => Some(Platform::Tiktok),
        "instagram.com" => Some(Platform::Instagram),
        "twitter.com" | "x.com" | "mobile.twitter.com" | "mobile.x.com" | "m.twitter.com"
        | "m.x.com" => Some(Platform::Twitter),
        // The exact country domains have already been checked by links::extract.
        h if h == "pin.it" || h.starts_with("pinterest.") => Some(Platform::Pinterest),
        _ => None,
    }
}

fn cdn(raw: &str, site: Platform) -> Option<Url> {
    let authority = raw
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?;
    if raw.len() > 8192
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || !authority.is_ascii()
        || authority.contains(['%', '@', ':'])
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let host = url.domain()?;
    let path = url.path();
    if path == "/" || url.fragment().is_some() {
        return None;
    }
    let valid = match site {
        Platform::Tiktok => [
            ".tiktokcdn.com",
            ".tiktokcdn-us.com",
            ".tiktokcdn-eu.com",
            ".ibytedtos.com",
            ".byteoversea.com",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix)),
        Platform::Instagram => host.ends_with(".cdninstagram.com") || host.ends_with(".fbcdn.net"),
        Platform::Pinterest => {
            host == "i.pinimg.com"
                && !path.contains("facebook_share_image")
                && !path.starts_with("/images/")
        }
        Platform::Twitter => {
            (host == "pbs.twimg.com" && path.starts_with("/media/"))
                || (host == "video.twimg.com"
                    && path.starts_with("/tweet_video/")
                    && path.ends_with(".mp4"))
        }
    };
    valid.then_some(url)
}

fn gallery<'a>(
    site: Platform,
    urls: impl IntoIterator<Item = &'a str>,
    title: &str,
) -> Option<Gallery> {
    let mut images = Vec::new();
    let mut animated = false;
    for raw in urls {
        let Some(url) = cdn(raw, site) else { continue };
        if !images.iter().any(|u| u == url.as_str()) {
            if images.is_empty() {
                animated = url.path().to_ascii_lowercase().ends_with(".gif")
                    || url.domain() == Some("video.twimg.com");
            }
            images.push(String::from(url));
        }
        if images.len() == MAX_IMAGES {
            break;
        }
    }
    if images.is_empty() {
        return None;
    }
    let title = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(350)
        .collect();
    Some(Gallery {
        animated: animated && images.len() == 1,
        title,
        images,
    })
}

async fn body(request: RequestBuilder) -> Option<Vec<u8>> {
    let mut response = request.send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|s| s > MAX_PAGE as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_PAGE - buf.len() {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

fn tiktok(data: &Value) -> Option<Gallery> {
    if data["code"].as_i64()? != 0 {
        return None;
    }
    let info = &data["data"];
    let urls = info["images"].as_array()?.iter().filter_map(Value::as_str);
    gallery(
        Platform::Tiktok,
        urls,
        info["title"].as_str().unwrap_or_default(),
    )
}

fn twitter(data: &Value) -> Option<Gallery> {
    let tweet = &data["tweet"];
    let title = tweet["text"].as_str().unwrap_or_default();
    let media = &tweet["media"];
    if let Some(photos) = media["photos"].as_array() {
        let urls = photos.iter().filter_map(|p| p["url"].as_str());
        if let Some(result) = gallery(Platform::Twitter, urls, title) {
            return Some(result);
        }
    }
    let gif = media["videos"]
        .as_array()?
        .iter()
        .find(|v| matches!(v["type"].as_str(), Some("gif" | "animated_gif")))?;
    gallery(Platform::Twitter, [gif["url"].as_str()?], title).filter(|g| g.animated)
}

fn pinterest(html: &str) -> Option<Gallery> {
    // Pinterest often omits og:video even on clips. Do not send the poster
    // image as a successful download when the video itself failed.
    if html.contains(r#""video_list":{"#)
        || html.contains(r#""videoUrls":["https:"#)
        || (html.contains(".pinimg.com/videos/") && html.contains(".mp4"))
        || (html.contains(r#""contentUrl""#) && html.contains(".mp4"))
    {
        return None;
    }
    let doc = Html::parse_document(html);
    let select = Selector::parse("meta").ok()?;
    let mut image = None;
    let mut title = "";
    for tag in doc.select(&select) {
        let Some(content) = tag.attr("content") else {
            continue;
        };
        match tag.attr("property").or_else(|| tag.attr("name")) {
            Some("og:image" | "og:image:secure_url") => image = Some(content),
            Some("og:title") => title = content.split(" | ").next().unwrap_or_default(),
            Some("og:video" | "og:video:url" | "og:video:secure_url") if !content.is_empty() => {
                return None;
            }
            _ => {}
        }
    }
    let original = cdn(image?, Platform::Pinterest)?;
    // Only switch to an original explicitly present in this pin. Its suffix
    // may be GIF even when the preview image is JPEG.
    let (_, rest) = original.path().trim_start_matches('/').split_once('/')?;
    let (stem, _) = rest.rsplit_once('.')?;
    let base = format!("https://i.pinimg.com/originals/{stem}.");
    let chosen = ["gif", "jpg", "jpeg", "png", "webp"]
        .iter()
        .map(|ext| format!("{base}{ext}"))
        .find(|candidate| html.contains(candidate))
        .unwrap_or_else(|| original.into());
    gallery(Platform::Pinterest, [chosen.as_str()], title)
}

// GraphQL and the web API use different shapes. Scope the carousel to the
// requested shortcode so recommendations and profile pictures can't leak in.
fn carousel<'a>(data: &'a Value, code: &str) -> Option<Vec<&'a str>> {
    match data {
        Value::Array(values) => values.iter().find_map(|v| carousel(v, code)),
        Value::Object(map) => {
            if data["shortcode"].as_str() == Some(code) || data["code"].as_str() == Some(code) {
                if let Some(edges) = data
                    .pointer("/edge_sidecar_to_children/edges")
                    .and_then(Value::as_array)
                {
                    return Some(
                        edges
                            .iter()
                            .filter(|v| v["node"]["is_video"] != true)
                            .filter_map(|v| v["node"]["display_url"].as_str())
                            .take(MAX_IMAGES)
                            .collect(),
                    );
                }
                if let Some(items) = data["carousel_media"].as_array() {
                    return Some(
                        items
                            .iter()
                            .filter(|v| v["media_type"] != 2 && v["video_versions"].is_null())
                            .filter_map(|v| {
                                v.pointer("/image_versions2/candidates/0/url")?.as_str()
                            })
                            .take(MAX_IMAGES)
                            .collect(),
                    );
                }
            }
            map.values().find_map(|v| carousel(v, code))
        }
        _ => None,
    }
}

fn instagram(html: &str, code: &str) -> Option<Gallery> {
    let doc = Html::parse_document(html);
    for script in doc.select(&Selector::parse("script[type='application/json']").ok()?) {
        let json = script.text().collect::<String>();
        if !json.contains("carousel_media") && !json.contains("edge_sidecar_to_children") {
            continue;
        }
        if let Ok(data) = serde_json::from_str::<Value>(&json)
            && let Some(urls) = carousel(&data, code)
            && let Some(result) = gallery(Platform::Instagram, urls, "")
        {
            return Some(result);
        }
    }
    if doc.select(&Selector::parse("video").ok()?).next().is_some()
        || html.contains("\"video_url\":\"")
        || html.contains(r#"\"video_url\":\""#)
    {
        return None;
    }
    let selector = Selector::parse("img.EmbeddedMediaImage").ok()?;
    let urls = doc.select(&selector).filter_map(|img| img.attr("src"));
    gallery(Platform::Instagram, urls, "")
}

fn path_id<'a>(url: &'a Url, prefixes: &[&str]) -> Option<&'a str> {
    let mut parts = url.path_segments()?;
    parts.find(|s| prefixes.contains(s))?;
    parts.next().filter(|s| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    })
}

async fn fetch(mut url: Url, proxy: &str) -> Option<Gallery> {
    let site = platform(&url)?;
    url.set_scheme("https").ok()?;
    // Do not share tracking IDs, referral parameters or access keys.
    url.set_query(None);
    url.set_fragment(None);
    let client = Client::builder()
        .proxy(reqwest::Proxy::all(proxy).ok()?)
        .https_only(true)
        .redirect(Policy::custom(move |attempt| {
            let next = attempt.url();
            let pin = site == Platform::Pinterest
                && platform(next) == Some(site)
                && links::extract(next.as_str()).is_ok();
            if attempt.previous().len() < 5
                && next.scheme() == "https"
                && (pin
                    || attempt
                        .previous()
                        .first()
                        .is_some_and(|start| start.origin() == next.origin()))
                && next.username().is_empty()
                && next.password().is_none()
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .referer(false)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .user_agent("Mozilla/5.0 (compatible; DrelVideo/1.0)")
        .build()
        .ok()?;
    match site {
        Platform::Tiktok => {
            let request = client
                .post("https://www.tikwm.com/api/")
                .form(&[("url", url.as_str()), ("hd", "1")]);
            tiktok(&serde_json::from_slice(&body(request).await?).ok()?)
        }
        Platform::Twitter => {
            let id = path_id(&url, &["status", "statuses"])?;
            if !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let request = client.get(format!("https://api.fxtwitter.com/status/{id}"));
            twitter(&serde_json::from_slice(&body(request).await?).ok()?)
        }
        Platform::Pinterest => {
            let page = String::from_utf8(body(client.get(url)).await?).ok()?;
            tokio::task::spawn_blocking(move || pinterest(&page))
                .await
                .ok()?
        }
        Platform::Instagram => {
            let code = path_id(&url, &["p", "reel", "reels", "tv"])?.to_owned();
            let request = client.get(format!(
                "https://www.instagram.com/p/{code}/embed/captioned/"
            ));
            let page = String::from_utf8(body(request).await?).ok()?;
            tokio::task::spawn_blocking(move || instagram(&page, &code))
                .await
                .ok()?
        }
    }
}

pub async fn extract(url: &str, proxy: &str) -> Option<Gallery> {
    let url = Url::parse(&links::extract(url).ok()?).ok()?;
    tokio::time::timeout(Duration::from_secs(15), fetch(url, proxy))
        .await
        .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_credentials_odd_ports_and_cdn_lookalikes() {
        for url in [
            "http://i.pinimg.com/originals/one.jpg",
            "https://i.pinimg.com.evil.example/originals/one.jpg",
            "https://user@i.pinimg.com/originals/one.jpg",
            "https://i.pinimg.com:123/originals/one.jpg",
            "https://i.pinimg.com/images/unavailable.jpg",
            "https://127.0.0.1/originals/one.jpg",
            "https://%69.pinimg.com/originals/one.jpg",
        ] {
            assert!(cdn(url, Platform::Pinterest).is_none());
        }
        assert!(cdn("https://evilcdninstagram.com/x.jpg", Platform::Instagram).is_none());
        assert!(
            cdn(
                "https://evil.tiktokcdn.com.example.com/x.jpg",
                Platform::Tiktok
            )
            .is_none()
        );
        assert!(
            cdn(
                "https://pbs.twimg.com/profile_images/x.jpg",
                Platform::Twitter
            )
            .is_none()
        );
    }

    #[test]
    fn parses_pinterest_original_and_ignores_video_covers() {
        let html = r#"<meta content="Фото &amp; GIF | Pinterest" property="og:title">
        <meta property='og:image' content='https://i.pinimg.com/736x/aa/bb/pic.jpg'>
        <script>{"img":"https://i.pinimg.com/originals/aa/bb/pic.gif"}</script>"#;
        let result = pinterest(html).unwrap();
        assert_eq!(
            result.images,
            ["https://i.pinimg.com/originals/aa/bb/pic.gif"]
        );
        assert_eq!(result.title, "Фото & GIF");
        assert!(result.animated);
        let video =
            format!(r#"{html}<meta property="og:video" content="https://v.pinimg.com/clip.mp4">"#);
        assert!(pinterest(&video).is_none());
        let video_json = r#"<script>{"videos":{"video_list":{"V_720P":{"url":"https://v.pinimg.com/clip.mp4"}}}}</script>"#;
        assert!(pinterest(&format!("{html}{video_json}")).is_none());
    }

    #[test]
    fn parses_only_requested_instagram_carousel() {
        let html = r#"<script type="application/json">
        {"items":[
          {"code":"other","carousel_media":[{"image_versions2":{"candidates":[{"url":"https://a.cdninstagram.com/other.jpg"}]}}]},
          {"shortcode":"wanted","edge_sidecar_to_children":{"edges":[
            {"node":{"display_url":"https://a.cdninstagram.com/1.jpg"}},
            {"node":{"display_url":"https://a.cdninstagram.com/video-cover.jpg","is_video":true}},
            {"node":{"display_url":"https://a.fbcdn.net/2.jpg"}}
          ]}}
        ]}</script>"#;
        let result = instagram(html, "wanted").unwrap();
        assert_eq!(
            result.images,
            [
                "https://a.cdninstagram.com/1.jpg",
                "https://a.fbcdn.net/2.jpg"
            ]
        );
        assert!(instagram(html, "unknown").is_none());
        let img = r#"<img src="https://a.cdninstagram.com/p.jpg?a=b&amp;c=d" class="EmbeddedMediaImage">"#;
        assert_eq!(
            instagram(img, "x").unwrap().images[0],
            "https://a.cdninstagram.com/p.jpg?a=b&c=d"
        );
    }

    #[test]
    fn twitter_and_tiktok_filter_and_limit_images() {
        let result = twitter(&json!({"tweet":{"media":{"photos":[
            {"url":"https://pbs.twimg.com/media/test.jpg"},
            {"url":"https://pbs.twimg.com/media/test.jpg"},
            {"url":"https://not.twimg.com/media/test.jpg"}
        ]}}}))
        .unwrap();
        assert_eq!(result.images, ["https://pbs.twimg.com/media/test.jpg"]);
        assert!(!result.animated);
        let gif = twitter(&json!({"tweet":{"media":{"videos":[
            {"type":"gif","url":"https://video.twimg.com/tweet_video/funny.mp4"}
        ]}}}))
        .unwrap();
        assert!(gif.animated);
        let images = (0..100)
            .map(|id| format!("https://p16-sign.tiktokcdn.com/{id}.jpeg"))
            .collect::<Vec<_>>();
        let result = tiktok(&json!({"code":0,"data":{"images":images}})).unwrap();
        assert_eq!(result.images.len(), MAX_IMAGES);
        assert!(tiktok(&json!({"code":-1,"data":{"images":images}})).is_none());
    }
}
