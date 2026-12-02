# Установка и обновление

`play-console-mcp` — один бинарник: и MCP-сервер (`serve`), и CLI для настройки (`connect`, `auth`, `key exec`, `call`, `ui`, `toolsets`, `tools`). Готовые сборки есть для macOS, Linux и Windows.

## Платформы

| Платформа | Сборка | Хранилище ключа |
| --- | --- | --- |
| macOS, Apple silicon и Intel | универсальный бинарник, подписан Developer ID и нотаризован | Keychain |
| Linux x86_64 | статический бинарник (musl), без зависимостей | Secret Service |
| Linux aarch64 | статический бинарник (musl), без зависимостей | Secret Service |
| Windows x86_64 | архив `.zip`, статический CRT (Visual C++ Redistributable не нужен), без подписи кода | Credential Manager |

Linux-бинарник собран статически: ему не нужны glibc определённой версии, `libdbus-1`, OpenSSL и другие системные библиотеки, он запускается в любом дистрибутиве, включая Alpine и slim-образы. Для HTTPS-запросов к API Google нужны корневые сертификаты системы (пакет `ca-certificates`).

В Linux ключ хранится через Secret Service (GNOME Keyring, KDE Wallet, KeePassXC и т. п.): провайдер должен быть запущен в сессии D-Bus пользователя. Запасного файлового хранилища нет — см. [Linux без Secret Service](troubleshooting.md#linux-secret-service-недоступен).

## Установочный скрипт

Одна команда для Linux (x86_64, aarch64) и macOS, Homebrew не нужен:

```bash
curl -fsSL https://codeload.github.com/filipov-dev/play-console-mcp/tar.gz/refs/heads/install | tar -xzO | sh
```

Адрес — архив ветки `install` копии репозитория на GitHub: в ней лежит только `install.sh` со списком релизов (адреса архивов и их SHA-256), его обновляет релизный конвейер. `tar -xzO` печатает скрипт, `sh` выполняет. Архивы релизов тоже лежат на GitHub. Прежний адрес `https://codeload.sourcecraft.tech/filipov-dev/play-console-mcp/tarball/refs/heads/install` работает и ставит те же архивы.

Что делает скрипт:

- определяет ОС и архитектуру и выбирает архив релиза (`linux-x86_64`, `linux-aarch64` или `macos-universal`);
- скачивает архив и `SHA256SUMS` релиза и сверяет сумму архива; при расхождении ничего не устанавливает;
- кладёт бинарник в `~/.local/bin/play-console-mcp` без `sudo`; замена атомарная, уже запущенный сервер продолжает работать со старой копией;
- если каталога нет в `PATH`, подсказывает, как его добавить.

Повторный запуск обновляет бинарник до последней версии (если она уже стоит — ничего не скачивает). Путь не меняется, поэтому `connect` повторять не нужно.

Параметры передаются через `sh -s --`:

```bash
# Конкретная версия
curl -fsSL https://codeload.github.com/filipov-dev/play-console-mcp/tar.gz/refs/heads/install | tar -xzO | sh -s -- --version v0.1.0

# Другой каталог: бинарник попадёт в /opt/gplay/bin
curl -fsSL https://codeload.github.com/filipov-dev/play-console-mcp/tar.gz/refs/heads/install | tar -xzO | sh -s -- --prefix /opt/gplay
```

| Параметр | Что делает |
| --- | --- |
| `--version vX.Y.Z` | Версия вместо последней. Список — `--list`. |
| `--prefix DIR` | Установить в `DIR/bin` (по умолчанию `~/.local`). |
| `--bin-dir DIR` | Установить ровно в `DIR` (важнее `--prefix`). |
| `--force` | Переустановить, даже если эта версия уже стоит. |
| `--list` | Показать доступные версии и выйти. |

Нужны `sh`, `tar`, `curl` или `wget`, `sha256sum` или `shasum`. Чтобы прочитать скрипт перед запуском, сохраните его в файл: `curl -fsSL https://codeload.github.com/filipov-dev/play-console-mcp/tar.gz/refs/heads/install | tar -xzO > install.sh`.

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

На macOS и в Linux `connect` и `play-console-mcp ui` записывают в конфигурацию клиента ссылку Homebrew `…/bin/play-console-mcp`, а если её нет — `…/opt/play-console-mcp/bin/play-console-mcp`. Обе ссылки после `brew upgrade` ведут на новую версию, поэтому подключать сервер заново не нужно.

Если в записи уже есть путь внутри `Cellar` с номером версии (так записывали прежние версии в Linux), после обновления он перестанет работать. Исправьте запись один раз: повторите `connect` или нажмите `f` на вкладке 3 (Clients) в `play-console-mcp ui`. `f` исправляет такую запись, даже если других ошибок в ней нет. Запись Claude Code с переменными окружения обе команды могут не изменить, чтобы не потерять переменные: тогда они покажут новую команду, и её нужно вписать вручную ([connect](cli.md#connect)).

## Готовый архив

Архивы и файл `SHA256SUMS` публикуются на [странице релизов](https://github.com/filipov-dev/play-console-mcp/releases). Имя архива: `play-console-mcp-<тег>-<платформа>.tar.gz`, например `play-console-mcp-v0.1.0-linux-x86_64.tar.gz` (для Windows — `.zip`, см. [Windows](#windows)). Внутри — каталог с бинарником `play-console-mcp`, `README.md` и лицензиями.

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

## Windows

Для Windows есть только архив `play-console-mcp-<тег>-windows-x86_64.zip` на [странице релизов](https://github.com/filipov-dev/play-console-mcp/releases): установочный скрипт и Homebrew Windows не поддерживают. Внутри архива — каталог с `play-console-mcp.exe`, `README.md` и лицензиями. Бинарнику не нужен Visual C++ Redistributable и другие библиотеки.

Скачайте архив и `SHA256SUMS` в один каталог и выполните в PowerShell из него (тег замените на нужный):

```powershell
$tag = 'v0.3.1'
$zip = "play-console-mcp-$tag-windows-x86_64.zip"

# Контрольная сумма: значение должно совпасть со строкой архива в SHA256SUMS
(Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
Select-String -SimpleMatch $zip SHA256SUMS

# Распаковка и установка в профиль пользователя (права администратора не нужны)
Unblock-File $zip
Expand-Archive $zip -DestinationPath "$env:TEMP\play-console-mcp" -Force
$dir = "$env:LOCALAPPDATA\Programs\play-console-mcp"
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "$env:TEMP\play-console-mcp\play-console-mcp-$tag-windows-x86_64\play-console-mcp.exe" $dir -Force
```

Добавьте каталог в `PATH` пользователя (один раз) и откройте новое окно терминала:

```powershell
$dir = "$env:LOCALAPPDATA\Programs\play-console-mcp"
$path = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($path -split ';') -notcontains $dir) {
  [Environment]::SetEnvironmentVariable('Path', "$path;$dir", 'User')
}
```

```powershell
play-console-mcp --version
```

Бинарник не подписан сертификатом подписи кода. Если открыть его из Проводника или из браузера, SmartScreen может показать «Система Windows защитила ваш компьютер»: проверьте контрольную сумму и нажмите «Подробнее» → «Выполнить в любом случае». `Unblock-File` снимает с архива отметку «загружено из интернета», и распакованный бинарник её не получает. В Windows 11 со включённым Smart App Control неподписанные программы блокируются без возможности запуска — используйте другую машину или соберите бинарник из исходников.

Ключи хранятся в Windows Credential Manager (общие учётные данные `<профиль>.dev.filipov.play-console-mcp`; ключ не помещается в одну запись и занимает несколько: см. [Безопасность](security.md#ключ-сервисного-аккаунта-и-access-token)), настройки профилей — в `%APPDATA%\play-console-mcp\profiles.toml`.

Чтобы обновиться, замените `play-console-mcp.exe` новым по тому же пути: конфигурацию клиентов трогать не нужно. Пока MCP-клиент держит сервер запущенным, файл занят — закройте клиент или сначала переименуйте старый файл (`Rename-Item play-console-mcp.exe play-console-mcp.old.exe`; переименовать запущенный файл Windows разрешает) и удалите его после перезапуска клиента.

Особенности `connect`, `key exec` и Credential Manager в Windows — в разделе [Подключение к MCP-клиентам](clients.md#windows).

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
play-console-mcp tools list        # инструменты, которые зарегистрирует serve с профилем default
```

После сохранения ключа:

```bash
play-console-mcp auth status           # ключ в хранилище и настройки сервера (без сети)
play-console-mcp auth status --check   # то же и проверочный запрос к API
```

## Первое подключение

После установки создайте сервисный аккаунт и пригласите его в Play Console ([Сервисный аккаунт](service-account.md)), затем подключите сервер к клиенту: `play-console-mcp connect claude-code` или `play-console-mcp connect codex` ([Подключение к MCP-клиентам](clients.md)).

## Удаление

1. Отключите сервер в клиентах: `claude mcp remove --scope user play-console` (или `gplay-<профиль>`), таблица `[mcp_servers.play-console]` в `~/.codex/config.toml` или запись в конфигурации другого клиента.
2. Удалите ключи, настройки профилей и одобрения прав: `play-console-mcp auth logout --profile <профиль> --forget` для каждого профиля.
3. Удалите ключи сервисных аккаунтов, которые больше не нужны, в Google Cloud и уберите доступ сервисного аккаунта в Play Console ([Отзыв ключа](service-account.md#отзыв-ключа)).
4. Удалите бинарник (`brew uninstall filipov-dev/tap/play-console-mcp` или файл из `PATH`) и, если осталась, папку `~/.config/play-console-mcp`.
