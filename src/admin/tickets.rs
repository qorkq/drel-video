use super::*;

pub(super) fn subject(kind: &str) -> &'static str {
    match kind {
        "idea" => "💡 Идея",
        "bug" => "🐞 Баг",
        _ => "💬 Поддержка",
    }
}

pub(super) fn flow(kind: &str) -> &'static [&'static str] {
    match kind {
        "idea" => &["n", "w", "a", "r", "u", "c"],
        "bug" => &["n", "w", "f", "p", "b", "u", "c"],
        _ => &["n", "w", "k", "d", "u", "c"],
    }
}

pub(super) fn status(kind: &str, code: &str) -> (&'static str, &'static str) {
    match code {
        "w" | "work" if kind == "idea" => ("work", "🛠 Рассматриваем"),
        "w" | "work" => ("work", "🛠 В работе"),
        "d" | "done" => ("done", "✅ Решено"),
        "a" | "added" => ("added", "✅ Добавлено"),
        "r" | "rejected" => ("rejected", "❌ Отказано"),
        "u" | "dup" if kind == "support" => ("dup", "♻️ Уже отвечали"),
        "u" | "dup" if kind == "bug" => ("dup", "♻️ Уже известно"),
        "u" | "dup" => ("dup", "♻️ Уже было"),
        "f" | "fixed" => ("fixed", "✅ Исправлено"),
        "p" | "norepro" => ("norepro", "🔍 Не воспроизводится"),
        "b" | "notbug" => ("notbug", "ℹ️ Не баг"),
        "k" | "waiting" => ("waiting", "⏳ Ждём ответа"),
        "c" | "closed" => ("closed", "🗄 Закрыто"),
        _ if kind == "idea" => ("new", "🆕 Новая"),
        _ if kind == "bug" => ("new", "🆕 Новый"),
        _ => ("new", "🆕 Новое"),
    }
}

pub(super) struct Ticket {
    pub id: i64,
    pub num: i64,
    pub uid: i64,
    pub kind: String,
    pub name: String,
    pub uname: String,
    pub status: String,
    pub body: String,
    pub created: String,
    pub banned: bool,
}

pub(super) fn get(db: &Connection, num: i64) -> Result<Option<Ticket>> {
    Ok(db
        .query_row(
            "SELECT f.id,coalesce(nullif(f.num,0), f.id),f.user_id,f.kind,f.name,f.uname,
                f.status,f.body,strftime('%d.%m.%Y %H:%M',f.at,'unixepoch','+3 hours'),
                coalesce(u.banned,0)
         FROM feedback f LEFT JOIN users u ON u.id=f.user_id
         WHERE f.num=?1 OR (f.num=0 AND f.id=?1) ORDER BY f.num DESC LIMIT 1",
            [num],
            |r| {
                Ok(Ticket {
                    id: r.get(0)?,
                    num: r.get(1)?,
                    uid: r.get(2)?,
                    kind: r.get(3)?,
                    name: r.get(4)?,
                    uname: r.get(5)?,
                    status: r.get(6)?,
                    body: r.get(7)?,
                    created: r.get(8)?,
                    banned: r.get(9)?,
                })
            },
        )
        .optional()?)
}

pub(super) async fn ask(app: &App, uid: i64, kind: &str) -> Result<()> {
    let prompt = match kind {
        "idea" => "Расскажите одним сообщением, чего не хватает боту или что можно улучшить.",
        "bug" => {
            "Что пошло не так? Пришлите описание, ссылку на видео и, если возможно, скриншот одним сообщением."
        }
        _ => {
            "Опишите вопрос одним сообщением. Можно приложить скриншот или ссылку. Ответ придёт сюда."
        }
    };
    set_state(app, uid, kind)?;
    show(
        app,
        uid,
        None,
        Screen::new(
            format!("{}\n\n{prompt}", subject(kind)),
            vec![vec![button("Отмена", "fb:x")]],
        ),
    )
    .await
}

enum Submitted {
    Expired,
    Wait,
    Created(Ticket),
}

// Consume exactly one pending request. Parallel Telegram updates cannot both
// create a ticket for the same prompt, or reuse its randomly assigned number.
fn insert(db: &mut Connection, msg: &Value, uid: i64, kind: &str) -> Result<Submitted> {
    let tx = db.transaction()?;
    let t = now();
    if tx.execute(
        "DELETE FROM state WHERE user_id=?1 AND kind=?2 AND at>=?3",
        params![uid, kind, t - 3600],
    )? == 0
    {
        return Ok(Submitted::Expired);
    }
    let recent: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM feedback WHERE user_id=?1 AND at>?2)",
        [uid, t - 20],
        |r| r.get(0),
    )?;
    if recent {
        // Drop rolls back the state change, allowing the user to retry.
        return Ok(Submitted::Wait);
    }
    let mut num = 0;
    for attempt in 0..50 {
        let start = if attempt < 25 { 10_000 } else { 100_000 };
        let candidate: i64 =
            tx.query_row("SELECT ?1+abs(random()%(9*?1))", [start], |r| r.get(0))?;
        let taken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM feedback WHERE num=?1 OR (num=0 AND id=?1))",
            [candidate],
            |r| r.get(0),
        )?;
        if !taken {
            num = candidate;
            break;
        }
    }
    anyhow::ensure!(num != 0, "не удалось выбрать номер обращения");
    let body = excerpt(
        msg["text"]
            .as_str()
            .or_else(|| msg["caption"].as_str())
            .unwrap_or("[вложение без текста]"),
        1500,
    );
    tx.execute(
        "INSERT INTO feedback(user_id,kind,at,num,status,body,name,uname)
         VALUES (?1,?2,?3,?4,'new',?5,?6,?7)",
        params![
            uid,
            kind,
            t,
            num,
            body,
            excerpt(field(&msg["from"], "first_name"), 60),
            field(&msg["from"], "username")
        ],
    )?;
    let record = get(&tx, num)?.context("не удалось открыть обращение")?;
    tx.commit()?;
    Ok(Submitted::Created(record))
}

pub(super) async fn submit(app: &App, msg: &Value, uid: i64, kind: &str) -> Result<bool> {
    let result = insert(&mut app.db.lock().unwrap(), msg, uid, kind)?;
    let ticket = match result {
        Submitted::Expired => return Ok(false),
        Submitted::Wait => {
            say(
                app,
                uid,
                "⏳ Подождите 20 секунд между обращениями и отправьте сообщение ещё раз.",
            )
            .await?;
            return Ok(true);
        }
        Submitted::Created(record) => record,
    };
    for &admin in app.admin_ids() {
        // A missing private conversation with one admin must not discard the
        // ticket, its attachment mapping for the other admins, or the receipt.
        let _ = notify(app, admin, msg, &ticket).await;
    }
    say(
        app,
        uid,
        &format!(
            "✅ Обращение #{} отправлено. Спасибо! Ответ придёт в этот чат.",
            ticket.num
        ),
    )
    .await?;
    Ok(true)
}

async fn notify(app: &App, admin: i64, msg: &Value, ticket: &Ticket) -> Result<()> {
    let num = ticket.num;
    let (done, code) = match ticket.kind.as_str() {
        "idea" => ("Добавлено", "a"),
        "bug" => ("Исправлено", "f"),
        _ => ("Решено", "d"),
    };
    let text = format!(
        "{} #{num}\nОт кого — {} · ID {}\n\n{}\n\nОтветьте на это сообщение, чтобы написать пользователю.",
        subject(&ticket.kind),
        user_label(&ticket.name, &ticket.uname),
        ticket.uid,
        excerpt(&ticket.body, 700)
    );
    let buttons = vec![
        button(
            if ticket.kind == "idea" {
                "Рассмотреть"
            } else {
                "В работу"
            },
            format!("ad:ts:{num}:w"),
        ),
        button(done, format!("ad:ts:{num}:{code}")),
        button("Открыть", format!("ad:tv:{num}")),
    ];
    let sent = app
        .api
        .call(
            "sendMessage",
            json!({
                "chat_id":admin, "text":text, "reply_markup":{"inline_keyboard":[buttons]},
                "link_preview_options":{"is_disabled":true},
            }),
        )
        .await?;
    let remember = |sent: &Value| -> Result<i64> {
        let id = sent["message_id"]
            .as_i64()
            .context("нет номера сообщения")?;
        app.db.lock().unwrap().execute(
            "INSERT INTO fbmsgs(chat_id,msg_id,fid) VALUES (?1,?2,?3)",
            [admin, id, ticket.id],
        )?;
        Ok(id)
    };
    let head = remember(&sent)?;
    if [
        "photo",
        "video",
        "document",
        "voice",
        "audio",
        "sticker",
        "animation",
        "video_note",
    ]
    .iter()
    .any(|key| !msg[*key].is_null())
    {
        let copy = app
            .api
            .call(
                "copyMessage",
                json!({
                    "chat_id":admin, "from_chat_id":ticket.uid, "message_id":msg["message_id"],
                    "reply_parameters":{"message_id":head,"allow_sending_without_reply":true},
                }),
            )
            .await?;
        remember(&copy)?;
    }
    Ok(())
}

pub(super) fn by_reply(db: &Connection, chat: i64, reply: i64) -> Result<Option<Ticket>> {
    let num: Option<i64> = db
        .query_row(
            "SELECT coalesce(nullif(f.num,0),f.id) FROM fbmsgs m JOIN feedback f ON f.id=m.fid
         WHERE m.chat_id=?1 AND m.msg_id=?2",
            [chat, reply],
            |r| r.get(0),
        )
        .optional()?;
    match num {
        Some(n) => get(db, n),
        None => Ok(None),
    }
}

fn update(db: &Connection, num: i64, code: &str) -> Result<Option<(Ticket, &'static str)>> {
    let Some(ticket) = get(db, num)? else {
        return Ok(None);
    };
    if !flow(&ticket.kind).contains(&code) {
        return Ok(None);
    }
    let (next, label) = status(&ticket.kind, code);
    if db.execute(
        "UPDATE feedback SET status=?1 WHERE id=?2 AND status<>?1",
        params![next, ticket.id],
    )? == 0
    {
        return Ok(None);
    }
    Ok(Some((ticket, label)))
}

pub(super) async fn set_status(app: &App, num: i64, code: &str) -> Result<()> {
    let result = update(&app.db.lock().unwrap(), num, code)?;
    if let Some((ticket, label)) = result {
        let extra = match code {
            "n" | "c" => return Ok(()),
            "k" => "Пришлите подробности через /support.",
            "p" => "Напишите через /bug, как повторить ошибку. Приложите ссылку или скриншот.",
            "b" => "Если остались вопросы, напишите в /support.",
            "f" => "Попробуйте ещё раз. Спасибо, что сообщили об ошибке!",
            "u" if ticket.kind == "idea" => "Эту функцию уже предлагали или она уже доступна.",
            "u" if ticket.kind == "support" => {
                "Загляните в /help. Если ответ не подошёл, напишите в /support."
            }
            "u" => "Мы уже знаем об этой ошибке. Спасибо за сообщение!",
            "r" => "Пока не планируем добавлять эту функцию. Спасибо, что поделились!",
            "d" | "a" => "Спасибо, что помогаете улучшать бота!",
            _ => "Сообщим здесь о результате.",
        };
        let text = format!("{} #{num}\n{label}\n\n{extra}", subject(&ticket.kind));
        let _ = say(app, ticket.uid, &text).await;
    }
    Ok(())
}

pub(super) async fn answer(
    app: &App,
    msg: &Value,
    admin: i64,
    dest: i64,
    ticket: Option<&Ticket>,
) -> Result<()> {
    let title = ticket
        .map(|f| format!("💬 Ответ поддержки по обращению #{}", f.num))
        .unwrap_or_else(|| "💬 Сообщение от поддержки".into());
    let sent = async {
        say(app, dest, &title).await?;
        app.api
            .call(
                "copyMessage",
                json!({
                    "chat_id":dest,"from_chat_id":admin,"message_id":msg["message_id"],
                }),
            )
            .await?;
        anyhow::Ok(())
    }
    .await;
    if sent.is_err() {
        return say(
            app,
            admin,
            "⚠️ Не удалось доставить сообщение пользователю.",
        )
        .await;
    }
    let notice = if let Some(f) = ticket {
        app.db.lock().unwrap().execute(
            "UPDATE feedback SET status='work' WHERE id=?1 AND status='new'",
            [f.id],
        )?;
        format!("✅ Ответ на обращение #{} отправлен.", f.num)
    } else {
        "✅ Сообщение отправлено.".into()
    };
    reply(app, msg, &notice).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn feedback_is_consumed_once_and_scope_of_replies_is_the_admin_chat() -> Result<()> {
        let mut db = crate::db::open(Path::new(":memory:"))?;
        let msg =
            json!({"from":{"first_name":"Тест","username":"tester"},"caption":"Ссылка и скриншот"});
        db.execute(
            "INSERT INTO state(user_id,kind,at) VALUES (10,'bug',?1)",
            [now()],
        )?;
        let Submitted::Created(record) = insert(&mut db, &msg, 10, "bug")? else {
            panic!()
        };
        assert!(record.num >= 10_000);
        assert_eq!(record.body, "Ссылка и скриншот");
        assert_eq!(record.name, "Тест");
        assert!(matches!(
            insert(&mut db, &msg, 10, "bug")?,
            Submitted::Expired
        ));
        db.execute(
            "INSERT INTO fbmsgs(chat_id,msg_id,fid) VALUES (80,12,?1)",
            [record.id],
        )?;
        assert!(by_reply(&db, 81, 12)?.is_none());
        assert_eq!(by_reply(&db, 80, 12)?.unwrap().uid, 10);
        assert!(update(&db, record.num, "a")?.is_none()); // Not a valid bug status.
        assert!(update(&db, record.num, "f")?.is_some());
        assert!(update(&db, record.num, "f")?.is_none()); // No duplicate notifications.
        assert_eq!(get(&db, record.num)?.unwrap().status, "fixed");
        Ok(())
    }

    #[test]
    fn recent_feedback_preserves_the_next_prompt_and_expired_messages_are_ignored() -> Result<()> {
        let mut db = crate::db::open(Path::new(":memory:"))?;
        db.execute(
            "INSERT INTO state(user_id,kind,at) VALUES (10,'idea',?1),(11,'support',?2)",
            [now(), now() - 3602],
        )?;
        db.execute(
            "INSERT INTO feedback(user_id,kind,at,num) VALUES (10,'bug',?1,12345)",
            [now()],
        )?;
        assert!(matches!(
            insert(&mut db, &json!({}), 10, "idea")?,
            Submitted::Wait
        ));
        assert_eq!(read_state(&db, 10)?, "idea");
        assert_eq!(read_state(&db, 11)?, "");
        db.execute("UPDATE feedback SET at=at-21", [])?;
        let Submitted::Created(record) = insert(&mut db, &json!({"photo":[{}]}), 10, "idea")?
        else {
            panic!()
        };
        assert_ne!(record.num, 12345);
        assert_eq!(record.body, "[вложение без текста]");
        assert_eq!(read_state(&db, 10)?, "");
        Ok(())
    }
}
