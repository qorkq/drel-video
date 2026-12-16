//! Private Telegram conversations, support tickets and administrative screens.
//! Keep the Serverless callback format so existing messages still work after import.
mod ban;
mod broadcast;
mod panel;
mod tickets;

use crate::{App, app::now};
use anyhow::{Context, Result};
pub use ban::banned_notice;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

fn field<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj[key].as_str().unwrap_or_default()
}

fn excerpt(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn user_label(name: &str, uname: &str) -> String {
    let name = if name.is_empty() {
        "без имени"
    } else {
        name
    };
    if uname.is_empty() {
        name.to_string()
    } else {
        format!("{name} (@{uname})")
    }
}

fn button(label: impl AsRef<str>, data: impl AsRef<str>) -> Value {
    json!({"text":label.as_ref(),"callback_data":data.as_ref()})
}

struct Screen {
    text: String,
    rows: Vec<Vec<Value>>,
}

impl Screen {
    fn new(text: impl Into<String>, rows: Vec<Vec<Value>>) -> Self {
        Self {
            text: text.into(),
            rows,
        }
    }
}

async fn show(app: &App, chat: i64, msg: Option<i64>, screen: Screen) -> Result<()> {
    if let Some(id) = msg {
        app.edit(chat, id, &screen.text, json!(screen.rows)).await?;
    } else {
        app.api.call("sendMessage",json!({
            "chat_id":chat,"text":screen.text,"reply_markup":{"inline_keyboard":screen.rows},
            "link_preview_options":{"is_disabled":true},
        })).await?;
    }
    Ok(())
}

async fn say(app: &App, chat: i64, text: &str) -> Result<()> {
    app.text(chat, text).await?;
    Ok(())
}

async fn reply(app: &App, msg: &Value, text: &str) -> Result<()> {
    app.api.call("sendMessage",json!({
        "chat_id":msg["chat"]["id"],"text":text,
        "reply_parameters":{"message_id":msg["message_id"],"allow_sending_without_reply":true},
        "link_preview_options":{"is_disabled":true},
    })).await?;
    Ok(())
}

fn set_state(app: &App, uid: i64, kind: &str) -> Result<()> {
    app.db.lock().unwrap().execute(
        "INSERT INTO state(user_id,kind,at) VALUES (?1,?2,?3)
        ON CONFLICT(user_id) DO UPDATE SET kind=excluded.kind,at=excluded.at",
        params![uid, kind, now()],
    )?;
    Ok(())
}

fn read_state(db: &Connection, uid: i64) -> Result<String> {
    db.execute(
        "DELETE FROM state WHERE user_id=?1 AND at<?2 AND kind NOT LIKE 'pend:%'",
        [uid, now() - 3600],
    )?;
    Ok(db
        .query_row("SELECT kind FROM state WHERE user_id=?1", [uid], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or_default())
}

fn consume(app: &App, uid: i64, kind: &str) -> Result<bool> {
    Ok(app.db.lock().unwrap().execute(
        "DELETE FROM state WHERE user_id=?1 AND kind=?2",
        params![uid, kind],
    )? == 1)
}

fn is_feedback(cmd: &str) -> bool {
    matches!(cmd, "support" | "idea" | "bug")
}

async fn input(app: &App, msg: &Value, uid: i64) -> Result<bool> {
    let state = read_state(&app.db.lock().unwrap(), uid)?;
    if app.is_admin(uid) {
        if state == "bc" {
            if consume(app, uid, &state)? {
                broadcast::preview(app, uid, msg).await?;
            }
            return Ok(true);
        }
        if let Some((mode, argument)) = state.split_once(':')
            && matches!(mode, "r" | "m")
            && let Some(n) = positive(argument)
        {
            if !consume(app, uid, &state)? {
                return Ok(true);
            }
            if mode == "r" {
                let ticket = tickets::get(&app.db.lock().unwrap(), n)?;
                if let Some(t) = ticket {
                    tickets::answer(app, msg, uid, t.uid, Some(&t)).await?
                } else {
                    say(app, uid, "Обращение не найдено.").await?
                }
            } else {
                tickets::answer(app, msg, uid, n, None).await?;
            }
            return Ok(true);
        }
        if let Some(id) = msg["reply_to_message"]["message_id"].as_i64() {
            let ticket = tickets::by_reply(&app.db.lock().unwrap(), uid, id)?;
            if let Some(t) = ticket {
                tickets::answer(app, msg, uid, t.uid, Some(&t)).await?;
                return Ok(true);
            }
        }
    }
    if is_feedback(&state) {
        return tickets::submit(app, msg, uid, &state).await;
    }
    Ok(false)
}

pub async fn message(app: &App, msg: &Value, cmd: &str) -> Result<bool> {
    let Some(uid) = msg["from"]["id"].as_i64() else {
        return Ok(false);
    };
    let private = msg["chat"]["type"] == "private" && msg["chat"]["id"] == uid;
    if is_feedback(cmd) {
        if private {
            tickets::ask(app, uid, cmd).await?;
        } else if let Some(chat) = msg["chat"]["id"].as_i64() {
            say(
                app,
                chat,
                "Для обращения в поддержку напишите боту в личные сообщения.",
            )
            .await?;
        }
        return Ok(true);
    }
    if matches!(
        cmd,
        "admin" | "stats" | "ban" | "unban" | "banlist" | "setbanvideo"
    ) {
        if !private || !app.is_admin(uid) {
            return Ok(true);
        }
        if matches!(cmd, "admin" | "stats") {
            let screen = panel::overview(&app.db.lock().unwrap(), cmd == "stats")?;
            show(app, uid, None, screen).await?;
        } else {
            ban::command(app, msg, uid, cmd).await?;
        }
        return Ok(true);
    }
    if private && cmd.is_empty() {
        return input(app, msg, uid).await;
    }
    Ok(false)
}

fn positive(value: &str) -> Option<i64> {
    value.parse().ok().filter(|n: &i64| *n > 0)
}

fn exists(db: &Connection, id: i64, is_ticket: bool) -> Result<bool> {
    if is_ticket {
        return Ok(tickets::get(db, id)?.is_some());
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE id=?1)",
        [id],
        |r| r.get(0),
    )?)
}

async fn delete(app: &App, uid: i64, mid: i64) {
    let _ = app
        .api
        .call("deleteMessage", json!({"chat_id":uid,"message_id":mid}))
        .await;
}

pub async fn callback(app: &App, cq: &Value) -> Result<bool> {
    let data = field(cq, "data");
    if data != "fb:x" && !data.starts_with("ad:") {
        return Ok(false);
    }
    let Some(uid) = cq["from"]["id"].as_i64() else {
        return Ok(true);
    };
    let msg = &cq["message"];
    if msg["chat"]["type"] != "private"
        || msg["chat"]["id"] != uid
        || (data != "fb:x" && !app.is_admin(uid))
    {
        app.toast(cq, "Нет доступа").await;
        return Ok(true);
    }
    let mid = msg["message_id"].as_i64().context("Нет ID сообщения")?;
    if data == "fb:x" {
        app.db.lock().unwrap().execute(
            "DELETE FROM state WHERE user_id=?1 AND kind IN ('support','idea','bug')",
            [uid],
        )?;
        app.toast(cq, "Отменено").await;
        delete(app, uid, mid).await;
        return Ok(true);
    }
    let mut parts = data.split(':').skip(1);
    let action = parts.next().unwrap_or_default();
    let a = parts.next().unwrap_or_default();
    let b = parts.next().unwrap_or_default();
    let c = parts.next().unwrap_or_default();
    let id = positive(a).unwrap_or_default();
    if matches!(action, "bcok" | "bcx") {
        let claimed = broadcast::claim(&app.db.lock().unwrap(), uid, id)?;
        if !claimed {
            app.toast(cq, "Предпросмотр устарел. Создайте рассылку заново.")
                .await;
        } else if action == "bcok" {
            app.toast(cq, "Рассылка началась").await;
            broadcast::start(app, uid, mid, id).await?;
        } else {
            app.toast(cq, "Отменено").await;
            delete(app, uid, mid).await;
        }
        return Ok(true);
    }
    if matches!(action, "tr" | "um" | "bc") {
        if action != "bc" && (id == 0 || !exists(&app.db.lock().unwrap(), id, action == "tr")?) {
            app.toast(cq, "Запись не найдена").await;
            return Ok(true);
        }
        let (kind,prompt)=match action {
            "tr" => (format!("r:{id}"),format!("💬 Пришлите ответ на обращение #{id} одним сообщением. Можно добавить вложение.")),
            "um" => (format!("m:{id}"),format!("💬 Пришлите сообщение для пользователя {id}. Можно добавить вложение.")),
            _ => ("bc".into(),"📣 Пришлите текст, фото или видео для рассылки. Я покажу предпросмотр и попрошу подтвердить отправку.".into()),
        };
        set_state(app, uid, &kind)?;
        app.toast(cq, "").await;
        say(app, uid, &format!("{prompt}\n/cancel — отмена")).await?;
        return Ok(true);
    }
    if action == "cmds" || action == "emj" {
        app.toast(cq, "Обновляю…").await;
        let result = if action == "cmds" {
            app.set_commands()
                .await
                .map(|_| "✅ Меню команд обновлено.".to_owned())
        } else {
            app.refresh_emojis()
                .await
                .map(|n| format!("✅ Найдено иконок — {n}."))
        };
        say(
            app,
            uid,
            result
                .as_deref()
                .unwrap_or("Не удалось обновить настройки Telegram."),
        )
        .await?;
        return Ok(true);
    }
    if matches!(action, "tools" | "sub" | "ifb") {
        if action == "sub" && app.channel().is_empty() {
            // A previously sent keyboard can outlive a channel configuration.
            app.toast(cq, "Сначала укажите REQUIRED_CHANNEL в настройках бота.")
                .await;
        } else if action != "tools" {
            let (key, default) = if action == "sub" {
                ("sub_required", "1")
            } else {
                ("inline_fb", "0")
            };
            let on = app.setting(key)?.as_deref().unwrap_or(default) == "1";
            app.set_setting(key, if on { "0" } else { "1" })?;
            app.toast(
                cq,
                if on {
                    "Выключено"
                } else {
                    "Включено"
                },
            )
            .await;
        } else {
            app.toast(cq, "").await;
        }
        let screen = panel::tools(app, uid).await?;
        show(app, uid, Some(mid), screen).await?;
        return Ok(true);
    }
    if action == "ub" {
        let exists = exists(&app.db.lock().unwrap(), id, false)?;
        if id == 0 || !matches!(b, "0" | "1") || !exists {
            app.toast(cq, "Пользователь не найден").await;
            return Ok(true);
        }
        let notice = ban::change(app, id, b == "1")?;
        app.toast(cq, &excerpt(&notice, 90)).await;
    } else {
        app.toast(cq, "").await;
        if action == "ts" && id > 0 {
            tickets::set_status(app, id, b).await?;
        }
    }
    let screen = {
        let db = app.db.lock().unwrap();
        match action {
            "home" | "stats" => panel::overview(&db, action == "stats")?,
            "t" => panel::tickets_list(&db, a, b.parse().unwrap_or(0), c)?,
            "tv" | "ts" => panel::ticket(&db, id)?,
            "u" => panel::users(&db, id)?,
            "uv" => panel::user(&db, id)?,
            "ub" => match positive(c) {
                Some(num) => panel::ticket(&db, num)?,
                None => panel::user(&db, id)?,
            },
            _ => return Ok(true),
        }
    };
    show(app, uid, Some(mid), screen).await?;
    Ok(true)
}
