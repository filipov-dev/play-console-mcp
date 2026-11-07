# Установка и обновление

`play-console-mcp` — один бинарник: и MCP-сервер (`serve`), и CLI для настройки (`connect`, `auth`, `key exec`, `tools`, `toolsets`). Готовые сборки есть для macOS и Linux.

## Платформы

| Платформа | Сборка | Хранилище ключа |
| --- | --- | --- |
| macOS, Apple silicon и Intel | универсальный бинарник, подписан Developer ID и нотаризован | Keychain |
| Linux x86_64 | статический бинарник (musl), без зависимостей | Secret Service |
| Linux aarch64 | статический бинарник (musl), без зависимостей | Secret Service |

Готовых сборок для Windows пока нет.

Linux-бинарник собран статически: ему не нужны glibc определённой версии, `libdbus-1`, OpenSSL и другие системные библиотеки, он запускается в любом дистрибутиве, включая Alpine и slim-образы. Для HTTPS-запросов к API Google нужны корневые сертификаты системы (пакет `ca-certificates`).

В Linux ключ хранится через Secret Service (GNOME Keyring, KDE Wallet, KeePassXC и т. п.): провайдер должен быть запущен в сессии D-Bus пользователя. Запасного файлового хранилища нет — см. [Linux без Secret Service](troubleshooting.md#linux-secret-service-недоступен).

## Установочный скрипт

Одна команда для Linux (x86_64, aarch64) и macOS, Homebrew не нужен:

```bash
curl -fsSL https://codeload.sourcecraft.tech/filipov-dev/play-console-mcp/tarball/refs/heads/install | tar -xzO | sh
```

Адрес — архив ветки `install` публичного репозитория: в ней лежит только `install.sh` со списком релизов (адреса архивов и их SHA-256), его обновляет релизный конвейер. `tar -xzO` печатает скрипт, `sh` выполняет.

Что делает скрипт:

- определяет ОС и архитектуру и выбирает архив релиза (`linux-x86_64`, `linux-aarch64` или `macos-universal`);
- скачивает архив и `SHA256SUMS` релиза и сверяет сумму архива; при расхождении ничего не устанавливает;
- кладёт бинарник в `~/.local/bin/play-console-mcp` без `sudo`; замена атомарная, уже запущенный сервер продолжает работать со старой копией;
- если каталога нет в `PATH`, подсказывает, как его добавить.

Повторный запуск обновляет бинарник до последней версии (если она уже стоит — ничего не скачивает). Путь не меняется, поэтому `connect` повторять не нужно.

Параметры передаются через `sh -s --`:

```bash
# Конкретная версия
curl -fsSL https://codeload.sourcecraft.tech/filipov-dev/play-console-mcp/tarball/refs/heads/install | tar -xzO | sh -s -- --version v0.1.0

# Другой каталог: бинарник попадёт в /opt/gplay/bin
curl -fsSL https://codeload.sourcecraft.tech/filipov-dev/play-console-mcp/tarball/refs/heads/install | tar -xzO | sh -s -- --prefix /opt/gplay
```

| Параметр | Что делает |
| --- | --- |
| `--version vX.Y.Z` | Версия вместо последней. Список — `--list`. |
| `--prefix DIR` | Установить в `DIR/bin` (по умолчанию `~/.local`). |
| `--bin-dir DIR` | Установить ровно в `DIR` (важнее `--prefix`). |
| `--force` | Переустановить, даже если эта версия уже стоит. |
| `--list` | Показать доступные версии и выйти. |

Нужны `sh`, `tar`, `curl` или `wget`, `sha256sum` или `shasum`. Чтобы прочитать скрипт перед запуском, сохраните его в файл: `curl -fsSL https://codeload.sourcecraft.tech/filipov-dev/play-console-mcp/tarball/refs/heads/install | tar -xzO > install.sh`.

## Homebrew

```bash
brew tap filipov-dev/tap https://git.sourcecraft.dev/filipov-dev/homebrew-tap.git
brew install filipov-dev/tap/play-console-mcp
play-console-mcp --version
```

- Tap размещён на SourceCraft, а не на GitHub, поэтому `brew tap` нужен полный адрес репозитория.
- Формулу устанавливайте по полному имени `filipov-dev/tap/play-console-mcp`: так Homebrew фиксирует, что вы доверяете формуле из стороннего tap.
- В Linux формула ставит статический бинарник, зависимостей у неё нет.

Обновление и удаление:

```bash
brew update && brew upgrade filipov-dev/tap/play-console-mcp
brew uninstall filipov-dev/tap/play-console-mcp
```

`connect` записывает в конфигурацию клиента путь, по которому был запущен бинарник, не раскрывая символических ссылок. Если запускать его как `play-console-mcp` из `PATH` Homebrew, в записи окажется ссылка `…/bin/play-console-mcp`, которая переживает `brew upgrade`. Если в записи клиента путь внутри `Cellar` (с номером версии), после обновления повторите `connect`.

## Готовый архив

Архивы и файл `SHA256SUMS` публикуются на [странице релизов](https://sourcecraft.dev/filipov-dev/play-console-mcp/releases). Имя архива: `play-console-mcp-<тег>-<платформа>.tar.gz`, например `play-console-mcp-v0.1.0-linux-x86_64.tar.gz`. Внутри — каталог с бинарником `play-console-mcp`, `README.md` и лицензиями.

Проверьте контрольную сумму (из каталога, куда скачаны архив и `SHA256SUMS`):

```bash
# Linux
grep linux-x86_64 SHA256SUMS | sha256sum -c -

# macOS
grep macos-universal SHA256SUMS | shasum -a 256 -c -
```

Распакуйте и установите бинарник в каталог из `PATH`:

```bash
tar -xzf play-console-mcp-v0.1.0-linux-x86_64.tar.gz
sudo install -m 0755 play-console-mcp-v0.1.0-linux-x86_64/play-console-mcp /usr/local/bin/
play-console-mcp --version
```

Чтобы обновиться, замените бинарник новым по тому же пути: конфигурацию клиентов трогать не нужно.

На macOS проверить подпись можно так (в выводе второй команды — строка `Authority=Developer ID Application: …`):

```bash
codesign --verify --strict --verbose=2 /usr/local/bin/play-console-mcp
codesign -dv --verbose=2 /usr/local/bin/play-console-mcp
```

## Из исходников

Нужен Rust 1.88 или новее (`rustup` подхватит канал из `rust-toolchain.toml`) и C-компилятор для криптографии TLS. Системные библиотеки D-Bus и OpenSSL не нужны.

```bash
cargo build --release
```

Бинарник: `target/release/play-console-mcp`. Скопируйте его в каталог из `PATH` или установите сразу:

```bash
cargo install --path crates/play-console-mcp
```

На macOS собранный локально бинарник не подписан Developer ID: после пересборки Keychain может снова спросить разрешение на доступ к ключу ([Решение проблем](troubleshooting.md#macos-keychain-спрашивает-разрешение)).

## Проверка

```bash
play-console-mcp --version
play-console-mcp toolsets          # наборы инструментов; ключ и сеть не нужны
play-console-mcp tools list        # инструменты, которые зарегистрирует serve с настройками по умолчанию
```

После сохранения ключа:

```bash
play-console-mcp auth status --check   # ключ в хранилище и проверочный запрос к API
play-console-mcp serve --status        # с какими настройками запустится сервер (без сети)
```

## Первое подключение

После установки создайте сервисный аккаунт и пригласите его в Play Console ([Сервисный аккаунт](service-account.md)), затем подключите сервер к клиенту: `play-console-mcp connect claude-code` или `play-console-mcp connect codex` ([Подключение к MCP-клиентам](clients.md)).

## Удаление

1. Отключите сервер в клиентах: `claude mcp remove --scope user play-console` (или `gplay-<профиль>`), таблица `[mcp_servers.play-console]` в `~/.codex/config.toml` или запись в конфигурации другого клиента.
2. Удалите ключи и настройки профилей: `play-console-mcp auth logout --profile <профиль> --forget` для каждого профиля.
3. Удалите ключи сервисных аккаунтов, которые больше не нужны, в Google Cloud и уберите доступ сервисного аккаунта в Play Console ([Отзыв ключа](service-account.md#отзыв-ключа)).
4. Удалите бинарник (`brew uninstall filipov-dev/tap/play-console-mcp` или файл из `PATH`) и, если осталась, папку `~/.config/play-console-mcp`.
