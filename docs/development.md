# Разработка

## Структура

| Крейт | Назначение |
| --- | --- |
| `crates/play-console-api` | Снимки discovery-документов Google и файл-дополнение (`spec/`), генератор таблицы операций (`build.rs`, `build/`), исполнитель запросов к нескольким сервисам с повторами, выдачей страницами, resumable-загрузкой и скачиванием медиа (`executor`), клиент адресов, которые выдаёт Google (`external`), OAuth сервисного аккаунта (`oauth`), JSON-ключ (`key`), хранилище ключей (`auth`), проверка путей (`path`), вырезание секретов из ошибок (`scrub`). |
| `crates/play-console-mcp-core` | MCP-инструменты: реестр, уровни доступа, наборы и динамические наборы, `api_search`, `api_request`, `jq`, вырезание секретов, политика локальных файлов, пользовательские инструменты, составные инструменты и помощник edits (`src/composite/`), промпты, инструкции сервера. Не зависит от транспорта. |
| `crates/play-console-mcp` | Бинарник: CLI (`auth`, `connect`, `key exec`, `serve`, `call`, `ui`, `toolsets`, `tools`, скрытый `jq-worker`), профили, регистрация в клиентах (`src/clients/`), транспорты stdio и HTTP (`src/cli/serve/http_server.rs`). |

Общий с другими серверами код (права и их одобрение, `call`, `ui`, файл HTTP-режима, поиск записей в клиентах) — в крейте `mcp-kit`. Это git-зависимость из публичного репозитория по тегу, тег указан в `crates/play-console-mcp/Cargo.toml`. Для первой сборки и после смены тега нужна сеть.

## Сборка и проверки

Нужен Rust 1.88 или новее; `rust-toolchain.toml` выбирает стабильный канал с `rustfmt` и `clippy`. Для криптографии TLS нужен C-компилятор; системные библиотеки D-Bus и OpenSSL не нужны. Криптография ключей (RSA, JWT RS256) — на чистом Rust.

```bash
cargo build --release
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Тесты не обращаются к настоящим API Google: HTTP подменяется `wiremock` (в том числе выдача токенов, resumable-загрузка, скачивание медиа и облачное хранилище отчётов), RSA-ключи сервисных аккаунтов генерируются в тесте, вместо системного хранилища — реализация в памяти, вместо терминала и `claude` — подставные объекты. Реальных ключей, адресов сервисных аккаунтов, имён пакетов и данных кабинетов в тестах нет. Тесты `key exec` — свои для Unix (режимы, сигналы) и для Windows (ACL, объект задания, пакетные файлы); тесты Windows выполняются только там.

Запустить CLI из исходников:

```bash
cargo run -p play-console-mcp -- --help
cargo run -p play-console-mcp -- serve --help
cargo run -p play-console-mcp -- toolsets
cargo run -p play-console-mcp -- tools list
```

## Спецификация и генерация инструментов

Инструменты операций генерируются при сборке из файлов в `crates/play-console-api/spec/` (подробнее — `spec/README.md`):

- снимки discovery-документов Google как есть, рядом SHA-256 каждого (`*.json.sha256`): `androidpublisher.v3.json`, `playdeveloperreporting.v1beta1.json`, `gamesConfiguration.v1configuration.json`, `gamesManagement.v1management.json`, `playcustomapp.v1.json`, `firebaseappdistribution.v1.json`. `build.rs` сверяет хеш и падает, если снимок правили руками;
- `overlay.toml` — файл-дополнение: всё, чего нет в discovery. Сервисы и файлы снимков, наборы инструментов (каждый ресурс с методами входит ровно в один набор), шаблоны и явные имена инструментов, исключения уровней доступа с причиной, устаревшие методы с заменами, исключённые методы.

`build.rs` превращает их в таблицу операций: имя инструмента, сервис, метод, путь от корня хоста, уровень доступа, набор, выдача страницами, загрузка и скачивание медиа и JSON Schema аргументов с раскрытыми `$ref`. Генерация детерминирована и идёт без сети. Ошибки сборки: ресурс без набора, ссылка на несуществующий метод или ресурс, неизвестное поле дополнения, повтор имени инструмента, имя длиннее 40 символов. Сгенерированный код не правится вручную.

Отчёт генератора — число инструментов по уровням и наборам, имена, исключённые методы, самые большие схемы:

```bash
PLAY_CONSOLE_SPEC_REPORT=/tmp/gplay-spec-report.json cargo build -p play-console-api
```

### Обновление снимков

Скрипт `crates/play-console-api/spec/update_spec.py` (Python 3.10+, только стандартная библиотека) скачивает discovery-документы сервисов из `[[apis]]` файла-дополнения с `https://<service>.googleapis.com/$discovery/rest?version=<version>` (с повторами и таймаутом) и сравнивает их со снимками. Ревизия документа (`revision`, `etag`) меняется почти каждый день и не учитывается; изменения только в текстах (`description`, `enumDescriptions`, заголовок и ссылка на документацию) отчёт показывает отдельным разделом «изменились только описания», это не изменение API. Об изменениях API отчёт сообщает: добавленные (с набором, в который они попадут) и удалённые методы, ставшие и переставшие быть устаревшими, смену пути или HTTP-метода, другие изменённые поля методов, добавленные, пропавшие и изменённые параметры, добавленные, удалённые и изменённые схемы (с полями), изменённые поля самого документа, ресурсы без набора. Затем скрипт собирает крейт до и после замены и показывает пропавшие и переименованные инструменты (это ломает клиентов, которые на них ссылаются).

1. Посмотрите отчёт без изменений:

   ```bash
   python3 -I crates/play-console-api/spec/update_spec.py --check
   ```

   Коды выхода `--check`: `0` — API не изменились (в том числе изменились только ревизии и описания), `3` — изменился API, `4` — документ не скачался после повторов, `1` — другая ошибка. С `--no-build` проверка не собирает крейт и годится для запуска по расписанию: нужен только Python.

2. Поправьте `overlay.toml`: новые ресурсы — в наборы, новые методы без шаблона имени и длинные имена — в явные имена (так же можно сохранить прежнее имя инструмента), уровни доступа новых методов с последствиями для пользователей и денег — в исключения.
3. Запишите снимки и SHA-256 (скрипт печатает тот же отчёт; снимок, у которого изменилась только ревизия, не перезаписывается):

   ```bash
   python3 -I crates/play-console-api/spec/update_spec.py
   ```

   `--from-dir DIR` берёт документы из локального каталога вместо сети, `--no-build` пропускает сравнение имён инструментов. Список документов скрипт берёт из `[[apis]]` (slug, версия, файл снимка): чтобы скачать и проверять снимок нового сервиса, достаточно добавить туда запись (ресурсы сервиса для сборки всё равно нужно разложить по наборам).

   Офлайн-тесты сравнения (без сети и сборки): `python3 -I -B -m unittest discover -s crates/play-console-api/spec -p 'test_*.py'`.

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

## Сборка под Windows

Сборка — нативная, целевая платформа `x86_64-pc-windows-msvc`: нужны Visual Studio Build Tools с компонентом «Разработка классических приложений на C++» и `rustup`. Релизный бинарник собирается со статическим CRT, чтобы на машине пользователя не требовался Visual C++ Redistributable:

```powershell
$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release --locked --target x86_64-pc-windows-msvc -p play-console-mcp
cargo clippy --all-targets --locked --target x86_64-pc-windows-msvc -- -D warnings
cargo test --locked --target x86_64-pc-windows-msvc
```

Код под `cfg(windows)` (ключ частями в Credential Manager, ACL, объект задания и консольные сигналы `key exec`, запасные `.cmd` и `.bat`) компилируется и выполняется только там, поэтому проверяйте изменения в нём этими командами. С macOS и Linux `cargo check --target x86_64-pc-windows-msvc` без Windows SDK не проходит: C-код `aws-lc-sys` требует заголовков Windows. Проверить типы и clippy можно для `x86_64-pc-windows-gnu` с Zig в роли C-компилятора: обёртки `zig cc -target x86_64-windows-gnu` и `zig c++ -target x86_64-windows-gnu` (без аргумента `--target=…`, который добавляет крейт `cc`) в `CC_x86_64_pc_windows_gnu` и `CXX_x86_64_pc_windows_gnu`, `zig ar` в `AR_x86_64_pc_windows_gnu`, затем `cargo clippy --all-targets --target x86_64-pc-windows-gnu -- -D warnings`. Тесты так не запустить.
