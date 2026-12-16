use super::*;

pub(super) async fn preview(app: &App, uid: i64, msg: &Value) -> Result<()> {
    // The preview is also the immutable source for delivery. Edits to the
    // administrator's original post cannot silently change confirmed content.
    let copied = app
        .api
        .call(
            "copyMessage",
            json!({
                "chat_id":uid,"from_chat_id":uid,"message_id":msg["message_id"]
            }),
        )
        .await;
    let Some(source) = copied.ok().and_then(|m| m["message_id"].as_i64()) else {
        set_state(app, uid, "bc")?;
        return say(app,uid,"Не удалось скопировать сообщение. Пришлите текст, фото или видео либо нажмите /cancel.").await;
    };
    let total: i64 = app.db.lock().unwrap().query_row(
        "SELECT count(*) FROM users WHERE banned=0 AND id>0",
        [],
        |r| r.get(0),
    )?;
    set_state(app, uid, &format!("bc:{source}"))?;
    show(
        app,
        uid,
        None,
        Screen::new(
            format!("📣 Предпросмотр выше. Получателей сейчас {total}. Отправить это сообщение?"),
            vec![vec![
                button(format!("Отправить · {total}"), format!("ad:bcok:{source}")),
                button("Отмена", format!("ad:bcx:{source}")),
            ]],
        ),
    )
    .await
}

pub(super) fn claim(db: &Connection, uid: i64, source: i64) -> Result<bool> {
    Ok(source > 0
        && db.execute(
            "DELETE FROM state WHERE user_id=?1 AND kind=?2 AND at>=?3",
            params![uid, format!("bc:{source}"), now() - 3600],
        )? == 1)
}

fn targets(db: &Connection) -> Result<Vec<i64>> {
    let mut stmt = db.prepare("SELECT id FROM users WHERE banned=0 AND id>0 ORDER BY id")?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) async fn start(app: &App, admin: i64, message: i64, source: i64) -> Result<()> {
    let recipients = targets(&app.db.lock().unwrap())?;
    let app = app.clone();
    tokio::spawn(async move {
        let _ = show(
            &app,
            admin,
            Some(message),
            Screen::new("📣 Рассылка началась…", vec![]),
        )
        .await;
        let mut ok = 0;
        let mut fail = 0;
        for id in recipients {
            let result = app
                .api
                .call(
                    "copyMessage",
                    json!({
                        "chat_id":id,"from_chat_id":admin,"message_id":source,
                    }),
                )
                .await;
            if result.is_ok() {
                ok += 1
            } else {
                fail += 1
            }
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        }
        let text = format!("📣 Рассылка завершена\n\n✅ Доставлено {ok}\n⚠️ Не доставлено {fail}");
        if show(&app, admin, Some(message), Screen::new(&text, vec![]))
            .await
            .is_err()
        {
            let _ = say(&app, admin, &text).await;
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn broadcast_needs_current_preview_and_single_use_confirmation() -> Result<()> {
        let db = crate::db::open(std::path::Path::new(":memory:"))?;
        db.execute(
            "INSERT INTO state(user_id,kind,at) VALUES (10,'bc:45',?1)",
            [now()],
        )?;
        db.execute(
            "INSERT INTO users(id,banned) VALUES (8,1),(9,0),(10,0),(-200,0)",
            [],
        )?;
        assert_eq!(targets(&db)?, vec![9, 10]);
        assert!(!claim(&db, 10, 44)?);
        assert!(!claim(&db, 9, 45)?);
        assert!(claim(&db, 10, 45)?);
        assert!(!claim(&db, 10, 45)?);
        Ok(())
    }
}
