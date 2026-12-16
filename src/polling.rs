//! Persist each batch before acknowledging it with the next getUpdates offset.
use crate::{App, api::TelegramError};
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{task::JoinSet, time::sleep};

fn persist(app: &App, updates: &[Value]) -> Result<i64> {
    let mut conn = app.db.lock().unwrap();
    let tx = conn.transaction()?;
    let mut next = 0;
    for update in updates {
        let id = update["update_id"].as_i64().context("Telegram update_id")?;
        tx.execute(
            "INSERT OR IGNORE INTO inbox(id,payload) VALUES(?,?)",
            params![id, serde_json::to_string(update)?],
        )?;
        next = next.max(id + 1);
    }
    tx.execute("INSERT OR REPLACE INTO polling VALUES(1,?)", [next])?;
    tx.commit()?;
    Ok(next)
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM");
        tokio::select! { _=term.recv()=>(), _=tokio::signal::ctrl_c()=>() }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run(app: App) -> Result<()> {
    let (mut offset, mut pending) = {
        let conn = app.db.lock().unwrap();
        let checkpoint = conn
            .query_row("SELECT checkpoint FROM polling WHERE id=1", [], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .unwrap_or(0);
        let mut stmt = conn.prepare("SELECT payload FROM inbox ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut pending = Vec::new();
        for row in rows {
            pending.push(serde_json::from_str::<Value>(&row?)?);
        }
        (checkpoint, pending)
    };
    let mut tasks = JoinSet::new();
    let stop = shutdown();
    tokio::pin!(stop);
    let mut retry = 1;
    eprintln!("Бот запущен. Long polling.");
    'poll: loop {
        for update in pending.drain(..) {
            while tasks.len() >= 64 {
                tokio::select! {_= &mut stop=>break 'poll, _=tasks.join_next()=>() }
            }
            let app = app.clone();
            tasks.spawn(async move {
                let id = update["update_id"].as_i64().unwrap_or_default();
                if let Err(e) = app.dispatch(&update).await {
                    eprintln!("Обработка обновления: {e}");
                }
                if let Err(e) = app
                    .db
                    .lock()
                    .unwrap()
                    .execute("DELETE FROM inbox WHERE id=?", [id])
                {
                    eprintln!("Завершение обновления: {e}");
                }
            });
        }
        while let Some(done) = tasks.try_join_next() {
            if done.is_err() {
                eprintln!("Обработчик завершился аварийно");
            }
        }
        let result = tokio::select! {
            _=&mut stop=>break,
            result=app.api.call("getUpdates",json!({"offset":offset,"timeout":30,"limit":32,
                "allowed_updates":["message","callback_query","inline_query","chosen_inline_result"]}))=>result
        };
        match result {
            Ok(batch) => {
                retry = 1;
                pending = batch
                    .as_array()
                    .context("getUpdates вернул некорректный ответ")?
                    .clone();
                if !pending.is_empty() {
                    offset = persist(&app, &pending)?;
                }
            }
            Err(err) => {
                if let Some(api) = err.downcast_ref::<TelegramError>()
                    && matches!(api.code, 401 | 404 | 409)
                {
                    bail!("{err}. Проверьте токен, webhook и другие экземпляры бота.");
                }
                eprintln!("Ошибка получения обновлений: {err}. Пауза {retry} с.");
                tokio::select! {_=&mut stop=>break, _=sleep(Duration::from_secs(retry))=>()}
                retry = (retry * 2).min(30);
            }
        }
    }
    // Leave unfinished inbox rows intact if the service manager stops the process.
    while tasks.join_next().await.is_some() {}
    Ok(())
}
