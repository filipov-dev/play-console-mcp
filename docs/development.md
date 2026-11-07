# Разработка

## Структура

| Крейт | Назначение |
| --- | --- |
| `crates/play-console-api` | Снимки discovery-документов Google и файл-дополнение (`spec/`), генератор таблицы операций (`build.rs`, `build/`), исполнитель запросов к нескольким сервисам с повторами, выдачей страницами, resumable-загрузкой и скачиванием медиа (`executor`), клиент адресов, которые выдаёт Google (`external`), OAuth сервисного аккаунта (`oauth`), JSON-ключ (`key`), хранилище ключей (`auth`), проверка путей (`path`), вырезание секретов из ошибок (`scrub`). |
| `crates/play-console-mcp-core` | MCP-инструменты: реестр, уровни доступа, наборы и динамические наборы, `api_search`, `api_request`, `jq`, вырезание секретов, политика локальных файлов, пользовательские инструменты, составные инструменты и помощник edits (`src/composite/`), промпты, инструкции сервера. Не зависит от транспорта. |
| `crates/play-console-mcp` | Бинарник: CLI (`auth`, `connect`, `key exec`, `serve`, `toolsets`, `tools`, скрытый `jq-worker`), профили, регистрация в клиентах (`src/clients/`), stdio-транспорт. |

## Сборка и проверки

Нужен Rust 1.88 или новее; `rust-toolchain.toml` выбирает стабильный канал с `rustfmt` и `clippy`. Для криптографии TLS нужен C-компилятор; системные библиотеки D-Bus и OpenSSL не нужны. Криптография ключей (RSA, JWT RS256) — на чистом Rust.

```bash
cargo build --release
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Тесты не обращаются к настоящим API Google: HTTP подменяется `wiremock` (в том числе выдача токенов, resumable-загрузка, скачивание медиа и облачное хранилище отчётов), RSA-ключи сервисных аккаунтов генерируются в тесте, вместо системного хранилища — реализация в памяти, вместо терминала и `claude` — подставные объекты. Реальных ключей, адресов сервисных аккаунтов, имён пакетов и данных кабинетов в тестах нет. Тесты `key exec` выполняются только на Unix.

Запустить CLI из исходников:

```bash
cargo run -p play-console-mcp -- --help
cargo run -p play-console-mcp -- serve --help
cargo run -p play-console-mcp -- toolsets
cargo run -p play-console-mcp -- tools list --toolsets all --allow-destructive
```

## Спецификация и генерация инструментов

Инструменты операций генерируются при сборке из файлов в `crates/play-console-api/spec/` (подробнее — `spec/README.md`):

- снимки discovery-документов Google как есть, рядом SHA-256 каждого (`*.json.sha256`): `androidpublisher.v3.json`, `playdeveloperreporting.v1beta1.json`, `gamesConfiguration.v1configuration.json`, `gamesManagement.v1management.json`, `playcustomapp.v1.json`. `build.rs` сверяет хеш и падает, если снимок правили руками;
- `overlay.toml` — файл-дополнение: всё, чего нет в discovery. Сервисы и файлы снимков, наборы инструментов (каждый ресурс с методами входит ровно в один набор), шаблоны и явные имена инструментов, исключения уровней доступа с причиной, устаревшие методы с заменами, исключённые методы.

`build.rs` превращает их в таблицу операций: имя инструмента, сервис, метод, путь от корня хоста, уровень доступа, набор, выдача страницами, загрузка и скачивание медиа и JSON Schema аргументов с раскрытыми `$ref`. Генерация детерминирована и идёт без сети. Ошибки сборки: ресурс без набора, ссылка на несуществующий метод или ресурс, неизвестное поле дополнения, повтор имени инструмента, имя длиннее 40 символов. Сгенерированный код не правится вручную.

Отчёт генератора — число инструментов по уровням и наборам, имена, исключённые методы, самые большие схемы:

```bash
PLAY_CONSOLE_SPEC_REPORT=/tmp/gplay-spec-report.json cargo build -p play-console-api
```

### Обновление снимков

Скрипт `crates/play-console-api/spec/update_spec.py` (Python 3.10+, только стандартная библиотека) скачивает discovery-документы с `https://<service>.googleapis.com/$discovery/rest?version=<version>` и печатает отчёт: добавленные, удалённые и ставшие устаревшими методы, смену пути или HTTP-метода, добавленные и пропавшие параметры и схемы, ресурсы без набора; затем собирает крейт до и после замены и показывает пропавшие и переименованные инструменты (это ломает клиентов, которые на них ссылаются).

1. Посмотрите отчёт без изменений (код выхода `3`, если снимки устарели):

   ```bash
   python3 -I crates/play-console-api/spec/update_spec.py --check
   ```

2. Поправьте `overlay.toml`: новые ресурсы — в наборы, новые методы без шаблона имени и длинные имена — в явные имена (так же можно сохранить прежнее имя инструмента), уровни доступа новых методов с последствиями для пользователей и денег — в исключения.
3. Запишите снимки и SHA-256 (скрипт печатает тот же отчёт; снимок с тем же содержимым не перезаписывается):

   ```bash
   python3 -I crates/play-console-api/spec/update_spec.py
   ```

   `--from-dir DIR` берёт документы из локального каталога вместо сети, `--no-build` пропускает сравнение имён инструментов.

4. `cargo test -p play-console-api`. Снапшоты операций (`crates/play-console-api/tests/snapshots/`) обновляются осознанно, после просмотра изменений: `cargo insta review` или `INSTA_UPDATE=always cargo test -p play-console-api`. Если состав операций изменился, обновите таблицу наборов в [MCP-инструментах](tools.md#наборы-инструментов) по выводу `play-console-mcp toolsets`.

Составные инструменты берут пути операций из таблицы по `id` метода, а не строками, поэтому пропавший метод ломает их тесты. Тест `tests/tool_names.rs` крейта `play-console-mcp-core` проверяет, что имена инструментов укладываются в лимит клиентов, а тесты промптов (`src/prompts.rs`) — что упомянутые в промптах инструменты существуют и их уровни доступа совпадают с пометками.

## Статическая сборка под Linux

Релизные Linux-бинарники статические (musl): без `PT_INTERP` и `DT_NEEDED`, без зависимости от glibc, `libdbus` и OpenSSL. Secret Service работает через `zbus` на чистом Rust, TLS — `rustls`.

Собрать такой бинарник можно на любом Linux-хосте через [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild): Zig служит C-компилятором и линкером, поэтому обе архитектуры собираются с одного хоста.

```bash
rustup target add x86_64-unknown-linux-musl     # или aarch64-unknown-linux-musl
cargo zigbuild --release --locked --target x86_64-unknown-linux-musl -p play-console-mcp
readelf -ld target/x86_64-unknown-linux-musl/release/play-console-mcp   # нет INTERP и NEEDED
```
