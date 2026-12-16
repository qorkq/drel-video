use super::*;

const DAY: i64 = 86_400;
const GROUPS: [&str; 5] = ["n", "w", "d", "x", "a"];
const LABELS: [&str; 5] = ["🆕 Новые", "🛠 В работе", "✅ Готово", "🚫 Отклонено", "Все"];
const KINDS: [(&str, &str, &str); 4] = [
    ("a", "Все", ""),
    ("s", "💬", "support"),
    ("i", "💡", "idea"),
    ("b", "🐞", "bug"),
];

fn ago(ts: i64) -> String {
    match now().saturating_sub(ts) {
        0..60 => "только что".into(),
        s @ 60..3600 => format!("{} мин назад", s / 60),
        s @ 3600..DAY => format!("{} ч назад", s / 3600),
        s if s >= DAY && ts > 0 => format!("{} дн. назад", s / DAY),
        _ => "—".into(),
    }
}

fn counts(db: &Connection, kind: &str) -> Result<[i64; 5]> {
    Ok(db.query_row(
        "SELECT count(*) FILTER(WHERE status='new'),
                count(*) FILTER(WHERE status IN ('work','waiting')),
                count(*) FILTER(WHERE status IN ('done','added','fixed')),
                count(*) FILTER(WHERE status IN ('rejected','norepro','notbug','dup','closed')),
                count(*) FROM feedback WHERE ?1='' OR kind=?1",
        [kind],
        |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?]),
    )?)
}

fn home_button() -> Value {
    button("‹ В меню", "ad:home")
}

pub(super) fn overview(db: &Connection, detailed: bool) -> Result<Screen> {
    let t = now();
    let (users,new_day,new_week,day,week,banned): (i64,i64,i64,i64,i64,i64) = db.query_row(
        "SELECT count(*), count(*) FILTER(WHERE created>?1),count(*) FILTER(WHERE created>?2),
                count(*) FILTER(WHERE last>?1),count(*) FILTER(WHERE last>?2),count(*) FILTER(WHERE banned)
         FROM users", [t-DAY,t-7*DAY], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
    )?;
    let (downloads, daily, weekly, monthly): (i64, i64, i64, i64) = db.query_row(
        "SELECT count(*),count(*) FILTER(WHERE at>?1),count(*) FILTER(WHERE at>?2),
                count(*) FILTER(WHERE at>?3) FROM events",
        [t - DAY, t - 7 * DAY, t - 30 * DAY],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let [new, work, done, declined, total] = counts(db, "")?;
    let summary = format!("Обращений {total} · 🆕 {new} · 🛠 {work} · ✅ {done} · 🚫 {declined}");
    if !detailed {
        return Ok(Screen::new(
            format!(
                "⚙️ Админ-панель\n\n{summary}\n👥 Пользователей {users}, за сутки активны {day}\n📥 Скачиваний {downloads}, за сутки {daily}"
            ),
            vec![
                vec![
                    button("📊 Статистика", "ad:stats"),
                    button(format!("💬 Обращения · {new}"), "ad:t:n:0:a"),
                ],
                vec![
                    button("👥 Пользователи", "ad:u:0"),
                    button("📣 Рассылка", "ad:bc"),
                ],
                vec![
                    button("⚙️ Инструменты", "ad:tools"),
                    button("↻ Обновить", "ad:home"),
                ],
            ],
        ));
    }
    let (support, idea, bug, added, fixed): (i64, i64, i64, i64, i64) = db.query_row(
        "SELECT count(*) FILTER(WHERE kind='support'),count(*) FILTER(WHERE kind='idea'),
                count(*) FILTER(WHERE kind='bug'),count(*) FILTER(WHERE status='added'),
                count(*) FILTER(WHERE status='fixed') FROM feedback",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let mut statement = db.prepare(
        "SELECT platform,count(*) AS n FROM events WHERE at>?1 GROUP BY platform ORDER BY n DESC,platform LIMIT 8",
    )?;
    let mut top = String::new();
    let mut max = 0;
    for row in statement.query_map([t - 30 * DAY], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })? {
        let (platform, count) = row?;
        max = max.max(count);
        let width = ((8 * count + max / 2) / max).clamp(1, 8) as usize;
        top.push_str(&format!(
            "\n{}{} {} · {count}",
            "▰".repeat(width),
            "▱".repeat(8 - width),
            excerpt(&platform, 40)
        ));
    }
    if top.is_empty() {
        top.push_str("\nПока нет данных")
    }
    Ok(Screen::new(
        format!(
            "📊 Статистика\n\n👥 Пользователей {users} · заблокировано {banned}\nНовые за сутки {new_day}, за неделю {new_week}\nАктивные за сутки {day}, за неделю {week}\n\n📥 Скачиваний {downloads}\nЗа сутки {daily}, за неделю {weekly}, за месяц {monthly}\n\nПлатформы за 30 дней{top}\n\n{summary}\n💬 Вопросов {support}\n💡 Идей {idea}, добавлено {added}\n🐞 Багов {bug}, исправлено {fixed}"
        ),
        vec![vec![home_button(), button("↻ Обновить", "ad:stats")]],
    ))
}

fn page_bounds(total: i64, size: i64, page: i64) -> (i64, i64) {
    let pages = (1 + (total - 1) / size).max(1);
    (page.clamp(0, pages - 1), pages)
}

fn nav(page: i64, pages: i64, data: impl Fn(i64) -> String) -> Vec<Value> {
    let mut row = vec![];
    if page > 0 {
        row.push(button("◀", data(page - 1)))
    }
    row.push(button(format!("{}/{}", page + 1, pages), data(page)));
    if page + 1 < pages {
        row.push(button("▶", data(page + 1)))
    }
    row
}

pub(super) fn tickets_list(db: &Connection, filter: &str, page: i64, kf: &str) -> Result<Screen> {
    let (key, _, kind) = KINDS
        .iter()
        .copied()
        .find(|(k, _, _)| *k == kf)
        .unwrap_or(KINDS[0]);
    let counts = counts(db, kind)?;
    let index = GROUPS.iter().position(|s| *s == filter).unwrap_or(4);
    let selected = GROUPS[index];
    let (page, pages) = page_bounds(counts[index], 6, page);
    let tabs: Vec<_> = (0..5)
        .map(|i| {
            let dot = if i == index { "• " } else { "" };
            button(
                format!("{dot}{} {}", LABELS[i], counts[i]),
                format!("ad:t:{}:0:{key}", GROUPS[i]),
            )
        })
        .collect();
    let mut rows = vec![
        tabs[..3].to_vec(),
        tabs[3..].to_vec(),
        KINDS
            .iter()
            .map(|(k, l, _)| {
                button(
                    format!("{}{l}", if key == *k { "• " } else { "" }),
                    format!("ad:t:{selected}:0:{k}"),
                )
            })
            .collect(),
    ];
    let mut statement = db.prepare(
        "SELECT coalesce(nullif(num,0),id),kind,status,body,at FROM feedback
         WHERE (?1='' OR kind=?1) AND (
            ?2='a' OR (?2='n' AND status='new') OR (?2='w' AND status IN ('work','waiting'))
            OR (?2='d' AND status IN ('done','added','fixed'))
            OR (?2='x' AND status IN ('rejected','norepro','notbug','dup','closed')))
         ORDER BY at DESC,id DESC LIMIT 6 OFFSET ?3",
    )?;
    let list = statement.query_map(params![kind, selected, page * 6], |r| {
        let num: i64 = r.get(0)?;
        let kind: String = r.get(1)?;
        let (_, status) = tickets::status(&kind, &r.get::<_, String>(2)?);
        let body = r
            .get::<_, String>(3)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let icon = status.split_whitespace().next().unwrap_or_default();
        let topic = tickets::subject(&kind)
            .split_whitespace()
            .next()
            .unwrap_or_default();
        Ok(vec![button(
            format!(
                "{icon} {topic} #{num} · {} · {}",
                excerpt(&body, 22),
                ago(r.get(4)?)
            ),
            format!("ad:tv:{num}"),
        )])
    })?;
    for row in list {
        rows.push(row?)
    }
    let shown = rows.len() - 3;
    rows.push(nav(page, pages, |p| format!("ad:t:{selected}:{p}:{key}")));
    rows.push(vec![home_button()]);
    Ok(Screen::new(
        format!("💬 Обращения · показано {shown} из {}", counts[index]),
        rows,
    ))
}

fn ban_button(id: i64, banned: bool, num: i64) -> Value {
    button(
        if banned {
            "Разбанить"
        } else {
            "Забанить"
        },
        format!("ad:ub:{id}:{}:{num}", i64::from(!banned)),
    )
}

pub(super) fn ticket(db: &Connection, num: i64) -> Result<Screen> {
    let back = button("‹ К списку", "ad:t:a:0:a");
    let Some(t) = tickets::get(db, num)? else {
        return Ok(Screen::new("Обращение не найдено", vec![vec![back]]));
    };
    let (_, current) = tickets::status(&t.kind, &t.status);
    let mut rows = vec![];
    for pair in tickets::flow(&t.kind).chunks(2) {
        rows.push(
            pair.iter()
                .map(|code| {
                    let (name, label) = tickets::status(&t.kind, code);
                    button(
                        format!("{}{label}", if name == t.status { "● " } else { "" }),
                        format!("ad:ts:{num}:{code}"),
                    )
                })
                .collect(),
        );
    }
    rows.push(vec![
        button("Ответить", format!("ad:tr:{num}")),
        ban_button(t.uid, t.banned, num),
    ]);
    rows.push(vec![back, home_button()]);
    Ok(Screen::new(
        format!(
            "{} #{num} · {current}\n{} · ID {}\n{} МСК\n\n{}",
            tickets::subject(&t.kind),
            user_label(&t.name, &t.uname),
            t.uid,
            t.created,
            t.body
        ),
        rows,
    ))
}

pub(super) fn users(db: &Connection, page: i64) -> Result<Screen> {
    let total = db.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?;
    let (page, pages) = page_bounds(total, 8, page);
    let mut rows = vec![];
    let mut statement = db.prepare(
        "SELECT id,name,uname,downloads,last,banned FROM users ORDER BY last DESC,id DESC LIMIT 8 OFFSET ?1",
    )?;
    for row in statement.query_map([page * 8], |r| {
        let id: i64 = r.get(0)?;
        let name: String = r.get(1)?;
        let who = user_label(&name, &r.get::<_, String>(2)?);
        let downloads: i64 = r.get(3)?;
        let ban = if r.get::<_, bool>(5)? { "🚫 " } else { "" };
        Ok(vec![button(
            format!(
                "{ban}{} · {downloads}↓ · {}",
                excerpt(&who, 34),
                ago(r.get(4)?)
            ),
            format!("ad:uv:{id}"),
        )])
    })? {
        rows.push(row?)
    }
    rows.push(nav(page, pages, |p| format!("ad:u:{p}")));
    rows.push(vec![home_button()]);
    Ok(Screen::new(
        format!("👥 Пользователей {total}\nСначала те, кто недавно был активен."),
        rows,
    ))
}

pub(super) fn user(db: &Connection, id: i64) -> Result<Screen> {
    let back = button("‹ К списку", "ad:u:0");
    let user = db.query_row(
        "SELECT name,uname,banned,downloads,
                CASE WHEN created>0 THEN strftime('%d.%m.%Y %H:%M',created,'unixepoch','+3 hours') ELSE '—' END,
                CASE WHEN last>0 THEN strftime('%d.%m.%Y %H:%M',last,'unixepoch','+3 hours') ELSE '—' END,
                (SELECT count(*) FROM feedback WHERE user_id=?1)
         FROM users WHERE id=?1", [id], |r|{
            let label = user_label(&r.get::<_,String>(0)?,&r.get::<_,String>(1)?);
            let banned:bool = r.get(2)?;
            let n:i64 = r.get(3)?;
            let created:String = r.get(4)?;
            let last:String = r.get(5)?;
            let total:i64 = r.get(6)?;
            let mark = if banned {" · 🚫 заблокирован"} else {""};
            Ok((format!("👤 {label}\nID {id}{mark}\n\nПервый вход (МСК) — {created}\nПоследняя активность (МСК) — {last}\nОбращений {total} · скачиваний {n}"),banned))
        },
    ).optional()?;
    let Some((mut text, banned)) = user else {
        return Ok(Screen::new("Пользователь не найден", vec![vec![back]]));
    };
    let mut stmt = db.prepare("SELECT platform,count(*) AS n FROM events WHERE user_id=?1 GROUP BY platform ORDER BY n DESC LIMIT 4")?;
    for row in stmt.query_map([id], |r| {
        Ok(format!(
            "\n{} · {}",
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?
        ))
    })? {
        text.push_str(&row?);
    }
    Ok(Screen::new(
        text,
        vec![
            vec![
                button("Написать", format!("ad:um:{id}")),
                ban_button(id, banned, 0),
            ],
            vec![back, home_button()],
        ],
    ))
}

pub(super) async fn tools(app: &App, uid: i64) -> Result<Screen> {
    let sub = app.subscription_required()?;
    let inline = app.setting("inline_fb")?.as_deref() == Some("1");
    let live: i64 = app
        .db
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM running", [], |r| r.get(0))?;
    let channel = app.channel();
    let mode = |value| {
        if value {
            "включено"
        } else {
            "выключено"
        }
    };
    let toggle = |value| {
        if value {
            "Выключить"
        } else {
            "Включить"
        }
    };
    let mut rows = vec![];
    let subscription = if channel.is_empty() {
        "Канал не задан. Для проверки подписки укажите REQUIRED_CHANNEL.".to_owned()
    } else {
        let probe = if app
            .api
            .call("getChatMember", json!({"chat_id":channel,"user_id":uid}))
            .await
            .is_ok()
        {
            "✅ Проверка работает."
        } else {
            "⚠️ Проверьте, что бот назначен администратором канала."
        };
        rows.push(vec![button(
            format!("{} проверку подписки", toggle(sub)),
            "ad:sub",
        )]);
        format!("Проверять подписку на {channel} — {}\n{probe}", mode(sub))
    };
    rows.extend([
        vec![button(
            format!("{} загрузку после выбора", toggle(inline)),
            "ad:ifb",
        )],
        vec![button("Обновить меню команд", "ad:cmds")],
        vec![button("Обновить иконки", "ad:emj")],
        vec![home_button()],
    ]);
    Ok(Screen::new(
        format!(
            "⚙️ Инструменты\n\nЗагрузок сейчас {live} из {}\nНа человека одна загрузка за раз, до 8 ссылок в минуту, 3 отмены за 15 секунд и 120 загрузок в сутки.\n\n{subscription}\n\nПодготовка видео после выбора в inline — {}\nВ @BotFather для /setinlinefeedback выберите Enabled (100%).\n\nЧтобы сменить обложку, пришлите фото с подписью /setcover.",
            app.max_parallel(),
            mode(inline)
        ),
        rows,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn button_data(screen: &Screen) -> Vec<&str> {
        screen
            .rows
            .iter()
            .flatten()
            .map(|b| b["callback_data"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn unset_channel_ignores_imported_gate_and_hides_toggle() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let app = App::assemble(
            crate::api::Api::test_client(listener.local_addr()?),
            crate::db::open(Path::new(":memory:"))?,
            crate::egress::Proxy::start().await?,
            vec![1],
            1,
            String::new(),
            1,
        )?;
        app.set_setting("sub_required", "1")?;
        assert!(!app.subscription_required()?);
        let exercise = async {
            assert!(app.allowed(2).await?);
            let screen = tools(&app, 1).await?;
            assert!(!button_data(&screen).contains(&"ad:sub"));
            assert!(button_data(&screen).contains(&"ad:ifb"));
            Ok(())
        };
        tokio::select! {
            result = exercise => result,
            _ = listener.accept() => panic!("No Telegram membership lookup without a channel"),
        }
    }

    #[test]
    fn screens_support_imported_statuses_platform_statistics_and_pagination() -> Result<()> {
        let db = crate::db::open(Path::new(":memory:"))?;
        for detailed in [false, true] {
            assert!(overview(&db, detailed)?.text.contains("Обращений 0"));
        }
        let t = now();
        for user in 1..=12 {
            db.execute("INSERT INTO users(id,name,uname,created,last,downloads) VALUES (?1,'Аня','user',?2,?3,1)",
                [user,t-2*DAY,t-user])?;
            db.execute(
                "INSERT INTO events(user_id,platform,kind,at) VALUES (?1,'YouTube','video',?2)",
                [user, t - user],
            )?;
            db.execute("INSERT INTO feedback(user_id,kind,at,num,body) VALUES (?1,'bug',?2,?3,'не загружается')",
                [user,t-user,50_000+user])?;
        }
        db.execute("UPDATE feedback SET status='fixed' WHERE user_id=1", [])?;
        db.execute(
            "UPDATE feedback SET kind='support',status='waiting' WHERE user_id=2",
            [],
        )?;
        assert_eq!(counts(&db, "")?, [10, 1, 1, 0, 12]);
        assert_eq!(counts(&db, "bug")?, [10, 0, 1, 0, 11]);
        let stats = overview(&db, true)?;
        assert!(stats.text.contains("YouTube · 12"));
        assert!(stats.text.contains("исправлено 1"));
        assert!(button_data(&users(&db, i64::MAX)?).contains(&"ad:uv:12"));
        assert!(user(&db, 1)?.text.contains("YouTube · 1"));
        let filtered = tickets_list(&db, "w", 0, "s")?;
        assert!(button_data(&filtered).contains(&"ad:tv:50002"));
        assert!(!button_data(&filtered).contains(&"ad:tv:50001"));
        let first = tickets_list(&db, "n", -1, "b")?;
        assert!(button_data(&first).contains(&"ad:t:n:1:b"));
        assert!(button_data(&ticket(&db, 50001)?).contains(&"ad:ts:50001:f"));
        assert!(button_data(&ticket(&db, 50002)?).contains(&"ad:ts:50002:k"));
        assert!(!button_data(&ticket(&db, 50002)?).contains(&"ad:ts:50002:f"));
        Ok(())
    }
}
