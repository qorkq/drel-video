//! Fast inline answers and deferred conversion for chosen_inline_result.
//! Never send local files via editMessageMedia. Telegram requires a file_id
//! (or public URL) when the message was posted by an inline query.
use crate::{App, flags::Flags, links, media, photos, ui};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use url::Url;

const DIRECT_LIMIT: u64 = 20_000_000;
const COVER: &str = "https://raw.githubusercontent.com/qorkq/drel-video/main/assets/cover.jpg";

fn short_link(db: &Connection, url: &str) -> Result<i64> {
    if let Some(id) = db
        .query_row("SELECT id FROM links WHERE url=?1 LIMIT 1", [url], |r| {
            r.get(0)
        })
        .optional()?
    {
        return Ok(id);
    }
    db.execute("INSERT INTO links(url) VALUES (?1)", [url])?;
    Ok(db.last_insert_rowid())
}

fn article(id: &str, title: &str, description: &str, text: &str, markup: Value) -> Value {
    json!({"type":"article","id":id,"title":title,"description":description,
        "input_message_content":{"message_text":text,"link_preview_options":{"is_disabled":true}},
        "reply_markup":markup})
}

fn open_bot(username: &str, id: i64) -> Value {
    json!({"inline_keyboard":[[{"text":"Открыть в боте","url":format!("https://t.me/{username}?start=l_{id}")}]]})
}

fn fallback(username: &str, id: i64, platform: &str) -> Value {
    article(
        "open",
        &format!("{platform} · открыть в боте"),
        "Получить файл в личном чате",
        &format!("Скачать видео с {platform} можно в личном чате с ботом."),
        open_bot(username, id),
    )
}

async fn answer(
    app: &App,
    iq: &Value,
    results: Vec<Value>,
    button: Option<(&str, &str)>,
    seconds: i64,
) -> Result<()> {
    let mut args = json!({"inline_query_id":iq["id"],"results":results,"cache_time":seconds,"is_personal":true});
    if let Some((label, param)) = button {
        args["button"] = json!({"text":label,"start_parameter":param});
    }
    app.api.call("answerInlineQuery", args).await?;
    Ok(())
}

// The CDN addresses come from untrusted page metadata. Never expose a bare
// IP, credentials, nonstandard ports or arbitrary hosts as Telegram fetches.
fn cdn(raw: &str) -> Option<&str> {
    const DOMAINS: &[&str] = &[
        "twimg.com",
        "tiktokcdn.com",
        "tiktokcdn-us.com",
        "tiktokcdn-eu.com",
        "ibytedtos.com",
        "cdninstagram.com",
        "fbcdn.net",
        "pinimg.com",
        "vimeocdn.com",
        "vkuser.net",
        "vk-cdn.net",
        "userapi.com",
        "okcdn.ru",
        "mycdn.me",
        "redditmedia.com",
        "redd.it",
        "twitchcdn.net",
        "ttvnw.net",
        "dmcdn.net",
        "streamable.com",
        "coub.com",
        "rutube.ru",
        "telegram-cdn.org",
    ];
    if raw.len() > 4096
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let authority = raw
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?;
    if authority.contains(['@', '%', ':']) || !authority.is_ascii() {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    let host = parsed.domain()?;
    if parsed.path() == "/" || parsed.fragment().is_some() {
        return None;
    }
    DOMAINS
        .iter()
        .any(|&suffix| {
            host == suffix || host.strip_suffix(suffix).is_some_and(|s| s.ends_with('.'))
        })
        .then_some(raw)
}

fn direct(metadata: &Value, url: &str, platform: &str) -> Option<Value> {
    let (format, source, bytes) = metadata["formats"]
        .as_array()?
        .iter()
        .filter_map(|f| {
            let bytes = f["filesize"].as_u64()?;
            if !(1..=DIRECT_LIMIT).contains(&bytes)
                || f["ext"] != "mp4"
                || f["protocol"] != "https"
                || f["vcodec"] == "none"
                || f["acodec"] == "none"
                || f["acodec"].is_null()
                || f["vcodec"].is_null()
            {
                return None;
            }
            Some((f, cdn(f["url"].as_str()?)?, bytes))
        })
        .max_by_key(|(f, _, _)| f["height"].as_u64().unwrap_or_default())?;
    let title = metadata["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(platform)
        .chars()
        .take(64)
        .collect::<String>();
    let thumb = metadata["thumbnail"]
        .as_str()
        .and_then(cdn)
        .unwrap_or(COVER);
    let mut result = json!({"type":"video","id":"direct","video_url":source,"mime_type":"video/mp4",
        "thumbnail_url":thumb,"title":title,"description":format!("{platform} · {:.1} МБ",bytes as f64/1e6),
        "reply_markup":ui::source(url)});
    for key in ["width", "height"] {
        if let Some(dim) = format[key].as_u64().filter(|n| *n > 0 && *n < 16384) {
            result[format!("video_{key}")] = json!(dim);
        }
    }
    Some(result)
}

fn gallery_results(gallery: photos::Gallery, url: &str) -> Vec<Value> {
    let mut results = vec![];
    for (i, image) in gallery.images.iter().take(10).enumerate() {
        let mut item = if gallery.animated {
            if image
                .split('?')
                .next()
                .is_some_and(|path| path.ends_with(".mp4"))
            {
                json!({"type":"mpeg4_gif","mpeg4_url":image,"thumbnail_url":COVER})
            } else {
                json!({"type":"gif","gif_url":image,"thumbnail_url":COVER})
            }
        } else {
            json!({"type":"photo","photo_url":image,"thumbnail_url":image})
        };
        item["id"] = json!(format!("photo:{i}"));
        item["reply_markup"] = ui::source(url);
        if i == 0 && !gallery.title.is_empty() {
            item["caption"] = json!(gallery.title.chars().take(500).collect::<String>());
        }
        results.push(item);
    }
    results
}

async fn quick_results(app: &App, url: &str, platform: &str) -> Vec<Value> {
    let Ok(_permit) = app.probes.try_acquire() else {
        return vec![];
    };
    let proxy = app.proxy.url();
    let result = timeout(Duration::from_secs(4), async {
        if let Ok(data) = media::metadata(url, proxy, Duration::from_secs(3)).await
            && let Some(mp4) = direct(&data, url, platform)
        {
            return vec![mp4];
        }
        photos::extract(url, proxy)
            .await
            .map(|g| gallery_results(g, url))
            .unwrap_or_default()
    })
    .await;
    result.unwrap_or_default()
}

fn parse_query(raw: &str) -> Result<(String, Flags), &'static str> {
    let (text, flags) = crate::flags::parse(raw)?;
    let url = links::extract(text).map_err(|_| "Как работает inline-режим")?;
    Ok((url, flags))
}

pub async fn query(app: &App, iq: &Value) -> Result<()> {
    let Some(uid) = iq["from"]["id"].as_i64() else {
        return Ok(());
    };
    if app.banned(uid)? || (!app.is_admin(uid) && !app.hit(&format!("iq:{uid}"), 20, 10)?) {
        return answer(app, iq, vec![], None, 1).await;
    }
    let username = &app.username;
    if !matches!(
        timeout(Duration::from_secs(3), app.allowed(uid)).await,
        Ok(Ok(true))
    ) {
        let kb = json!({"inline_keyboard":[
            [{"text":"Подписаться","url":format!("https://t.me/{}",app.channel().trim_start_matches('@'))}],
            [{"text":"Проверить подписку","url":format!("https://t.me/{username}?start=sub")}]
        ]});
        let gate = article(
            "sub",
            "Требуется подписка на канал",
            "Откройте бота для проверки",
            "Подпишитесь на канал и проверьте подписку в личном чате с ботом.",
            kb,
        );
        return answer(app, iq, vec![gate], Some(("Проверить подписку", "sub")), 1).await;
    }
    let raw = iq["query"].as_str().unwrap_or_default();
    let (url, flags) = match parse_query(raw) {
        Ok(parsed) => parsed,
        Err(description) => {
            let kb = json!({"inline_keyboard":[[{"text":"Открыть бота","url":format!("https://t.me/{username}")},
                {"text":"Попробовать","switch_inline_query_current_chat":""}]]});
            let help = article(
                "help",
                "Вставьте ссылку на видео",
                description,
                &ui::guide(username),
                kb,
            );
            return answer(app, iq, vec![help], Some(("Открыть бота", "inline")), 5).await;
        }
    };
    if !app.is_admin(uid) && !app.hit(&format!("iq_link:{uid}"), 12, 60)? {
        return answer(app, iq, vec![], Some(("Открыть бота", "inline")), 2).await;
    }
    // Both the choice and the private-chat fallback must preserve the options.
    // Keep the clean page URL for links displayed to the user and for yt-dlp.
    let request = flags.query(&url);
    let key = flags.key(&url);
    let plain = flags == Flags::default();
    let id = short_link(&app.db.lock().unwrap(), &request)?;
    let param = format!("l_{id}");
    let platform = ui::platform(&url);
    let button = Some(("Открыть в боте", param.as_str()));
    let mut results = vec![];
    let cached = app.cache_get(&key)?;
    if let Some(file) = cached.as_deref() {
        let label = if plain { "видео" } else { flags.label() };
        results.push(json!({"type":"video","id":"cached","video_file_id":file,
            "title":format!("{platform} · {label}"),"description":"Готово к отправке","reply_markup":ui::source(&url)}));
    } else {
        let deferred = app.setting("inline_fb")?.as_deref() == Some("1");
        // A direct CDN URL or gallery cannot apply the requested translation.
        if plain && platform != "YouTube" && !deferred {
            results = quick_results(app, &url, &platform).await;
        } else if deferred {
            let choice = issue(&app.db.lock().unwrap(), uid, &request)?;
            let label = if plain {
                "скачать видео"
            } else {
                flags.label()
            };
            results.push(article(
                &choice,
                &format!("{platform} · {label}"),
                "Подготовлю MP4 и отправлю в этот чат после выбора",
                "⏳ Готовлю видео…",
                ui::source(&url),
            ));
            if plain
                && matches!(
                    platform.as_str(),
                    "Pinterest" | "X" | "TikTok" | "Instagram"
                )
                && let Ok(_permit) = app.probes.try_acquire()
                && let Ok(Some(gallery)) = timeout(
                    Duration::from_secs(2),
                    photos::extract(&url, app.proxy.url()),
                )
                .await
            {
                results = gallery_results(gallery, &url);
            }
        }
    }
    let backup = fallback(username, id, &platform);
    if results.is_empty() {
        return answer(app, iq, vec![backup], button, 3).await;
    }
    if let Err(e) = answer(app, iq, results, button, 10).await {
        if !e
            .downcast_ref::<crate::api::TelegramError>()
            .is_some_and(|e| e.code == 400)
        {
            return Err(e);
        }
        if let Some(file) = cached {
            app.db.lock().unwrap().execute(
                "DELETE FROM media_cache WHERE url=?1 AND file_id=?2",
                params![key, file],
            )?;
        }
        answer(app, iq, vec![backup], button, 2).await?;
    }
    Ok(())
}

// A choice is personal even if a Telegram client resubmits an old search.
// Keep a short validity window so selecting the same cached result twice works.
fn issue(db: &Connection, uid: i64, url: &str) -> Result<String> {
    let choice = format!("get:{}", uuid::Uuid::new_v4().simple());
    db.execute("DELETE FROM choices WHERE expires<unixepoch()", [])?;
    db.execute(
        "INSERT INTO choices(id,user_id,url,expires) VALUES (?1,?2,?3,unixepoch()+600)",
        params![choice, uid, url],
    )?;
    Ok(choice)
}

fn selected(db: &Connection, cr: &Value) -> Result<Option<(i64, String, Flags)>> {
    let Some(choice) = cr["result_id"].as_str().filter(|s| s.starts_with("get:")) else {
        return Ok(None);
    };
    let Some(uid) = cr["from"]["id"].as_i64() else {
        return Ok(None);
    };
    let Ok((url, flags)) = parse_query(cr["query"].as_str().unwrap_or_default()) else {
        return Ok(None);
    };
    let id: Option<i64> = db
        .query_row(
            "SELECT l.id FROM choices c JOIN links l ON l.url=c.url
         WHERE c.id=?1 AND c.user_id=?2 AND c.url=?3 AND c.expires>=unixepoch() LIMIT 1",
            params![choice, uid, flags.query(&url)],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id.map(|id| (id, url, flags)))
}

async fn status(app: &App, imid: &str, text: &str, kb: Value) {
    let _=app.api.call("editMessageText",json!({
        "inline_message_id":imid,"text":text,"reply_markup":kb,"link_preview_options":{"is_disabled":true},
    })).await;
}

async fn upload(app: &App, url: &str, imid: &str, video: &media::Video) -> Result<String> {
    status(
        app,
        imid,
        &format!("📤 Загружаю в Telegram · {:.1} МБ", video.size as f64 / 1e6),
        ui::source(url),
    )
    .await;
    let sent=app.api.upload("sendVideo",json!({
        "chat_id":app.storage,"width":video.width,"height":video.height,"duration":video.duration,
        "supports_streaming":true,"disable_notification":true,
    }),"video",&video.path,"video.mp4","video/mp4").await?;
    // Always delete the temporary post, even when Telegram returned no file_id.
    if let Some(mid) = sent["message_id"].as_i64() {
        let _ = app
            .api
            .call(
                "deleteMessage",
                json!({"chat_id":app.storage,"message_id":mid}),
            )
            .await;
    }
    let file = sent["video"]["file_id"]
        .as_str()
        .context("Нет file_id видео")?;
    Ok(file.to_owned())
}

async fn deliver(app: &App, uid: i64, imid: &str, url: &str, id: i64, flags: Flags) -> Result<()> {
    use crate::jobs::{Denied, Kind, Request};
    let kb = || open_bot(&app.username, id);
    let req = Request {
        chat: 0,
        reply: 0,
        card: None,
        uid,
        url: url.to_owned(),
        kind: if flags == Flags::default() {
            Kind::Video(1080, None)
        } else {
            Kind::Russian(flags)
        },
    };
    let (_lease, cancel) = match app.reserve(&req)? {
        Ok(job) => job,
        Err(reason) => {
            let reason = match reason {
                Denied::Busy => {
                    "Уже идёт другая загрузка. Дождитесь её или отмените через /cancel в боте."
                }
                Denied::Daily => "Достигнут суточный лимит загрузок.",
                Denied::Full => "Все места заняты. Попробуйте позже или откройте ссылку в боте.",
            };
            status(app, imid, reason, kb()).await;
            return Ok(());
        }
    };
    let platform = ui::platform(url);
    let key = flags.key(url);
    let file = if let Some(file) = app.cache_get(&key)? {
        file
    } else {
        let Ok(_slot) = app.slots.try_acquire() else {
            status(
                app,
                imid,
                "Сейчас все места заняты. В личном чате можно встать в очередь.",
                kb(),
            )
            .await;
            return Ok(());
        };
        let progress = if flags == Flags::default() {
            format!("📥 Скачиваю видео · {platform}")
        } else {
            format!(
                "⏳ {} · Обработка может занять несколько минут.",
                flags.label()
            )
        };
        status(app, imid, &progress, ui::source(url)).await;
        let prepare = async {
            let proxy = app.proxy.url();
            if flags == Flags::default() {
                media::download(url, proxy, crate::MAX_VIDEO_BYTES, crate::JOB_TIMEOUT, 1080).await
            } else {
                media::russian(url, proxy, crate::MAX_VIDEO_BYTES, flags).await
            }
        };
        let video = tokio::select! {
            biased;
            _=cancel.cancelled()=>{
                status(app,imid,"Загрузка отменена.",kb()).await;
                return Ok(())
            }
            result=prepare=>result?,
        };
        if app.banned(uid)? {
            return Ok(());
        }
        // Finish deleting the temporary storage post even if /cancel races
        // with Telegram accepting the upload.
        let file = upload(app, url, imid, &video).await?;
        app.cache_put(&key, &file)?;
        file
    };
    if cancel.is_cancelled() || app.banned(uid)? {
        status(app, imid, "Загрузка отменена.", kb()).await;
        return Ok(());
    }
    app.api.call("editMessageMedia",json!({
        "inline_message_id":imid,"media":{"type":"video","media":file,"supports_streaming":true,"caption":platform},
        "reply_markup":ui::source(url),
    })).await?;
    app.count_download(uid, &platform, "inline")?;
    Ok(())
}

pub async fn chosen(app: &App, cr: &Value) -> Result<()> {
    let (Some(uid), Some(imid)) = (cr["from"]["id"].as_i64(), cr["inline_message_id"].as_str())
    else {
        return Ok(());
    };
    if imid.trim().is_empty()
        || !cr["result_id"]
            .as_str()
            .is_some_and(|s| s.starts_with("get:"))
    {
        return Ok(());
    }
    let selection = selected(&app.db.lock().unwrap(), cr)?;
    let Some((id, url, flags)) = selection else {
        status(app,imid,"Результат устарел. Вставьте ссылку ещё раз.",
            json!({"inline_keyboard":[[{"text":"Повторить поиск","switch_inline_query_current_chat":""}]]})).await;
        return Ok(());
    };
    if app.banned(uid)?
        || app.setting("inline_fb")?.as_deref() != Some("1")
        || (!app.is_admin(uid) && !app.hit(&format!("links:{uid}"), 8, 60)?)
        || !app.allowed(uid).await?
    {
        status(
            app,
            imid,
            "Откройте бота, чтобы проверить доступ к загрузке.",
            open_bot(&app.username, id),
        )
        .await;
        return Ok(());
    }
    if let Err(e) = deliver(app, uid, imid, &url, id, flags).await {
        let text = e
            .downcast_ref::<media::MediaError>()
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                "Не удалось отправить видео. Попробуйте скачать его в личном чате.".into()
            });
        status(app, imid, &text, open_bot(&app.username, id)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const URL: &str = "https://youtu.be/jNQXAC9IVRw";

    #[test]
    fn chosen_ids_are_bound_to_the_same_normalized_share_link() -> Result<()> {
        let db = crate::db::open(std::path::Path::new(":memory:"))?;
        let id = short_link(&db, URL)?;
        assert_eq!(id, short_link(&db, URL)?);
        db.execute_batch(
            "CREATE TABLE choices(id TEXT PRIMARY KEY,user_id INTEGER,url TEXT,expires INTEGER)",
        )?;
        let key = issue(&db, 42, URL)?;
        let mut chosen = json!({"result_id":key,"query":format!("смотри {URL}"),"from":{"id":42}});
        assert_eq!(
            selected(&db, &chosen)?,
            Some((id, URL.to_owned(), Flags::default()))
        );
        for query in [
            "https://youtu.be/anotherLink",
            "https://127.0.0.1/watch",
            "",
        ] {
            chosen["query"] = json!(query);
            assert!(selected(&db, &chosen)?.is_none());
        }
        chosen["query"] = json!(URL);
        chosen["from"]["id"] = json!(43);
        assert!(selected(&db, &chosen)?.is_none());
        chosen["from"]["id"] = json!(42);
        db.execute("UPDATE choices SET expires=unixepoch()-1", [])?;
        assert!(selected(&db, &chosen)?.is_none());
        chosen["result_id"] = json!("cached");
        assert!(selected(&db, &chosen)?.is_none());
        Ok(())
    }

    #[test]
    fn chosen_translation_and_private_link_preserve_only_requested_flags() -> Result<()> {
        let db = crate::db::open(std::path::Path::new(":memory:"))?;
        db.execute_batch(
            "CREATE TABLE choices(id TEXT PRIMARY KEY,user_id INTEGER,url TEXT,expires INTEGER)",
        )?;
        let both = Flags {
            dub: true,
            subs: true,
        };
        for url in [URL, "https://coub.com/view/5u5n1"] {
            let request = both.query(url);
            let id = short_link(&db, &request)?;
            assert_ne!(id, short_link(&db, url)?);
            let saved: String =
                db.query_row("SELECT url FROM links WHERE id=?", [id], |r| r.get(0))?;
            assert_eq!(parse_query(&saved), Ok((url.to_owned(), both)));
            let key = issue(&db, 42, &request)?;
            let mut cr = json!({"result_id":key,"query":format!("смотри {url} -S RUSS -rus"),"from":{"id":42}});
            assert_eq!(selected(&db, &cr)?, Some((id, url.to_owned(), both)));
            for tail in ["", " -rus", " -s russ", " -rus -s en"] {
                cr["query"] = json!(format!("{url}{tail}"));
                assert!(selected(&db, &cr)?.is_none());
            }
        }
        assert!(
            parse_query(&format!("{URL} -s"))
                .unwrap_err()
                .contains("-s russ")
        );
        assert!(parse_query("https://127.0.0.1/watch -rus").is_err());
        Ok(())
    }

    #[test]
    fn direct_video_requires_a_known_size_sound_and_trusted_cdn() {
        let mut meta = json!({"title":"Test","formats":[{
            "acodec":"aac","vcodec":"avc1","ext":"mp4","protocol":"https","height":720,
            "url":"https://video.twimg.com/ext_tw_video/123/movie.mp4","filesize_approx":2510
        }]});
        assert!(direct(&meta, URL, "X").is_none());
        meta["formats"][0]["filesize"] = json!(DIRECT_LIMIT + 1);
        assert!(direct(&meta, URL, "X").is_none());
        meta["formats"][0]["filesize"] = json!(2600);
        let item = direct(&meta, URL, "X").unwrap();
        assert_eq!(item["video_height"], 720);
        assert_eq!(item["mime_type"], "video/mp4");
        meta["formats"][0]["acodec"] = json!("none");
        assert!(direct(&meta, URL, "X").is_none());
        for bad in [
            "https://twimg.com.test/play",
            "https://eviltwimg.com/play",
            "https://x@video.twimg.com/file",
            "https://127.0.0.1/file",
            "http://video.twimg.com/file",
        ] {
            assert!(cdn(bad).is_none());
        }
    }

    #[test]
    fn gallery_limits_results_and_attaches_only_one_caption() {
        let images = vec!["https://i.pinimg.com/originals/example.jpg".to_owned(); 12];
        let gallery = photos::Gallery {
            images,
            title: "Тест".to_owned(),
            animated: false,
        };
        let results = gallery_results(gallery, URL);
        assert_eq!(results.len(), 10);
        assert_eq!(results[0]["caption"], "Тест");
        assert!(results[1]["caption"].is_null());
        assert_ne!(results[0]["id"], results[1]["id"]);
    }
}
