use crate::{
    App, admin,
    app::now,
    flags::{self, Flags},
    inline,
    jobs::{Kind, Request},
    links,
    ui::{self, button},
};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

fn command<'a>(s: &'a str, me: &str) -> Option<&'a str> {
    let Some(head) = s
        .split_whitespace()
        .next()
        .and_then(|v| v.strip_prefix('/'))
    else {
        return Some("");
    };
    match head.split_once('@') {
        Some((cmd, target)) if target.eq_ignore_ascii_case(me) => Some(cmd),
        Some(_) => None,
        None => Some(head),
    }
}
fn user_text(msg: &Value) -> String {
    let mut text = msg["text"]
        .as_str()
        .or_else(|| msg["caption"].as_str())
        .unwrap_or_default()
        .to_owned();
    // Telegram offsets are UTF-16 code units. Place a hidden URL just after
    // its label, before any options that follow it, including in photo captions.
    let mut insertions = vec![];
    for entity in msg["entities"]
        .as_array()
        .or_else(|| msg["caption_entities"].as_array())
        .into_iter()
        .flatten()
    {
        if entity["type"] == "text_link"
            && let Some(url) = entity["url"].as_str()
        {
            let at = entity["offset"]
                .as_u64()
                .zip(entity["length"].as_u64())
                .and_then(|(start, len)| start.checked_add(len))
                .and_then(|end| {
                    let mut units = 0;
                    text.char_indices().find_map(|(i, c)| {
                        units += c.len_utf16() as u64;
                        (units == end).then_some(i + c.len_utf8())
                    })
                })
                .unwrap_or(text.len());
            insertions.push((at, url));
        }
    }
    insertions.sort_unstable_by_key(|&(at, _)| at);
    for (at, url) in insertions.into_iter().rev() {
        text.insert_str(at, &format!(" {url} "));
    }
    text
}

fn job_kind(flags: Flags) -> Kind {
    if flags == Flags::default() {
        Kind::Video(1080, None)
    } else {
        Kind::Russian(flags)
    }
}

impl App {
    pub async fn dispatch(&self, update: &Value) -> Result<()> {
        if let Some(msg) = update.get("message") {
            self.message(msg).await
        } else if let Some(cq) = update.get("callback_query") {
            self.callback(cq).await
        } else if let Some(iq) = update.get("inline_query") {
            inline::query(self, iq).await
        } else if let Some(cr) = update.get("chosen_inline_result") {
            inline::chosen(self, cr).await
        } else {
            Ok(())
        }
    }

    pub async fn allowed(&self, uid: i64) -> Result<bool> {
        if self.is_admin(uid) || !self.subscription_required()? {
            return Ok(true);
        }
        let t = now();
        if self
            .members
            .lock()
            .unwrap()
            .get(&uid)
            .is_some_and(|last| last + 120 > t)
        {
            return Ok(true);
        }
        match self
            .api
            .call(
                "getChatMember",
                json!({"chat_id":self.channel(),"user_id":uid}),
            )
            .await
        {
            Ok(m) => {
                let ok = matches!(
                    m["status"].as_str(),
                    Some("creator" | "administrator" | "member")
                ) || (m["status"] == "restricted" && m["is_member"] == true);
                if ok {
                    let mut members = self.members.lock().unwrap();
                    if members.len() >= 4096 {
                        members.retain(|_, v| *v + 120 > t);
                    }
                    members.insert(uid, t);
                }
                Ok(ok)
            }
            Err(_) => {
                if self.hit("subwarn:admins", 1, 3600)? {
                    for &admin in self.admin_ids() {
                        let _=self.text(admin,format!("Не удалось проверить подписку на {}. Убедитесь, что бот назначен администратором канала. Как и прежде, временно пропускаю пользователей без проверки.",self.channel())).await;
                    }
                }
                Ok(!self.banned(uid)?)
            }
        }
    }
    async fn gate(&self, uid: i64, chat: i64, pending: &str) -> Result<()> {
        if chat == uid && !pending.is_empty() {
            self.db.lock().unwrap().execute(
                "INSERT OR REPLACE INTO state(user_id,kind,at) VALUES (?,?,unixepoch())",
                params![uid, format!("pend:{pending}")],
            )?;
        }
        let url = format!("https://t.me/{}", self.channel().trim_start_matches('@'));
        self.api.call("sendMessage",json!({"chat_id":chat,"text":"Подпишитесь на наш канал и нажмите «Я подписался». После проверки я продолжу.",
            "reply_markup":{"inline_keyboard":[[{"text":"Подписаться на канал","url":url}],[button("Я подписался","sub:ok")]]}})).await?;
        Ok(())
    }
    async fn message(&self, msg: &Value) -> Result<()> {
        let Some(uid) = msg["from"]["id"].as_i64() else {
            return Ok(());
        };
        if msg["from"]["is_bot"] == true {
            return Ok(());
        }
        let chat = msg["chat"]["id"].as_i64().context("chat id")?;
        let private = msg["chat"]["type"] == "private";
        let reply = msg["message_id"].as_i64().unwrap_or_default();
        let mut text = user_text(msg);
        let Some(cmd) = command(&text, &self.username) else {
            return Ok(());
        };
        let mut cmd = cmd.to_ascii_lowercase();
        let admin = self.is_admin(uid);
        if !private && cmd.is_empty() && links::extract(&text).is_err() {
            return Ok(());
        }
        if private {
            if !admin && !self.hit(&format!("msg:{uid}"), 20, 10)? {
                return Ok(());
            }
            self.db.lock().unwrap().execute("INSERT INTO users(id,name,uname,created,last) VALUES(?,?,?,unixepoch(),unixepoch())
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name,uname=excluded.uname,last=excluded.last",
                params![uid,msg["from"]["first_name"].as_str().unwrap_or(""),msg["from"]["username"].as_str().unwrap_or("")])?;
        }
        if cmd == "cancel" {
            self.db
                .lock()
                .unwrap()
                .execute("DELETE FROM state WHERE user_id=?", [uid])?;
            if !self.cancel(uid, None) {
                self.text(chat, "Действие отменено.").await?;
            }
            return Ok(());
        }
        let banned = self.banned(uid)?;
        if banned && !private {
            return Ok(());
        }
        if !self.allowed(uid).await? {
            return self.gate(uid, chat, &text).await;
        }
        if banned {
            return admin::banned_notice(self, chat, uid).await;
        }
        if !cmd.is_empty() {
            self.db
                .lock()
                .unwrap()
                .execute("DELETE FROM state WHERE user_id=?", [uid])?;
        }
        if admin::message(self, msg, &cmd).await? {
            return Ok(());
        }
        if cmd == "start"
            && let Some(id) = text
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.strip_prefix("l_"))
                .and_then(|s| s.parse::<i64>().ok())
        {
            let saved: Option<String> = self
                .db
                .lock()
                .unwrap()
                .query_row("SELECT url FROM links WHERE id=?", [id], |r| r.get(0))
                .optional()?;
            if let Some(mut query) = saved {
                // A saved inline query may already include its options. Allow
                // extra parameters when the command is entered by hand.
                for word in text.split_whitespace().skip(2) {
                    query.push(' ');
                    query.push_str(word);
                }
                text = query;
                cmd.clear();
            } else {
                self.text(chat, "Ссылка устарела. Пришлите адрес видео ещё раз.")
                    .await?;
                return Ok(());
            }
        }
        match cmd.as_str() {
            "start" | "menu" => return self.welcome(chat).await,
            "help" => {
                self.text(chat, ui::help()).await?;
                return Ok(());
            }
            "inline" => {
                self.api.call("sendMessage",json!({"chat_id":chat,"text":ui::guide(&self.username),"reply_markup":{"inline_keyboard":[[{"text":"Попробовать","switch_inline_query":""}]]}})).await?;
                return Ok(());
            }
            "setcommands" | "setcover" | "emojis" | "emojiset" => {
                if !admin || !private {
                    return Ok(());
                }
                let response = match cmd.as_str() {
                    "setcommands" => {
                        self.set_commands().await?;
                        "Команды обновлены.".to_owned()
                    }
                    "setcover" => {
                        if let Some(id) = msg["photo"]
                            .as_array()
                            .and_then(|a| a.last())
                            .and_then(|p| p["file_id"].as_str())
                        {
                            self.set_setting("cover", id)?;
                            "Обложка обновлена.".to_owned()
                        } else {
                            "Пришлите фото с подписью /setcover".to_owned()
                        }
                    }
                    "emojis" => format!(
                        "Загружено значков из tgiosicons — {}",
                        self.refresh_emojis().await?
                    ),
                    _ => {
                        let name = text.split_whitespace().nth(1).unwrap_or("tgiosicons");
                        match self.api.call("getStickerSet", json!({"name":name})).await {
                            Ok(set) => set["stickers"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .take(400)
                                .enumerate()
                                .map(|(i, s)| format!("{i} {}", s["emoji"].as_str().unwrap_or("·")))
                                .collect::<Vec<_>>()
                                .join("\n")
                                .chars()
                                .take(3300)
                                .collect(),
                            Err(_) => "Не нашёл этот набор.".to_string(),
                        }
                    }
                };
                self.text(chat, response).await?;
                return Ok(());
            }
            _ => (),
        }
        let (input, options) = match flags::parse(&text) {
            Ok(parsed) => parsed,
            Err(hint) => {
                if private || links::extract(&text).is_ok() {
                    self.text(chat, hint).await?;
                }
                return Ok(());
            }
        };
        let url = match links::extract(input) {
            Ok(url) => url,
            Err(e) => {
                if private {
                    self.text(chat, e.to_string()).await?;
                }
                return Ok(());
            }
        };
        if !admin
            && (!self.hit(&format!("links:{uid}"), 8, 60)?
                || (!private && !self.hit(&format!("grp:{chat}"), 15, 60)?))
        {
            if self.hit(&format!("warn:{uid}"), 1, 60)? {
                self.text(chat, "Слишком много ссылок подряд. Повторите через минуту.")
                    .await?;
            }
            return Ok(());
        }
        let req = Request {
            chat,
            uid,
            reply,
            card: None,
            url,
            kind: job_kind(options),
        };
        if options == Flags::default() && ui::platform(&req.url) == "YouTube" {
            self.youtube_menu(req).await
        } else {
            self.start_job(req).await
        }
    }
    async fn callback(&self, cq: &Value) -> Result<()> {
        let uid = cq["from"]["id"].as_i64().context("sender")?;
        let data = cq["data"].as_str().unwrap_or_default();
        let m = &cq["message"];
        let Some(chat) = m["chat"]["id"].as_i64() else {
            self.toast(cq, "Откройте бота в личных сообщениях.").await;
            return Ok(());
        };
        let card = m["message_id"].as_i64().context("callback id")?;
        if !self.is_admin(uid) && !self.hit(&format!("cb:{uid}"), 25, 10)? {
            self.toast(cq, "Слишком часто").await;
            return Ok(());
        }
        if let Some(token) = data.strip_prefix("cx:") {
            let text = if !self.is_admin(uid) && !self.hit(&format!("cancel:{uid}"), 3, 15)? {
                "Слишком много отмен"
            } else if self.cancel(uid, Some(token)) {
                "Загрузка отменена"
            } else {
                "Это чужая или завершённая загрузка"
            };
            self.toast(cq, text).await;
            return Ok(());
        }
        if !self.allowed(uid).await? {
            self.toast(cq, "Подпишитесь на канал и повторите проверку.")
                .await;
            return Ok(());
        }
        if self.banned(uid)? {
            self.toast(cq, "Доступ закрыт.").await;
            if chat == uid {
                admin::banned_notice(self, chat, uid).await?;
            }
            return Ok(());
        }
        if data == "sub:ok" {
            self.toast(cq, "Подписка подтверждена").await;
            if chat != uid {
                return Ok(());
            }
            let pending:Option<String>=self.db.lock().unwrap().query_row("DELETE FROM state WHERE user_id=? AND kind LIKE 'pend:%' RETURNING substr(kind,6)",[uid],|r|r.get(0)).optional()?;
            let _ = self
                .api
                .call("deleteMessage", json!({"chat_id":chat,"message_id":card}))
                .await;
            if let Some(text) = pending {
                let msg = json!({"chat":m["chat"],"from":cq["from"],"message_id":card,"text":text});
                return self.message(&msg).await;
            }
            return self.welcome(chat).await;
        }
        if admin::callback(self, cq).await? {
            return Ok(());
        }
        if data.starts_with("dl:") || data.starts_with("yt:") {
            return self.youtube_callback(cq, uid, chat, card, data).await;
        }
        if data == "ai:toggle" {
            self.db
                .lock()
                .unwrap()
                .execute("UPDATE users SET ai=1-ai WHERE id=?", [uid])?;
            self.toast(cq, "Настройки прогресса обновлены").await;
            return Ok(());
        }
        self.toast(cq, "").await;
        if data == "help" {
            self.text(chat, ui::help()).await?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn groups() {
        assert_eq!(command("/help@OtherBot", "mine"), None);
        assert_eq!(command("/start@Mine l_3", "mine"), Some("start"));
        assert_eq!(command("text", "mine"), Some(""));
    }
    #[test]
    fn caption_links() {
        let msg = json!({"caption":"Видео","caption_entities":[{"type":"text_link","url":"https://youtu.be/abc"}]});
        assert_eq!(
            links::extract(&user_text(&msg)).unwrap(),
            "https://youtu.be/abc"
        );
    }

    #[test]
    fn options_after_a_hidden_caption_link_use_telegram_offsets() {
        let msg = json!({"caption":"📹 Видео -rus -s russ", "caption_entities":[{
            "type":"text_link", "offset":3,"length":5,"url":"https://youtu.be/abc"
        }]});
        let text = user_text(&msg);
        let (plain, flags) = flags::parse(&text).unwrap();
        assert_eq!(links::extract(plain).unwrap(), "https://youtu.be/abc");
        assert!(matches!(
            job_kind(flags),
            Kind::Russian(Flags {
                dub: true,
                subs: true
            })
        ));
        assert!(matches!(
            job_kind(Flags::default()),
            Kind::Video(1080, None)
        ));
    }
}
