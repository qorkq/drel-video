mod admin;
mod api;
mod app;
mod captions;
mod db;
mod egress;
mod flags;
mod handlers;
mod inline;
#[cfg(test)]
mod integration;
mod jobs;
mod links;
mod media;
mod photos;
mod polling;
mod ui;
mod youtube;
use app::App;

use anyhow::{Context, Result, bail};
use std::{env, path::Path, time::Duration};
use tokio::{fs, io, process::Command, time::timeout};

const MAX_VIDEO_BYTES: u64 = 49_000_000;
const JOB_TIMEOUT: Duration = Duration::from_secs(240);

#[tokio::main]
async fn main() -> Result<()> {
    if Path::new(".env").exists() {
        dotenvy::from_path(".env")
            .map_err(|_| anyhow::anyhow!("Проверьте синтаксис и права файла .env"))?;
    }
    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve" | "switch") if args.len() == 1 => {
            check_tools().await?;
            let api = api::Api::new(&env::var("BOT_TOKEN").context("Задайте BOT_TOKEN")?)?;
            let hook = api.verify(&app::username()?).await?;
            if hook && args[0] == "serve" {
                bail!("Webhook активен. Переключение выполняется отдельно командой switch.")
            }
            let app = App::new(api).await?;
            if hook {
                app.api
                    .call(
                        "deleteWebhook",
                        serde_json::json!({"drop_pending_updates":false}),
                    )
                    .await?;
                println!("Webhook отключён. Ожидающие обновления сохранены.");
            }
            if args[0] == "switch" {
                return Ok(());
            }
            polling::run(app).await
        }
        Some("import") if args.len() == 2 => {
            let mut conn = app::database()?;
            db::import(&mut conn, Path::new(&args[1]))?;
            println!("Импорт завершён. Количество записей проверено.");
            Ok(())
        }
        Some("verify") if args.len() == 1 => {
            let api = api::Api::new(&env::var("BOT_TOKEN").context("Задайте BOT_TOKEN")?)?;
            api.verify(&app::username()?).await?;
            Ok(())
        }
        Some("check") if args.len() == 1 => {
            check_tools().await?;
            println!("Поддерживаемые площадки: {}", links::PLATFORMS);
            Ok(())
        }
        Some("probe") if args.len() == 2 => {
            let url = links::extract(&args[1])?;
            let proxy = egress::Proxy::start().await?;
            let metadata = media::metadata(&url, proxy.url(), Duration::from_secs(50)).await?;
            let count = metadata["formats"].as_array().map_or(0, Vec::len);
            if count == 0 {
                bail!("Площадка не вернула форматы")
            }
            println!(
                "{} · {} форматов · {} с",
                ui::platform(&url),
                count,
                metadata["duration"]
            );
            Ok(())
        }
        Some("download") if args.len() == 3 => {
            let (raw, flags) = flags::parse(&args[1]).map_err(anyhow::Error::msg)?;
            let url = links::extract(raw)?;
            let destination = Path::new(&args[2]);
            if destination.try_exists()? {
                bail!("Файл уже существует. Выберите другое имя.");
            }
            check_tools().await?;
            let proxy = egress::Proxy::start().await?;
            let video = if flags == flags::Flags::default() {
                media::download(&url, proxy.url(), MAX_VIDEO_BYTES, JOB_TIMEOUT, 1080).await?
            } else {
                media::russian(&url, proxy.url(), MAX_VIDEO_BYTES, flags).await?
            };
            // Publish only the complete video, without replacing an existing file.
            let tmp =
                tempfile::NamedTempFile::new_in(destination.parent().unwrap_or(Path::new(".")))?;
            let mut out = fs::File::from_std(tmp.reopen()?);
            io::copy(&mut fs::File::open(&video.path).await?, &mut out).await?;
            out.sync_all().await?;
            tmp.persist_noclobber(destination)?;
            println!(
                "MP4 · {}×{} · {} с · {} байт",
                video.width, video.height, video.duration, video.size
            );
            Ok(())
        }
        Some("-h" | "--help") | None => {
            println!(
                "drel-video check\ndrel-video probe <URL>\ndrel-video download '<URL> [-rus] [-s russ]' <файл.mp4>\ndrel-video verify\ndrel-video import <снимок.ndjson>\ndrel-video serve\ndrel-video switch  (отключает webhook)"
            );
            Ok(())
        }
        _ => bail!("Неизвестная команда. Подсказка: drel-video --help"),
    }
}

async fn check_tools() -> Result<()> {
    for (name, flag) in [
        ("yt-dlp", "--version"),
        ("ffmpeg", "-version"),
        ("ffprobe", "-version"),
        ("node", "--version"),
    ] {
        let output = timeout(
            Duration::from_secs(15),
            Command::new(name)
                .arg(flag)
                .env_clear()
                .env("PATH", env::var_os("PATH").unwrap_or_default())
                .kill_on_drop(true)
                .output(),
        )
        .await?
        .with_context(|| format!("Не удалось запустить {name}. Проверьте PATH."))?;
        if !output.status.success() {
            bail!("{name} не отвечает на {flag}");
        }
        let version = String::from_utf8_lossy(&output.stdout);
        let line = version.lines().next().unwrap_or_default();
        if name == "node"
            && line
                .trim_start_matches('v')
                .split('.')
                .next()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or_default()
                < 22
        {
            bail!("Для YouTube нужен Node.js 22 или новее.");
        }
        println!("{name}: {line}");
    }
    Ok(())
}
