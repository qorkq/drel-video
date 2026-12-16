use crate::{
    App, JOB_TIMEOUT, MAX_VIDEO_BYTES,
    api::TelegramError,
    media::{self, Video},
    photos,
    ui::{button, platform, source},
};
use anyhow::{Context, Result, bail};
use rusqlite::params;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum Kind {
    Video(u32, Option<String>),
    Russian(crate::flags::Flags),
    Audio(Option<String>),
    Subs(String),
}
impl Kind {
    fn cache_key(&self, url: &str, site: &str) -> String {
        match self {
            Self::Russian(flags) => flags.key(url),
            Self::Video(1080, None) if site != "YouTube" => url.to_owned(),
            _ => format!("v2:{self:?}:{url}"),
        }
    }
    fn caption(&self, site: &str) -> String {
        match self {
            Self::Russian(flags) => format!("{site} · {}", flags.label()),
            _ => site.to_owned(),
        }
    }
    fn cache_original(&self) -> bool {
        matches!(self, Self::Video(_, None))
    }
}
pub struct Request {
    pub chat: i64,
    pub uid: i64,
    pub reply: i64,
    pub card: Option<i64>,
    pub url: String,
    pub kind: Kind,
}

pub(crate) struct Lease<'a> {
    app: &'a App,
    uid: i64,
    token: String,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut active = self.app.active.lock().unwrap();
        if active
            .get(&self.uid)
            .is_some_and(|(key, _)| key == &self.token)
        {
            active.remove(&self.uid);
        }
        drop(active);
        let _ = self.app.db.lock().unwrap().execute(
            "DELETE FROM running WHERE user_id=? AND token=?",
            params![self.uid, self.token],
        );
    }
}
pub(crate) enum Denied {
    Busy,
    Full,
    Daily,
}
impl App {
    pub(crate) fn reserve(
        &self,
        req: &Request,
    ) -> Result<Result<(Lease<'_>, CancellationToken), Denied>> {
        let uid = req.uid;
        if !self.is_admin(uid)
            && self.db.lock().unwrap().query_row(
                "SELECT count(*) FROM events WHERE user_id=? AND at>unixepoch()-86400",
                [uid],
                |r| r.get::<_, usize>(0),
            )? >= 120
        {
            return Ok(Err(Denied::Daily));
        }
        let token = Uuid::new_v4().simple().to_string();
        let cancel = CancellationToken::new();
        let mut active = self.active.lock().unwrap();
        if active.contains_key(&uid) {
            return Ok(Err(Denied::Busy));
        }
        if active.len() >= 12 {
            return Ok(Err(Denied::Full));
        }
        self.db.lock().unwrap().execute("INSERT OR REPLACE INTO running (user_id,token,chat_id,msg_id,label,at) VALUES (?,?,?,?,?,unixepoch())",params![uid,token,req.chat,req.card.unwrap_or(0),platform(&req.url)])?;
        active.insert(uid, (token.clone(), cancel.clone()));
        Ok(Ok((
            Lease {
                app: self,
                uid,
                token,
            },
            cancel,
        )))
    }
    pub fn cancel(&self, uid: i64, token: Option<&str>) -> bool {
        let active = self.active.lock().unwrap();
        if let Some((key, cancel)) = active.get(&uid)
            && token.is_none_or(|t| t == key)
        {
            cancel.cancel();
            return true;
        }
        false
    }
    pub async fn start_job(&self, req: Request) -> Result<()> {
        let (lease, cancel) = match self.reserve(&req)? {
            Ok(job) => job,
            Err(reason) => {
                let text = match reason {
                    Denied::Busy => "У вас уже идёт загрузка. Дождитесь её или нажмите /cancel.",
                    Denied::Full => "Очередь заполнена. Повторите через минуту.",
                    Denied::Daily => "За сутки можно скачать 120 видео. Попробуйте позже.",
                };
                self.text(req.chat, text).await?;
                return Ok(());
            }
        };
        let buttons = json!([[button("Отменить загрузку", &format!("cx:{}", lease.token))]]);
        let card = if let Some(card) = req.card {
            card
        } else {
            let sent=self.api.call("sendMessage",json!({"chat_id":req.chat,"text":"Проверяю ссылку…","reply_parameters":{"message_id":req.reply,"allow_sending_without_reply":true},"reply_markup":{"inline_keyboard":buttons}})).await?;
            sent["message_id"].as_i64().context("Нет номера карточки")?
        };
        self.db.lock().unwrap().execute(
            "UPDATE running SET msg_id=? WHERE user_id=? AND token=?",
            params![card, req.uid, lease.token],
        )?;
        let draft = req.chat == req.uid
            && self
                .db
                .lock()
                .unwrap()
                .query_row("SELECT ai FROM users WHERE id=?", [req.uid], |r| {
                    r.get::<_, bool>(0)
                })
                .unwrap_or(false);
        let started = Instant::now();
        let progress = async {
            let mut use_draft = draft;
            loop {
                sleep(Duration::from_secs(5)).await;
                let elapsed = started.elapsed().as_secs();
                if use_draft {
                    use_draft=self.api.call("sendMessageDraft",json!({
                        "chat_id":req.chat,"draft_id":card.max(1),"text":format!("Готовлю файл · {elapsed} с")
                    })).await.is_ok();
                }
                if !use_draft {
                    let _ = self
                        .api
                        .call(
                            "sendChatAction",
                            json!({"chat_id":req.chat,"action":"upload_video"}),
                        )
                        .await;
                }
            }
        };
        let result = tokio::select! {
            biased;
            _=cancel.cancelled()=>Err(anyhow::anyhow!("Загрузка отменена.")),
            result=self.process_job(&req,card,&buttons)=>result,
            _=progress=>unreachable!()
        };
        drop(lease);
        match result {
            Ok(()) => {
                let _ = self
                    .api
                    .call(
                        "deleteMessage",
                        json!({"chat_id":req.chat,"message_id":card}),
                    )
                    .await;
            }
            Err(e) => {
                let text = if cancel.is_cancelled() {
                    "Загрузка отменена.".into()
                } else if let Some(err) = e.downcast_ref::<media::MediaError>() {
                    err.to_string()
                } else if e.is::<tokio::time::error::Elapsed>() {
                    "Ожидание заняло слишком много времени. Попробуйте позже.".into()
                } else {
                    eprintln!("Обработка медиа: {e}");
                    "Не удалось отправить файл. Попробуйте другую ссылку или качество ниже.".into()
                };
                if self.edit(req.chat, card, &text, json!([])).await.is_err() {
                    self.text(req.chat, text).await?;
                }
            }
        }
        Ok(())
    }

    async fn process_job(&self, req: &Request, card: i64, buttons: &Value) -> Result<()> {
        let chat = req.chat;
        let label = platform(&req.url);
        let key = req.kind.cache_key(&req.url, &label);
        let caption = req.kind.caption(&label);
        let reply = json!({"message_id":req.reply,"allow_sending_without_reply":true});
        let mut base = json!({"chat_id":chat,"reply_parameters":reply,"reply_markup":source(&req.url),"caption":caption});
        let (method, field, mime, filename) = match &req.kind {
            Kind::Video(..) | Kind::Russian(_) => {
                ("sendVideo", "video", "video/mp4", "DrelVideo.mp4".into())
            }
            Kind::Audio(_) => ("sendAudio", "audio", "audio/mp4", "DrelVideo.m4a".into()),
            Kind::Subs(lang) => (
                "sendDocument",
                "document",
                "application/x-subrip",
                format!("subtitles-{lang}.srt"),
            ),
        };
        if let Some(file) = self.cache_get(&key)? {
            let mut cached = base.clone();
            cached[field] = json!(file);
            match self.api.call(method, cached).await {
                Ok(_) => {
                    self.count_download(req.uid, &label, field)?;
                    return Ok(());
                }
                Err(e)
                    if e.downcast_ref::<TelegramError>()
                        .is_some_and(|t| t.code == 400) =>
                {
                    self.db
                        .lock()
                        .unwrap()
                        .execute("DELETE FROM media_cache WHERE url=?", [&key])?;
                }
                Err(e) => return Err(e),
            }
        }
        if self.slots.available_permits() == 0 {
            let _ = self
                .edit(
                    chat,
                    card,
                    "В очереди. Начну, как только освободится место.",
                    buttons.clone(),
                )
                .await;
        }
        let _slot = timeout(Duration::from_secs(180), self.slots.acquire()).await??;
        let stage = match req.kind {
            Kind::Russian(_) => format!("Готовлю видео · {caption}"),
            _ => format!("Скачиваю · {label}"),
        };
        let _ = self.edit(chat, card, &stage, buttons.clone()).await;
        let url = &req.url;
        let proxy = self.proxy.url();
        let budget = if label == "YouTube" {
            390_000_000
        } else {
            MAX_VIDEO_BYTES
        };
        let video = match &req.kind {
            Kind::Russian(flags) => media::russian(url, proxy, budget, *flags).await,
            Kind::Video(h, lang) => {
                media::download_lang(url, proxy, budget, JOB_TIMEOUT, *h, lang.as_deref()).await
            }
            Kind::Audio(None) => media::audio(url, proxy, MAX_VIDEO_BYTES, JOB_TIMEOUT).await,
            Kind::Audio(lang) => {
                media::audio_lang(url, proxy, MAX_VIDEO_BYTES, JOB_TIMEOUT, lang.as_deref()).await
            }
            Kind::Subs(lang) => media::subtitles(url, proxy, lang, Duration::from_secs(75)).await,
        };
        let video = match video {
            Ok(v) => v,
            Err(err) => {
                if matches!(req.kind, Kind::Video(..))
                    && let Some(gallery) = photos::extract(url, proxy).await
                {
                    if self.banned(req.uid)? {
                        bail!("Доступ закрыт");
                    }
                    self.send_gallery(req, &gallery).await?;
                    self.count_download(req.uid, &label, "images")?;
                    return Ok(());
                }
                return Err(err.into());
            }
        };
        let mb = video.size as f64 / 1e6;
        if self.banned(req.uid)? {
            bail!("Доступ закрыт")
        }
        if video.size > MAX_VIDEO_BYTES {
            let _ = self
                .edit(
                    chat,
                    card,
                    "Разбиваю видео на части для Telegram…",
                    buttons.clone(),
                )
                .await;
            let parts = media::split(&video, MAX_VIDEO_BYTES, JOB_TIMEOUT).await?;
            let _ = self
                .edit(
                    chat,
                    card,
                    &format!("Отправляю {} частей · {mb:.1} МБ", parts.len()),
                    json!([]),
                )
                .await;
            self.album(req, &parts).await?;
        } else {
            let _ = self
                .edit(
                    chat,
                    card,
                    &format!("Отправляю в Telegram · {mb:.1} МБ"),
                    json!([]),
                )
                .await;
            base["caption"] = json!(format!("{caption} · {mb:.1} МБ"));
            if field != "document" {
                base["duration"] = json!(video.duration);
            }
            if field == "video" {
                base["width"] = json!(video.width);
                base["height"] = json!(video.height);
                base["supports_streaming"] = json!(true);
            }
            let sent = self
                .api
                .upload(method, base, field, &video.path, &filename, mime)
                .await?;
            if let Some(id) = sent[field]["file_id"].as_str() {
                let _ = self.cache_put(&key, id);
                if req.kind.cache_original() && req.url != key {
                    let _ = self.cache_put(&req.url, id);
                }
            }
        }
        self.count_download(req.uid, &label, field)?;
        Ok(())
    }
    async fn album(&self, req: &Request, parts: &[Video]) -> Result<()> {
        // Upload sequentially. Every request stays under Telegram's multipart limit.
        for (i, p) in parts.iter().enumerate() {
            let name = format!("DrelVideo-{:02}.mp4", i + 1);
            let options = json!({"chat_id":req.chat,"reply_parameters":{"message_id":req.reply,"allow_sending_without_reply":true},
                "width":p.width,"height":p.height,"duration":p.duration,"supports_streaming":true,
                "caption":format!("{} · часть {} из {}",req.kind.caption(&platform(&req.url)),i+1,parts.len()),"reply_markup":source(&req.url)});
            self.api
                .upload("sendVideo", options, "video", &p.path, &name, "video/mp4")
                .await?;
        }
        Ok(())
    }
    async fn send_gallery(&self, req: &Request, g: &photos::Gallery) -> Result<()> {
        let caption: String = g.title.chars().take(500).collect();
        let reply = json!({"message_id":req.reply,"allow_sending_without_reply":true});
        for batch in g.images.chunks(10) {
            let mut data = json!({"chat_id":req.chat,"reply_parameters":reply});
            if batch.len() == 1 {
                let (method, field) = if g.animated {
                    ("sendAnimation", "animation")
                } else {
                    ("sendPhoto", "photo")
                };
                data[field] = json!(batch[0]);
                data["caption"] = json!(caption);
                data["reply_markup"] = source(&req.url);
                self.api.call(method, data).await?;
            } else {
                data["media"]=json!(batch.iter().enumerate().map(|(i,url)|json!({"type":"photo","media":url,"caption":if i==0{&caption}else{""}})).collect::<Vec<_>>());
                self.api.call("sendMediaGroup", data).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flags::Flags;
    #[test]
    fn translated_outputs_never_replace_plain_video_in_the_cache() {
        let url = "https://youtu.be/jNQXAC9IVRw";
        for site in ["YouTube", "Instagram"] {
            let plain = Kind::Video(1080, None);
            assert!(plain.cache_original());
            assert!(!Kind::Video(720, Some("ru".to_owned())).cache_original());
            for (dub, subs) in [(true, false), (false, true), (true, true)] {
                let flags = Flags { dub, subs };
                let selected = Kind::Russian(flags);
                assert_eq!(selected.cache_key(url, site), flags.key(url));
                assert_ne!(selected.cache_key(url, site), plain.cache_key(url, site));
                assert!(!selected.cache_original());
                assert!(selected.caption(site).contains(flags.label()));
            }
        }
    }
}
