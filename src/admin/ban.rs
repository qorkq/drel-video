use super::*;

// Keep the original notice and custom emoji, including after a database import.
const NOTICE: &str = "❌ Видимо, ты не угодил моему создателю.\nТы заблокирован, моли о пощаде — и быть может, тебя соизволят разблокировать";

async fn notice(app: &App, chat: i64, file: Option<(&str, bool)>) -> Result<Value> {
    let (method, mut rich, entities) = match file {
        Some((id, true)) => (
            "sendAnimation",
            json!({"chat_id":chat,"animation":id,"caption":NOTICE}),
            "caption_entities",
        ),
        Some((id, false)) => (
            "sendVideo",
            json!({"chat_id":chat,"video":id,"caption":NOTICE,"supports_streaming":true}),
            "caption_entities",
        ),
        None => (
            "sendMessage",
            json!({"chat_id":chat,"text":NOTICE}),
            "entities",
        ),
    };
    rich[entities] = json!([{"type":"custom_emoji","offset":0,"length":1,"custom_emoji_id":"5472267631979405211"}]);
    match app.api.call(method, rich.clone()).await {
        Err(err) if bad_request(&err) => {
            rich.as_object_mut().unwrap().remove(entities);
            app.api.call(method, rich).await
        }
        result => result,
    }
}

fn bad_request(err: &anyhow::Error) -> bool {
    err.downcast_ref::<crate::api::TelegramError>()
        .is_some_and(|e| e.code == 400)
}

pub async fn banned_notice(app: &App, chat: i64, uid: i64) -> Result<()> {
    if !app.hit(&format!("banmsg:{uid}"), 1, 30)? {
        return Ok(());
    }
    if let Some(video) = app.setting("ban_video")?.filter(|s| !s.is_empty()) {
        let animation = app.setting("ban_media_kind")?.as_deref() == Some("animation");
        match notice(app, chat, Some((&video, animation))).await {
            Ok(_) => return Ok(()),
            Err(err) if bad_request(&err) => {}
            Err(err) => return Err(err),
        }
    }
    notice(app, chat, None).await?;
    Ok(())
}

pub(super) fn change(app: &App, id: i64, ban: bool) -> Result<String> {
    if id <= 0 || (ban && app.is_admin(id)) {
        return Ok("Администратора заблокировать нельзя.".into());
    }
    let outcome = set(&mut app.db.lock().unwrap(), id, ban)?;
    if ban {
        app.cancel(id, None);
    }
    Ok(outcome)
}

fn set(db: &mut Connection, id: i64, ban: bool) -> Result<String> {
    let tx = db.transaction()?;
    let user = tx
        .query_row(
            "SELECT name,uname,banned FROM users WHERE id=?1",
            [id],
            |r| {
                Ok((
                    user_label(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?),
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    let blocked = user.as_ref().is_some_and(|(_, blocked)| *blocked);
    let who = user
        .map(|(label, _)| format!("{id} · {label}"))
        .unwrap_or_else(|| id.to_string());
    if ban {
        tx.execute(
            "INSERT INTO users(id,banned,created) VALUES (?1,1,?2)
            ON CONFLICT(id) DO UPDATE SET banned=1",
            [id, now()],
        )?;
        tx.execute("DELETE FROM running WHERE user_id=?1", [id])?;
        tx.execute("DELETE FROM state WHERE user_id=?1", [id])?;
    } else {
        tx.execute("UPDATE users SET banned=0 WHERE id=?1", [id])?;
    }
    tx.commit()?;
    Ok(match (ban, blocked) {
        (true, true) => format!("Уже заблокирован — {who}"),
        (true, false) => format!("🚫 Заблокирован — {who}\nРазблокировать — /unban {id}"),
        (false, true) => format!("✅ Разблокирован — {who}"),
        (false, false) => format!("Пользователь не был заблокирован — {who}"),
    })
}

fn list(db: &Connection) -> Result<String> {
    let total: i64 = db.query_row("SELECT count(*) FROM users WHERE banned=1", [], |r| {
        r.get(0)
    })?;
    if total == 0 {
        return Ok("Заблокированных нет.".into());
    }
    let mut text = format!("🚫 Заблокировано {total}\n");
    let mut stmt =
        db.prepare("SELECT id,name,uname FROM users WHERE banned=1 ORDER BY id LIMIT 60")?;
    let mut shown = 0;
    for row in stmt.query_map([], |r| {
        Ok(format!(
            "\n{} · {}",
            r.get::<_, i64>(0)?,
            user_label(&r.get::<_, String>(1)?, &r.get::<_, String>(2)?)
        ))
    })? {
        let line = row?;
        if text.encode_utf16().count() + line.encode_utf16().count() > 3900 {
            break;
        }
        text.push_str(&line);
        shown += 1;
    }
    if total > shown {
        text.push_str(&format!("\n… и ещё {}", total - shown));
    }
    Ok(text)
}

async fn set_video(app: &App, msg: &Value, uid: i64) -> Result<String> {
    let Some((id, animation)) = [msg, &msg["reply_to_message"]]
        .into_iter()
        .find_map(|source| {
            source["video"]["file_id"]
                .as_str()
                .map(|id| (id, false))
                .or_else(|| source["animation"]["file_id"].as_str().map(|id| (id, true)))
        })
    else {
        return Ok("Пришлите видео или GIF с подписью /setbanvideo либо ответьте этой командой на вложение.".into());
    };
    let sent = match notice(app, uid, Some((id, animation))).await {
        Ok(v) => v,
        Err(_) => {
            return Ok(
                "⚠️ Не удалось отправить видео. Пришлите его с подписью /setbanvideo.".into(),
            );
        }
    };
    let kind = if animation { "animation" } else { "video" };
    let file = sent[kind]["file_id"]
        .as_str()
        .context("Telegram не вернул file_id")?;
    app.set_setting("ban_video", file)?;
    app.set_setting("ban_media_kind", kind)?;
    Ok("✅ Видео для блокировок сохранено. Выше показано сообщение для заблокированного пользователя.".into())
}

pub(super) async fn command(app: &App, msg: &Value, uid: i64, cmd: &str) -> Result<()> {
    let response = match cmd {
        "banlist" => list(&app.db.lock().unwrap())?,
        "setbanvideo" => set_video(app, msg, uid).await?,
        _ => {
            let id = msg["text"]
                .as_str()
                .or_else(|| msg["caption"].as_str())
                .unwrap_or_default()
                .split_whitespace()
                .nth(1)
                .and_then(|n| n.parse::<i64>().ok());
            match id {
                Some(n) if app.is_admin(n) && cmd == "ban" => {
                    "Администратора заблокировать нельзя.".into()
                }
                Some(n) if (1000..=4_503_599_627_370_495).contains(&n) => {
                    change(app, n, cmd == "ban")?
                }
                _ => format!(
                    "Укажите Telegram ID, например /{cmd} 123456789\nСписок заблокированных — /banlist."
                ),
            }
        }
    };
    reply(app, msg, &response).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preemptive_ban_releases_lock() -> Result<()> {
        let mut db = crate::db::open(std::path::Path::new(":memory:"))?;
        db.execute("INSERT INTO running(user_id,token) VALUES(1234,'job')", [])?;
        set(&mut db, 1234, true)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM running", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert!(list(&db)?.contains("1234"));
        set(&mut db, 1234, false)?;
        assert_eq!(list(&db)?, "Заблокированных нет.");
        Ok(())
    }
}
