# Своя копия «Дрел Видео»

Бот работает через long polling. Достаточно исходящих подключений к Telegram и видеоплощадкам. Домен, открытый входящий порт и webhook для запуска не нужны.

## Быстрый старт

Понадобятся Rust 1.90 или новее, компилятор C, Node.js 22 или новее, Python 3.11+ с venv, FFmpeg и ffprobe. В сборке FFmpeg должны быть libx264 и libass с фильтром `ass`. Для кириллицы установите DejaVu Sans.

```sh
git clone https://github.com/qorkq/drel-video.git
cd drel-video
python3 -m venv .venv
.venv/bin/python -m pip install -r requirements.txt
export PATH="$PWD/.venv/bin:$PATH"
cargo build --release --locked
./target/release/drel-video check
cp -n .env.example .env
chmod 600 .env
```

Создайте бота в [@BotFather](https://t.me/BotFather) командой `/newbot`. В локальном файле `.env` заполните первые три строки.

| Переменная | Назначение |
| --- | --- |
| `BOT_TOKEN` | Токен Bot API от BotFather |
| `BOT_USERNAME` | Имя своего бота, с `@` или без него |
| `ADMIN_IDS` | Числовые Telegram ID администраторов через запятую |
| `REQUIRED_CHANNEL` | Канал вида `@channel`. Оставьте пустым, чтобы отключить проверку подписки |
| `STORAGE_CHAT_ID` | Закрытый чат для временной загрузки видео в inline-режиме. По умолчанию используется личный чат с первым администратором |
| `MAX_PARALLEL` | Число одновременных загрузок от 1 до 12. Для одного ядра подойдёт 1 |
| `DB_PATH` | Путь к базе SQLite. Локально по умолчанию `data/drel-video.sqlite3` |
| `SPEECH_DIR` | Абсолютный путь к локальным моделям и обработчику речи. По умолчанию `/opt/drel-video/speech` |

```sh
./target/release/drel-video verify
./target/release/drel-video serve
```

Откройте своего бота и нажмите **Старт**. Отправьте одну ссылку, проверьте `/help` и откройте `/admin`. Администратор может управлять подпиской, обращениями и рассылками. Для проверки подписки назначьте бота администратором указанного канала.

Команда `verify` проверяет имя и наличие webhook. Если вы переносите уже работающего бота, сначала остановите старый обработчик. Команда `switch` отключает webhook, сохраняя ожидающие обновления. Затем запустите `serve`. Одновременно должен работать один получатель обновлений на токен.

## Отправка в другие чаты

1. В BotFather включите `/setinline` для своего бота и задайте подсказку для ввода ссылки.
2. Там же для `/setinlinefeedback` выберите **Enabled (100%)**.
3. Откройте `/admin` → **Инструменты** и включите подготовку видео после выбора в inline.
4. Убедитесь, что первый администратор нажал **Старт**, или задайте отдельный закрытый чат `STORAGE_CHAT_ID`, в котором бот может отправлять и удалять сообщения.

Telegram принимает готовый файл по его идентификатору. При первой отправке бот загружает MP4 во временный чат, получает `file_id`, удаляет временное сообщение и обновляет выбранный результат. Участники временного чата могут успеть увидеть видео.

## Русская озвучка и субтитры

Готовые дорожки и субтитры с площадок доступны без речевых моделей. Чтобы бот мог сам перевести видео и прочитать текст, на Linux из корня проекта выполните следующую команду.

```sh
sudo bash deploy/speech.sh
```

Скрипт загружает модели, сверяет контрольные суммы и создаёт отдельное окружение Python в `/opt/drel-video/speech`. Нужны Python с venv, curl и unzip. На диске потребуется около 1,1 ГБ. На подготовку одного перевода отводится до 15 минут. Если подходящей дорожки нет и речь не распознаётся, бот сообщит об этом.

## Запуск через systemd

Пример рассчитан на Linux x86-64 с systemd. Соберите бинарник по инструкции выше. Установите FFmpeg, DejaVu Sans, curl, unzip и xz. Скрипт [runtime.sh](./runtime.sh) ставит закреплённые версии Node.js и yt-dlp в отдельную папку.

```sh
sudo bash deploy/runtime.sh
id drel-video >/dev/null 2>&1 || sudo useradd --system --user-group --home-dir /var/lib/drel-video --shell /usr/sbin/nologin drel-video
sudo install -d -m 700 /etc/drel-video
sudo install -m 600 .env /etc/drel-video/bot.env
sudo install -m 755 target/release/drel-video /opt/drel-video/drel-video
sudo install -m 644 deploy/backup.py /opt/drel-video/backup.py
sudo install -m 644 deploy/drel-video*.service deploy/drel-video*.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now drel-video.service drel-video-backup.timer
sudo systemctl status drel-video.service
```

Для этой конфигурации оставьте `DB_PATH` закомментированным. Служба хранит базу в `/var/lib/drel-video/drel-video.sqlite3`, а таймер сохраняет до семи ежедневных снимков в соседней папке `backups`. При изменении пути обновите и настройки резервного копирования.

## Проверки и данные

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked -- --include-ignored
python3 -B deploy/test_worker.py
node --test scripts/export.test.mjs
```

Команды `probe` и `download` позволяют проверить получение видео без токена Telegram.

```sh
./target/release/drel-video probe 'https://youtu.be/s2k5dpgfy48'
./target/release/drel-video download 'https://youtu.be/s2k5dpgfy48 -rus -s russ' example.mp4
```

Храните токены только в защищённых настройках. В базе, резервных копиях и выгрузках могут быть Telegram ID, имена, ссылки и тексты обращений. Не включайте их в коммиты и отчёты об ошибках. Временные файлы удаляются после обработки. Для некоторых публичных фотографий TikTok и X используются внешние сервисы TikWM и FxTwitter.

Для переноса совместимой базы Telegram Serverless есть [экспортёр](../scripts/export.mjs). Ему нужны CLI `tgcloud` и переменная окружения `TGCLOUD_TOKEN`. Команда `node scripts/export.mjs .local/snapshot.ndjson` создаёт снимок. Импорт `./target/release/drel-video import .local/snapshot.ndjson` выполняйте только в пустую базу при остановленном боте.
