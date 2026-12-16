use crate::{
    App,
    app::now,
    jobs::{Kind, Request},
    links, media,
    ui::button,
};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;

#[derive(Default, Serialize, Deserialize)]
struct Menu {
    title: String,
    heights: BTreeMap<u32, u64>,
    langs: Vec<String>,
    subs: Vec<String>,
    direct: bool,
}
fn priority(lang: &str) -> (u8, &str) {
    (
        match lang.split('-').next().unwrap_or("") {
            "ru" => 0,
            "en" => 1,
            "uk" => 2,
            _ => 3,
        },
        lang,
    )
}
fn language(lang: &str) -> &str {
    match lang {
        "ru" => "Русский",
        "en" => "Английский",
        "uk" => "Украинский",
        "de" => "Немецкий",
        "es" => "Испанский",
        "it" => "Итальянский",
        "fr" => "Французский",
        "zh" => "Китайский",
        "ja" => "Японский",
        "kk" => "Казахский",
        _ => lang,
    }
}
fn direct_url(meta: &Value) -> Option<&str> {
    meta["formats"]
        .as_array()?
        .iter()
        .rev()
        .filter(|f| {
            f["ext"] == "mp4"
                && f["protocol"] == "https"
                && f["acodec"].as_str().is_some_and(|s| s != "none")
                && f["vcodec"].as_str().is_some_and(|s| s != "none")
        })
        .filter_map(|f| f["url"].as_str())
        .find(|s| {
            s.len() <= 2048
                && url::Url::parse(s).is_ok_and(|u| {
                    u.scheme() == "https"
                        && u.domain().is_some_and(|h| h.ends_with(".googlevideo.com"))
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.port().is_none()
                })
        })
}
impl Menu {
    fn from_meta(meta: &Value) -> Self {
        let mut menu = Self {
            title: meta["title"]
                .as_str()
                .unwrap_or("YouTube")
                .chars()
                .take(180)
                .collect(),
            direct: direct_url(meta).is_some(),
            ..Self::default()
        };
        let mut langs = BTreeSet::new();
        for f in meta["formats"].as_array().into_iter().flatten() {
            if f["acodec"] != "none"
                && let Some(s) = f["language"].as_str()
            {
                langs.insert(s.to_owned());
            }
            let h = f["height"]
                .as_u64()
                .unwrap_or(0)
                .min(f["width"].as_u64().unwrap_or(u64::MAX));
            if f["vcodec"] == "none" || !(100..=1080).contains(&h) {
                continue;
            }
            let size = f["filesize"]
                .as_f64()
                .or_else(|| f["filesize_approx"].as_f64())
                .unwrap_or_default() as u64;
            menu.heights
                .entry(h as u32)
                .and_modify(|v| *v = (*v).max(size))
                .or_insert(size);
        }
        let mut subs = BTreeSet::new();
        for key in ["subtitles", "automatic_captions"] {
            if let Some(o) = meta[key].as_object() {
                subs.extend(o.keys().cloned());
            }
        }
        menu.langs = langs.into_iter().collect();
        menu.subs = subs.into_iter().collect();
        for values in [&mut menu.langs, &mut menu.subs] {
            values.sort_by(|a, b| priority(a).cmp(&priority(b)));
        }
        menu
    }
    fn main(&self, key: &str) -> (String, Value) {
        let mut buttons = vec![];
        for (height, bytes) in self.heights.iter().rev().take(10) {
            let label = if *bytes > 0 {
                format!("{height}p · ≈{:.0} МБ", *bytes as f64 / 1e6)
            } else {
                format!("{height}p")
            };
            buttons.push(button(&label, &format!("dl:{key}:h{height}")));
        }
        if buttons.is_empty() {
            buttons.push(button("Скачать MP4", &format!("dl:{key}:h1080")));
        }
        let mut rows: Vec<_> = buttons.chunks(2).map(|row| json!(row)).collect();
        let mut other = vec![button("🎵 Аудио M4A", &format!("dl:{key}:a"))];
        if !self.subs.is_empty() {
            other.push(button("Субтитры", &format!("dl:{key}:s")));
        }
        rows.push(json!(other));
        if self.direct {
            rows.push(json!([button("Прямая ссылка", &format!("dl:{key}:k"))]));
        }
        rows.push(json!([button("Отмена", &format!("dl:{key}:x"))]));
        (
            format!(
                "{}\n\nВыберите качество. Большой ролик отправлю по частям.",
                self.title
            ),
            json!(rows),
        )
    }
    fn languages(&self, key: &str, action: &str, page: usize) -> Value {
        let subtitle = action == "s";
        let languages = if subtitle { &self.subs } else { &self.langs };
        let prefix = if subtitle { "l" } else { action };
        let start = page.saturating_mul(12);
        let options: Vec<_> = languages
            .iter()
            .enumerate()
            .skip(start)
            .take(12)
            .map(|(i, l)| button(language(l), &format!("dl:{key}:{prefix}:{i}")))
            .collect();
        let mut rows: Vec<_> = options.chunks(2).map(|row| json!(row)).collect();
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(button("←", &format!("dl:{key}:p{action}:{}", page - 1)));
        }
        nav.push(button("Назад", &format!("dl:{key}:b")));
        if start.saturating_add(12) < languages.len() {
            nav.push(button("→", &format!("dl:{key}:p{action}:{}", page + 1)));
        }
        rows.push(json!(nav));
        json!(rows)
    }
}
impl App {
    pub async fn youtube_menu(&self, req: Request) -> Result<()> {
        let card=match req.card{
            Some(id)=>id,
            None=>self.api.call("sendMessage",json!({"chat_id":req.chat,"text":"Проверяю форматы YouTube…","reply_parameters":{"message_id":req.reply,"allow_sending_without_reply":true}})).await?["message_id"].as_i64().context("message_id")?
        };
        let Ok(_permit) = self.probes.try_acquire() else {
            return self
                .edit(
                    req.chat,
                    card,
                    "Сейчас много запросов. Пришлите ссылку через несколько секунд.",
                    json!([]),
                )
                .await;
        };
        let menu = match media::metadata(&req.url, self.proxy.url(), Duration::from_secs(50)).await
        {
            Ok(data) => Menu::from_meta(&data),
            Err(e) => return self.edit(req.chat, card, &e.to_string(), json!([])).await,
        };
        let key = Uuid::new_v4().simple().to_string()[..16].to_owned();
        {
            let conn = self.db.lock().unwrap();
            conn.execute("DELETE FROM choices WHERE expires<unixepoch()", [])?;
            conn.execute(
                "INSERT INTO choices(id,user_id,url,expires,menu) VALUES(?,?,?,?,?)",
                params![
                    key,
                    req.uid,
                    req.url,
                    now() + 3600,
                    serde_json::to_string(&menu)?
                ],
            )?;
        }
        let (text, rows) = menu.main(&key);
        self.edit(req.chat, card, &text, rows).await
    }

    pub async fn youtube_callback(
        &self,
        cq: &Value,
        uid: i64,
        chat: i64,
        card: i64,
        data: &str,
    ) -> Result<()> {
        let mut parts = data.split(':');
        let old = parts.next() == Some("yt");
        let key = parts.next().unwrap_or("");
        let action = parts.next().unwrap_or("");
        let arg = parts.next();
        let reply = cq["message"]["reply_to_message"]["message_id"]
            .as_i64()
            .unwrap_or(card);
        if old {
            if key.len() != 11
                || !key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            {
                return Ok(());
            }
            if let Some(owner) = cq["message"]["reply_to_message"]["from"]["id"].as_i64()
                && owner != uid
            {
                self.toast(cq, "Это меню другого пользователя").await;
                return Ok(());
            }
            self.toast(cq, "Обновляю меню").await;
            let url = links::extract(&format!("https://youtu.be/{key}"))?;
            return self
                .youtube_menu(Request {
                    uid,
                    chat,
                    reply,
                    card: Some(card),
                    url,
                    kind: Kind::Video(1080, None),
                })
                .await;
        }
        let record: Option<(String, String)> = self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT url,menu FROM choices WHERE id=? AND user_id=? AND expires>=unixepoch()",
                params![key, uid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((url, saved)) = record else {
            self.toast(
                cq,
                "Меню устарело или открыто другим пользователем. Пришлите ссылку ещё раз.",
            )
            .await;
            return Ok(());
        };
        let menu: Menu = serde_json::from_str(&saved)?;
        self.toast(cq, "").await;
        let back = json!([[button("Назад", &format!("dl:{key}:b"))]]);
        if action == "x" {
            self.db
                .lock()
                .unwrap()
                .execute("DELETE FROM choices WHERE id=?", [key])?;
            self.api
                .call("deleteMessage", json!({"chat_id":chat,"message_id":card}))
                .await?;
            return Ok(());
        }
        if action == "b" {
            let (t, k) = menu.main(key);
            return self.edit(chat, card, &t, k).await;
        }
        if action == "k" && menu.direct {
            let Ok(_slot) = self.probes.try_acquire() else {
                return self
                    .edit(chat, card, "Сервис занят. Повторите позже.", back)
                    .await;
            };
            let meta = media::metadata(&url, self.proxy.url(), Duration::from_secs(45)).await;
            if let Ok(ref value) = meta
                && let Some(link) = direct_url(value)
            {
                let rows = json!([[{"text":"Скачать MP4","url":link}],[button("Назад",&format!("dl:{key}:b"))]]);
                if self
                    .edit(
                        chat,
                        card,
                        "Временная ссылка YouTube. Если она не откроется, выберите загрузку в чат.",
                        rows,
                    )
                    .await
                    .is_ok()
                {
                    return Ok(());
                }
            }
            return self
                .edit(
                    chat,
                    card,
                    "Прямая ссылка недоступна. Выберите загрузку в чат.",
                    back,
                )
                .await;
        }
        let idx = arg.and_then(|s| s.parse::<usize>().ok());
        if action == "s"
            || action.starts_with('p')
            || ((action == "a" || action.starts_with('h')) && arg.is_none() && menu.langs.len() > 1)
        {
            let (a, page) = if let Some(a) = action.strip_prefix('p') {
                (a, idx.unwrap_or(0))
            } else {
                (action, 0)
            };
            let text = if a == "s" {
                "Выберите язык субтитров"
            } else {
                "Выберите звуковую дорожку"
            };
            return self
                .edit(chat, card, text, menu.languages(key, a, page))
                .await;
        }
        let lang = idx.and_then(|i| menu.langs.get(i)).cloned();
        let kind = if action == "l" {
            let Some(lang) = idx.and_then(|i| menu.subs.get(i)) else {
                return Ok(());
            };
            Kind::Subs(lang.clone())
        } else if action == "a" {
            Kind::Audio(lang)
        } else if let Some(h) = action.strip_prefix('h').and_then(|v| v.parse::<u32>().ok())
            && (menu.heights.contains_key(&h) || (menu.heights.is_empty() && h == 1080))
        {
            Kind::Video(h, lang)
        } else {
            return Ok(());
        };
        self.start_job(Request {
            chat,
            uid,
            reply,
            card: Some(card),
            url,
            kind,
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_and_languages() {
        let m = Menu::from_meta(
            &json!({"formats":[{"height":1920,"width":1080,"vcodec":"avc1"},{"height":2160,"width":3840},{"height":720,"width":1280}],"subtitles":{"fr":null,"ru":null},"automatic_captions":{"en":null,"fr":null}}),
        );
        assert_eq!(m.heights.keys().copied().collect::<Vec<_>>(), [720, 1080]);
        assert_eq!(m.subs, ["ru", "en", "fr"]);
        assert!(m.main("token").1.to_string().contains("h1080"));
    }
    #[test]
    fn direct_url_rejects_non_cdn() {
        assert_eq!(
            direct_url(
                &json!({"formats":[{"ext":"mp4","protocol":"https","vcodec":"h264","acodec":"aac","url":"https://googlevideo.com.invalid/foo"}]})
            ),
            None
        );
    }
}
