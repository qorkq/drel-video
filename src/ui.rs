use crate::{App, links::PLATFORMS};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

const ICONS: &[(&str, usize)] = &[
    ("ok", 64),
    ("err", 63),
    ("warn", 60),
    ("search", 37),
    ("link", 50),
    ("ai", 70),
    ("down", 85),
    ("up", 88),
    ("size", 286),
    ("bolt", 263),
    ("time", 140),
    ("wait", 355),
    ("video", 118),
    ("photo", 68),
    ("star", 2),
    ("heart", 257),
    ("spark", 363),
    ("rocket", 0),
    ("gift", 4),
    ("music", 249),
    ("lock", 67),
    ("fire", 397),
    ("left", 26),
    ("right", 48),
    ("person", 185),
    ("bolt2", 265),
    ("doc", 73),
    ("subs", 23),
    ("n1", 364),
    ("n2", 365),
    ("n3", 366),
    ("idea", 270),
    ("chat", 155),
    ("bug", 94),
    ("like", 224),
    ("dup", 27),
    ("info", 58),
    ("gear", 7),
    ("users", 191),
    ("stats", 332),
    ("mega", 104),
];
pub fn button(text: &str, data: &str) -> Value {
    json!({"text":text,"callback_data":data})
}
pub fn source(url: &str) -> Value {
    json!({"inline_keyboard":[[{"text":"🔗 Источник","url":url}]]})
}
const LANGUAGE_HELP: &str = "После ссылки через пробел можно добавить параметры.\n-rus — русская озвучка\n-s russ — русские субтитры в видео\n-rus -s russ — озвучка и субтитры вместе";

pub fn help() -> String {
    format!(
        "Скопируйте ссылку через «Поделиться» и отправьте её в личный чат или группу. Принимаю одно открытое видео за раз.\n\n{LANGUAGE_HELP}\n\nС параметрами сразу готовлю видео. Если у площадки нет русского звука или субтитров, создам их для роликов до 10 минут. Для выбора качества YouTube отправьте ссылку без параметров.\n\n{PLATFORMS}.\n\n/inline — отправить видео в другой чат\n/cancel — отменить загрузку"
    )
}

pub fn guide(name: &str) -> String {
    format!(
        "В любом чате введите @{name}, поставьте пробел и вставьте ссылку. Выберите результат, и я отправлю видео в этот чат. Если нужна обработка, сообщение «Готовлю видео» сменится роликом.\n\n{LANGUAGE_HELP}"
    )
}
pub fn platform(link: &str) -> String {
    let Ok(url) = url::Url::parse(link) else {
        return "Видео".into();
    };
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.");
    for (label, names) in [
        ("YouTube", "youtube.com youtu.be youtube-nocookie.com"),
        ("TikTok", "tiktok.com"),
        ("Instagram", "instagram.com"),
        ("VK Видео", "vk.com vkvideo.ru vk.ru"),
        ("ОК", "ok.ru odnoklassniki.ru"),
        ("RUTUBE", "rutube.ru"),
        ("Twitch", "twitch.tv"),
        ("X", "twitter.com x.com"),
        ("Дзен", "dzen.ru zen.yandex.ru"),
        ("Telegram", "t.me telegram.me"),
        ("Reddit", "reddit.com redd.it"),
        ("Facebook", "facebook.com fb.watch"),
        ("Vimeo", "vimeo.com"),
        ("Dailymotion", "dailymotion.com dai.ly"),
        ("Coub", "coub.com"),
        ("Streamable", "streamable.com"),
        ("Pinterest", "pin.it pinterest.com pinterest.ru"),
        ("Bilibili", "bilibili.com b23.tv"),
    ] {
        if names
            .split_whitespace()
            .any(|d| host == d || host.ends_with(&format!(".{d}")))
        {
            return label.to_string();
        }
    }
    host.chars().take(40).collect()
}
impl App {
    pub async fn set_commands(&self) -> Result<()> {
        let mut commands = Vec::new();
        for (command, description) in [
            ("start", "Главное меню"),
            ("help", "Как скачать видео"),
            ("inline", "Видео в других чатах"),
            ("support", "Поддержка"),
            ("idea", "Предложить идею"),
            ("bug", "Сообщить об ошибке"),
            ("cancel", "Отменить действие или загрузку"),
        ] {
            commands.push(json!({"command":command,"description":description}))
        }
        self.api
            .call("setMyCommands", json!({"commands":commands}))
            .await?;
        for id in self.admin_ids() {
            let _ = self
                .api
                .call(
                    "deleteMyCommands",
                    json!({"scope":{"type":"chat","chat_id":id}}),
                )
                .await;
        }
        self.api
            .call(
                "setChatMenuButton",
                json!({"menu_button":{"type":"commands"}}),
            )
            .await?;
        Ok(())
    }
    pub async fn refresh_emojis(&self) -> Result<usize> {
        let set = self
            .api
            .call("getStickerSet", json!({"name":"tgiosicons"}))
            .await?;
        let list = set["stickers"].as_array().context("Нет эмодзи")?;
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction()?;
        let mut count = 0;
        for &(name, index) in ICONS {
            if let Some(id) = list.get(index).and_then(|s| s["custom_emoji_id"].as_str()) {
                tx.execute("INSERT OR REPLACE INTO emoji_cache(slot,emoji_id,updated_at) VALUES(?,?,unixepoch())",params![name,id])?;
                count += 1;
            }
        }
        tx.commit()?;
        Ok(count)
    }
    pub async fn welcome(&self, chat: i64) -> Result<()> {
        let title = "Дрел Видео";
        let mut text = format!(
            "🚀 {title}\n\nПришлите ссылку на открытое видео, и я отправлю MP4 прямо в чат. Для YouTube можно выбрать качество, аудиодорожку или субтитры.\n\n{LANGUAGE_HELP}\n\n{PLATFORMS}.\n\n/cancel — отменить загрузку\n\n"
        );
        let mut entities =
            vec![json!({"type":"bold","offset":3,"length":title.encode_utf16().count()})];
        // Entity offsets in Telegram are UTF-16 code units, including the rocket.
        for (label, url) in [
            ("@newnetvideo_bot", "https://t.me/newnetvideo_bot"),
            ("Исходный код", "https://github.com/qorkq/drel-video"),
        ] {
            if label.starts_with('@') {
                text.push_str("Оригинал · ");
            } else {
                text.push_str("  ·  ");
            }
            entities.push(json!({"type":"text_link","url":url,"offset":text.encode_utf16().count(),"length":label.encode_utf16().count()}));
            text.push_str(label);
        }
        let icon: Option<String> = self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT emoji_id FROM emoji_cache WHERE slot='rocket'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let mut args = json!({"chat_id":chat,"text":text,"entities":entities,"link_preview_options":{"is_disabled":true},"reply_markup":{"inline_keyboard":[[button("Как пользоваться","help"),{"text":"В другом чате","switch_inline_query":""}]]}});
        if let Some(id) = icon {
            let mut rich = entities.clone();
            rich.insert(
                0,
                json!({"type":"custom_emoji","offset":0,"length":2,"custom_emoji_id":id}),
            );
            args["entities"] = json!(rich);
            match self.api.call("sendMessage", args.clone()).await {
                Ok(_) => return Ok(()),
                Err(e)
                    if e.downcast_ref::<crate::api::TelegramError>()
                        .is_some_and(|e| e.code == 400) =>
                {
                    args["entities"] = json!(entities);
                }
                Err(e) => return Err(e),
            }
        }
        self.api.call("sendMessage", args).await?;
        Ok(())
    }
}
