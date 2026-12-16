use crate::{api::Api, db, egress};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    ops::Deref,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn database() -> Result<Connection> {
    let path =
        PathBuf::from(env::var("DB_PATH").unwrap_or_else(|_| "data/drel-video.sqlite3".into()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    db::open(&path)
}

fn valid_handle(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn parse_username(raw: &str) -> Result<String> {
    let name = raw.trim();
    let name = name.strip_prefix('@').unwrap_or(name);
    if !valid_handle(name) {
        bail!("Укажите BOT_USERNAME — имя бота в Telegram, с @ или без него.");
    }
    Ok(name.to_owned())
}

pub fn username() -> Result<String> {
    parse_username(&env::var("BOT_USERNAME").context("Задайте BOT_USERNAME")?)
}

fn parse_channel(raw: &str) -> Result<String> {
    let channel = raw.trim();
    if !channel.is_empty() && !channel.strip_prefix('@').is_some_and(valid_handle) {
        bail!("REQUIRED_CHANNEL должен быть вида @channel");
    }
    Ok(channel.to_owned())
}

#[derive(Clone)]
pub struct App(Arc<Inner>);
pub struct Inner {
    pub api: Api,
    pub db: Mutex<Connection>,
    pub proxy: egress::Proxy,
    pub slots: Semaphore,
    pub active: Mutex<HashMap<i64, (String, CancellationToken)>>,
    pub members: Mutex<HashMap<i64, i64>>,
    pub username: String,
    pub storage: i64,
    pub probes: Semaphore,
    channel: String,
    admins: Vec<i64>,
    max: usize,
}
impl Deref for App {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl App {
    pub async fn new(api: Api) -> Result<Self> {
        let admins: Vec<i64> = env::var("ADMIN_IDS")
            .context("Задайте ADMIN_IDS")?
            .split(',')
            .map(|s| s.trim().parse::<i64>())
            .collect::<Result<_, _>>()
            .context("ADMIN_IDS должен содержать Telegram ID через запятую")?;
        if admins.is_empty() || admins.iter().any(|id| *id <= 0) {
            bail!("Проверьте ADMIN_IDS");
        }
        let channel = parse_channel(&env::var("REQUIRED_CHANNEL").unwrap_or_default())?;
        let storage = env::var("STORAGE_CHAT_ID")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| v.parse::<i64>())
            .transpose()?
            .unwrap_or(admins[0]);
        let max: usize = env::var("MAX_PARALLEL")
            .unwrap_or_else(|_| "3".into())
            .parse()
            .context("Проверьте MAX_PARALLEL")?;
        if !(1..=12).contains(&max) {
            bail!("MAX_PARALLEL должен быть от 1 до 12");
        }
        Self::assemble(
            api,
            database()?,
            egress::Proxy::start().await?,
            admins,
            max,
            channel,
            storage,
        )
    }
    pub(crate) fn assemble(
        api: Api,
        db: Connection,
        proxy: egress::Proxy,
        admins: Vec<i64>,
        max: usize,
        channel: String,
        storage: i64,
    ) -> Result<Self> {
        db.execute_batch("DELETE FROM running;
            CREATE TABLE IF NOT EXISTS inbox(id INTEGER PRIMARY KEY, payload TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS polling(id INTEGER PRIMARY KEY CHECK(id=1), checkpoint INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS choices(id TEXT PRIMARY KEY, user_id INTEGER NOT NULL, url TEXT NOT NULL, expires INTEGER NOT NULL, menu TEXT NOT NULL DEFAULT '{}');
            CREATE INDEX IF NOT EXISTS choices_expire ON choices(expires);
            DELETE FROM choices WHERE expires < unixepoch();")?;
        Ok(Self(Arc::new(Inner {
            api,
            db: Mutex::new(db),
            proxy,
            slots: Semaphore::new(max),
            active: Mutex::new(HashMap::new()),
            members: Mutex::new(HashMap::new()),
            #[cfg(not(test))]
            username: username()?,
            #[cfg(test)]
            username: "test_bot".into(),
            storage,
            channel,
            admins,
            max,
            probes: Semaphore::new(max.clamp(1, 3)),
        })))
    }
    pub fn is_admin(&self, uid: i64) -> bool {
        self.admins.contains(&uid)
    }
    pub fn admin_ids(&self) -> &[i64] {
        &self.admins
    }
    pub fn channel(&self) -> &str {
        &self.channel
    }
    pub fn subscription_required(&self) -> Result<bool> {
        Ok(!self.channel().is_empty() && self.setting("sub_required")?.as_deref() != Some("0"))
    }
    pub fn max_parallel(&self) -> usize {
        self.max
    }
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key=?", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.db.lock().unwrap().execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[key,value])?;
        Ok(())
    }
    pub fn banned(&self, uid: i64) -> Result<bool> {
        if self.is_admin(uid) {
            return Ok(false);
        }
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row("SELECT banned FROM users WHERE id=?", [uid], |r| r.get(0))
            .optional()?
            .unwrap_or(false))
    }
    pub fn hit(&self, key: &str, max: usize, seconds: i64) -> Result<bool> {
        let conn = self.db.lock().unwrap();
        let data: Option<String> = conn
            .query_row("SELECT hits FROM rate WHERE key=?", [key], |r| r.get(0))
            .optional()?;
        let mut hits: Vec<i64> = data
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let t = now();
        hits.retain(|v| *v > t - seconds && *v <= t);
        if hits.len() >= max {
            return Ok(false);
        }
        hits.push(t);
        conn.execute("INSERT INTO rate(key,hits) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET hits=excluded.hits",params![key,serde_json::to_string(&hits)?])?;
        Ok(true)
    }
    pub async fn text(&self, chat: i64, text: impl AsRef<str>) -> Result<Value> {
        self.api.call("sendMessage",json!({"chat_id":chat,"text":text.as_ref(),"link_preview_options":{"is_disabled":true}})).await
    }
    pub async fn toast(&self, cq: &Value, text: &str) {
        let _ = self
            .api
            .call(
                "answerCallbackQuery",
                json!({"callback_query_id":cq["id"],"text":text}),
            )
            .await;
    }
    pub async fn edit(&self, chat: i64, id: i64, text: &str, keyboard: Value) -> Result<()> {
        self.api.call("editMessageText",json!({"chat_id":chat,"message_id":id,"text":text,"reply_markup":{"inline_keyboard":keyboard},"link_preview_options":{"is_disabled":true}})).await?;
        Ok(())
    }
    pub fn cache_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT file_id FROM media_cache WHERE url=? AND at>unixepoch()-604800",
                [key],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn cache_put(&self, key: &str, id: &str) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT OR REPLACE INTO media_cache(url,file_id,at) VALUES (?,?,unixepoch())",
            [key, id],
        )?;
        Ok(())
    }
    pub fn count_download(&self, uid: i64, platform: &str, kind: &str) -> Result<()> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO events(user_id,platform,kind,at) VALUES(?,?,?,unixepoch())",
            params![uid, platform, kind],
        )?;
        tx.execute("UPDATE users SET downloads=downloads+1 WHERE id=?", [uid])?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_is_required_and_channel_is_optional() {
        assert_eq!(parse_username(" @test_bot ").unwrap(), "test_bot");
        assert_eq!(parse_username("test_bot").unwrap(), "test_bot");
        for bad in ["", " ", "@", "@@name", "a/b", "t.me/bot", "space bot"] {
            assert!(parse_username(bad).is_err());
        }
        assert_eq!(parse_channel("").unwrap(), "");
        assert_eq!(parse_channel("  ").unwrap(), "");
        assert_eq!(parse_channel(" @example ").unwrap(), "@example");
        for bad in ["@", "channel", "@a/b", "@@channel"] {
            assert!(parse_channel(bad).is_err());
        }
    }
}
