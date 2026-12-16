//! Small Bot API client. Never propagate reqwest errors containing the token-bearing URL.
use anyhow::{Context, Result, bail};
use reqwest::{
    Client,
    multipart::{Form, Part},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{fs::File, time::sleep};
use tokio_util::io::ReaderStream;

pub struct Api {
    client: Client,
    root: String,
}

impl Api {
    #[cfg(test)]
    pub(crate) fn test_client(addr: std::net::SocketAddr) -> Self {
        assert!(addr.ip().is_loopback());
        Self {
            client: Client::builder().no_proxy().build().unwrap(),
            root: format!("http://{addr}/"),
        }
    }

    pub fn new(token: &str) -> Result<Self> {
        let (id, secret) = token
            .split_once(':')
            .context("Нужен BOT_TOKEN от BotFather")?;
        if !id.bytes().all(|c| c.is_ascii_digit())
            || id.is_empty()
            || secret.len() < 24
            || !secret
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        {
            bail!("Укажите токен Bot API. Ключ Telegram Serverless для этого не подходит.");
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            root: format!("https://api.telegram.org/bot{token}/"),
        })
    }

    async fn execute(&self, method: &str, request: reqwest::RequestBuilder) -> Result<Value> {
        let res = request.send().await.map_err(|e| e.without_url())?;
        let status = res.status();
        let data = res
            .json::<Value>()
            .await
            .map_err(|_| anyhow::anyhow!("Telegram {method}: HTTP {}", status.as_u16()))?;
        if data["ok"] == true {
            return Ok(data["result"].clone());
        }
        let code = data["error_code"]
            .as_u64()
            .unwrap_or(status.as_u16() as u64);
        let desc = data["description"].as_str().unwrap_or_default();
        if method.starts_with("editMessage") && desc.contains("message is not modified") {
            return Ok(Value::Bool(true));
        }
        let retry = data["parameters"]["retry_after"].as_u64().unwrap_or(0);
        Err(TelegramError {
            method: method.to_string(),
            code,
            retry,
        }
        .into())
    }

    pub async fn call(&self, method: &str, data: Value) -> Result<Value> {
        for attempt in 0..=1 {
            let req = self
                .client
                .post(format!("{}{method}", self.root))
                .json(&data)
                .timeout(Duration::from_secs(if method == "getUpdates" {
                    50
                } else {
                    30
                }));
            let result = self.execute(method, req).await;
            if attempt == 0
                && let Err(e) = &result
                && let Some(err) = e.downcast_ref::<TelegramError>()
                && err.code == 429
                && (1..=15).contains(&err.retry)
            {
                sleep(Duration::from_secs(err.retry)).await;
                continue;
            }
            return result;
        }
        unreachable!()
    }

    pub async fn upload(
        &self,
        method: &str,
        params: Value,
        field: &str,
        file: &std::path::Path,
        name: &str,
        mime: &str,
    ) -> Result<Value> {
        let mut form = Form::new();
        for (k, v) in params.as_object().context("Bot API parameters")? {
            if v.is_null() {
                continue;
            }
            let text = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            form = form.text(k.clone(), text);
        }
        let fd = File::open(file).await?;
        let size = fd.metadata().await?.len();
        let part =
            Part::stream_with_length(reqwest::Body::wrap_stream(ReaderStream::new(fd)), size)
                .file_name(name.to_owned())
                .mime_str(mime)?;
        form = form.part(field.to_owned(), part);
        self.execute(
            method,
            self.client
                .post(format!("{}{method}", self.root))
                .multipart(form)
                .timeout(Duration::from_secs(150)),
        )
        .await
    }

    pub async fn verify(&self, expected: &str) -> Result<bool> {
        let me = self.call("getMe", json!({})).await?;
        let username = me["username"].as_str().context("Нет username бота")?;
        if !username.eq_ignore_ascii_case(expected.trim_start_matches('@')) {
            bail!("BOT_TOKEN относится к другому боту. Проверьте BOT_USERNAME.")
        }
        let hook = self.call("getWebhookInfo", json!({})).await?;
        let active = hook["url"].as_str().is_some_and(|s| !s.is_empty());
        println!(
            "@{username} · webhook {} · ожидают обновлений {}",
            if active {
                "включён"
            } else {
                "отключён"
            },
            hook["pending_update_count"]
        );
        Ok(active)
    }
}

#[derive(Debug)]
pub struct TelegramError {
    pub code: u64,
    pub retry: u64,
    method: String,
}
impl std::fmt::Display for TelegramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Telegram {}: ошибка {}", self.method, self.code)
    }
}
impl std::error::Error for TelegramError {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn token_types() {
        assert!(Api::new("app123:invalid-credential-for-this-client").is_err());
        assert!(Api::new("123:invalid/unsafe/token/as/path").is_err());
    }
}
