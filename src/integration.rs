//! Exercise the real Bot API client over loopback. No test uses production tokens.
use crate::{App, api::Api, db, egress};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};

async fn server() -> Result<(Api, mpsc::UnboundedReceiver<(String, Value)>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (tx, rx) = mpsc::unbounded_channel();
    let api = Api::test_client(listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0; 4096];
                let (method, payload) = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let mut headers = [httparse::EMPTY_HEADER; 32];
                    let mut req = httparse::Request::new(&mut headers);
                    if let httparse::Status::Complete(start) = req.parse(&buf).unwrap() {
                        let size = req
                            .headers
                            .iter()
                            .find(|h| h.name.eq_ignore_ascii_case("content-length"))
                            .and_then(|h| std::str::from_utf8(h.value).ok())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or_default();
                        if buf.len() < start + size {
                            continue;
                        }
                        let body = &buf[start..start + size];
                        let method = req.path.unwrap().trim_start_matches('/').to_owned();
                        let payload = serde_json::from_slice::<Value>(body)
                            .unwrap_or_else(|_| json!({"multipart":String::from_utf8_lossy(body)}));
                        break (method, payload);
                    }
                };
                let result = match method.as_str() {
                    "getChatMember" => json!({"status":"member"}),
                    "sendMessage" => json!({"message_id":88}),
                    "sendVideo" => json!({"message_id":89,"video":{"file_id":"file-ok"}}),
                    _ => Value::Bool(true),
                };
                let _ = tx.send((method, payload));
                let body = json!({"ok":true,"result":result}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    Ok((api, rx))
}

#[tokio::test]
async fn api_multipart_and_cache_roundtrip() -> Result<()> {
    let (api, mut events) = server().await?;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("test.mp4");
    tokio::fs::write(&path, b"mp4 test binary").await?;
    let result = api
        .upload(
            "sendVideo",
            json!({"chat_id":101,"reply_parameters":{"message_id":2}}),
            "video",
            &path,
            "DrelVideo.mp4",
            "video/mp4",
        )
        .await?;
    assert_eq!(result["video"]["file_id"], "file-ok");
    let (method, payload) = events.recv().await.unwrap();
    assert_eq!(method, "sendVideo");
    let body = payload["multipart"].as_str().unwrap();
    assert!(
        body.contains("filename=\"DrelVideo.mp4\"")
            && body.contains("mp4 test binary")
            && body.contains("video/mp4")
            && body.contains("{\"message_id\":2}")
    );
    let db = db::open(Path::new(":memory:"))?;
    let app = App::assemble(
        api,
        db,
        egress::Proxy::start().await?,
        vec![100],
        1,
        "@mychannel".to_owned(),
        100,
    )?;
    let url = "https://coub.com/view/5u5n1";
    app.cache_put(url, "file-ok")?;
    let msg = |text: &str| json!({"message":{"message_id":10,"chat":{"id":101,"type":"private"},"from":{"id":101,"first_name":"Имя"},"text":text}});
    app.dispatch(&msg("/start")).await?;
    assert_eq!(events.recv().await.unwrap().0, "getChatMember");
    let (method, welcome) = events.recv().await.unwrap();
    assert_eq!(method, "sendMessage");
    assert_eq!(welcome["link_preview_options"]["is_disabled"], true);
    let units: Vec<_> = welcome["text"].as_str().unwrap().encode_utf16().collect();
    for (index, label, url) in [
        (0, "Дрел Видео", None),
        (1, "@newnetvideo_bot", Some("https://t.me/newnetvideo_bot")),
        (
            2,
            "Исходный код",
            Some("https://github.com/qorkq/drel-video"),
        ),
    ] {
        let entity = &welcome["entities"][index];
        let offset = entity["offset"].as_u64().unwrap() as usize;
        let length = entity["length"].as_u64().unwrap() as usize;
        assert_eq!(String::from_utf16(&units[offset..offset + length])?, label);
        assert_eq!(entity["url"].as_str(), url);
    }
    app.dispatch(&msg(url)).await?;
    assert_eq!(events.recv().await.unwrap().0, "sendMessage");
    let (method, data) = events.recv().await.unwrap();
    assert_eq!(method, "sendVideo");
    assert_eq!(data["video"], "file-ok");
    assert_eq!(data["reply_parameters"]["message_id"], 10);
    assert_eq!(events.recv().await.unwrap().0, "deleteMessage");
    assert_eq!(
        app.db
            .lock()
            .unwrap()
            .query_row("SELECT downloads FROM users WHERE id=101", [], |r| r
                .get::<_, usize>(0))?,
        1
    );
    assert!(app.active.lock().unwrap().is_empty());
    app.dispatch(&msg("/admin")).await?;
    assert!(events.try_recv().is_err());
    app.dispatch(&msg("https://127.0.0.1/test")).await?;
    assert_eq!(events.recv().await.unwrap().0, "sendMessage");
    app.set_setting("inline_fb", "1")?;
    app.dispatch(&json!({"inline_query":{"from":{"id":101},"id":"i1","query":"https://youtu.be/jNQXAC9IVRw"}})).await?;
    let (method, args) = events.recv().await.unwrap();
    assert_eq!(method, "answerInlineQuery");
    assert!(
        args["results"][0]["id"]
            .as_str()
            .unwrap()
            .starts_with("get:")
    );
    Ok(())
}

#[tokio::test]
async fn russian_options_route_to_distinct_cached_videos_and_clean_sources() -> Result<()> {
    use crate::flags::Flags;
    let (api, mut events) = server().await?;
    let app = App::assemble(
        api,
        db::open(Path::new(":memory:"))?,
        egress::Proxy::start().await?,
        vec![100],
        1,
        "@mychannel".to_owned(),
        100,
    )?;
    let youtube = "https://youtu.be/jNQXAC9IVRw";
    let coub = "https://coub.com/view/5u5n1";
    let dubbed = Flags {
        dub: true,
        subs: false,
    };
    let subtitles = Flags {
        dub: false,
        subs: true,
    };
    let both = Flags {
        dub: true,
        subs: true,
    };
    app.cache_put(youtube, "original-youtube")?;
    app.cache_put(coub, "original-coub")?;
    app.cache_put(&dubbed.key(youtube), "dubbed")?;
    app.cache_put(&subtitles.key(coub), "subtitled")?;
    app.cache_put(&both.key(youtube), "both")?;
    // The deep link is also used when an inline video cannot be delivered.
    app.db.lock().unwrap().execute(
        "INSERT INTO links(id,url) VALUES(20,?1),(21,?2)",
        [both.query(youtube), youtube.to_string()],
    )?;
    for (chat, text, url, expected, variant) in [
        (
            100,
            format!("{youtube} -rus"),
            youtube,
            "dubbed",
            Some(dubbed),
        ),
        (
            -321,
            format!("{coub} -s russ"),
            coub,
            "subtitled",
            Some(subtitles),
        ),
        (100, "/start l_20".to_owned(), youtube, "both", Some(both)),
        (
            100,
            "/start l_21 -rus".to_owned(),
            youtube,
            "dubbed",
            Some(dubbed),
        ),
        (-321, coub.to_owned(), coub, "original-coub", None),
    ] {
        let kind = if chat > 0 { "private" } else { "supergroup" };
        app.dispatch(
            &json!({"message":{"message_id":55,"chat":{"id":chat,"type":kind},
            "from":{"id":100,"first_name":"Тест"},"text":text}}),
        )
        .await?;
        assert_eq!(events.recv().await.unwrap().0, "sendMessage");
        let (method, data) = events.recv().await.unwrap();
        assert_eq!(method, "sendVideo");
        assert_eq!(data["chat_id"], chat);
        assert_eq!(data["video"], expected);
        assert_eq!(data["reply_markup"]["inline_keyboard"][0][0]["url"], url);
        if let Some(flags) = variant {
            assert!(data["caption"].as_str().unwrap().contains(flags.label()));
        }
        assert_eq!(events.recv().await.unwrap().0, "deleteMessage");
    }
    app.dispatch(
        &json!({"message":{"message_id":56,"chat":{"id":100,"type":"private"},
        "from":{"id":100},"text":format!("{coub} -s en")}}),
    )
    .await?;
    let (method, hint) = events.recv().await.unwrap();
    assert_eq!(method, "sendMessage");
    assert!(hint["text"].as_str().unwrap().contains("-s russ"));
    assert!(events.try_recv().is_err());
    app.dispatch(
        &json!({"inline_query":{"from":{"id":100},"id":"i2","query":both.query(youtube)}}),
    )
    .await?;
    let (method, data) = events.recv().await.unwrap();
    assert_eq!(method, "answerInlineQuery");
    let result = &data["results"][0];
    assert_eq!(result["video_file_id"], "both");
    assert_eq!(
        result["reply_markup"]["inline_keyboard"][0][0]["url"],
        youtube
    );
    assert_eq!(app.cache_get(youtube)?.as_deref(), Some("original-youtube"));
    assert_eq!(app.cache_get(coub)?.as_deref(), Some("original-coub"));
    assert!(app.active.lock().unwrap().is_empty());
    assert!(events.try_recv().is_err());
    Ok(())
}
