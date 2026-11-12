# HTTP-режим и Docker

Обычно MCP-клиент сам запускает `play-console-mcp serve` на машине агента и говорит с ним через stdio. HTTP-режим (`serve --http`) нужен, когда у клиента нет локального бинарника (облачный агент, клиент только с удалёнными MCP-серверами) или когда один сервер с одним сервисным аккаунтом обслуживает нескольких агентов.

Ключ сервисного аккаунта при этом остаётся на стороне сервера и по сети не ходит. Клиенты приходят со своими токенами доступа к MCP; у каждого токена свой уровень доступа и наборы инструментов. Правила безопасности — в [Безопасности](security.md#http-режим).

## Как это устроено

- `POST /mcp` — Streamable HTTP без сессий: каждый запрос обрабатывается отдельно, ответы — `application/json`. `GET /health` — проверка готовности без токена.
- Адрес по умолчанию — `127.0.0.1:8768` (`--listen`), то есть только локальные подключения.
- Учётные данные Google — из профиля `--profile` на машине сервера, как у stdio-сервера: ключ сервисного аккаунта в системном хранилище, gcloud impersonation или свой OAuth-клиент ([способы входа](service-account.md)). В контейнере — ключ сервисного аккаунта из файла секрета `--key-file` с правами `0600` или `0400`: у gcloud impersonation и OAuth-клиента ключа нет, им нужен профиль на хосте.
- Клиент присылает `Authorization: Bearer <токен доступа>`. Сервер знает только SHA-256 токенов (файл `--access-tokens`): без токена, с чужим или коротким токеном — `401`.
- Уровень доступа сервера (`--allow-write`, `--allow-destructive`) — потолок для токенов: токен с уровнем выше — ошибка запуска. `--toolsets` — наборы для токенов, у которых своих наборов нет.
- Динамических наборов (`--dynamic-toolsets`) и `--status` в HTTP-режиме нет. Пользовательские инструменты — только из `--tools-file`.
- У сервера нет доступа к файлам машины агента. Инструменты с файлами (загрузка сборок, экспорт страницы в магазине, отчёты, скачивание APK, `save_to`) работают только с каталогами сервера из `--allow-path`; без него они не регистрируются.

## Токены доступа

Токен доступа — случайная строка не короче 32 символов, которую оператор сервера выдаёт клиенту. Это не ключ и не access token Google: токен только пускает к серверу. Создайте токен и его хеш:

```bash
TOKEN="$(openssl rand -hex 32)"
printf '%s' "$TOKEN" | sha256sum      # macOS: shasum -a 256
```

Токен отдайте клиенту (в конфигурацию его MCP-клиента), в файл сервера запишите только хеш:

```toml
# tokens.toml
[[tokens]]
name = "ci"              # имя в логах сервера: A-Z, a-z, 0-9, ".", "_", "-", до 64 символов
sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
# access = "read"        # read (по умолчанию) | write | destructive
# toolsets = ["apps", "releases", "reviews", "vitals"]   # по умолчанию --toolsets сервера

[[tokens]]
name = "release-bot"
sha256 = "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"
access = "write"
toolsets = ["apps", "releases", "listing"]
```

Имена и хеши не должны повторяться; неизвестные поля, неизвестные наборы и уровни — ошибка запуска. Чтобы отозвать токен, удалите его запись и перезапустите сервер.

### Свой токен Google у клиента

У записи с `google_token = "client"` ключ сервера не используется: клиент присылает свой access token Google в заголовке `X-Google-Access-Token` (например, полученный `gcloud auth print-access-token` для своего аккаунта с доступом к Play Console). Сервер передаёт его в API Google только в этом запросе и нигде не сохраняет. Без заголовка такой запрос получает `400`; токену с ключом сервера (`google_token = "server"`, по умолчанию) присылать заголовок нельзя.

Токен клиента один на все API: для инструментов Firebase App Distribution (`firebase-distribution`) он должен быть выпущен с областью `https://www.googleapis.com/auth/cloud-platform` (у `gcloud auth print-access-token` для своего аккаунта она есть). С ключом сервера (`google_token = "server"`) токен Firebase с этой областью сервер выпускает сам, отдельно от токена Google Play ([Firebase App Distribution](service-account.md#firebase-app-distribution)).

```toml
[[tokens]]
name = "own-google"
sha256 = "..."
google_token = "client"
```

Если у всех токенов `google_token = "client"`, ключ серверу не нужен: запускайте без `--key-file` (с ним сервер сообщит, что флаг не используется).

## Запуск на машине

```bash
play-console-mcp auth login --profile shared --key-file ~/Downloads/service-account.json
play-console-mcp serve --http --profile shared --access-tokens ~/play-console/tokens.toml
# play-console-mcp: MCP endpoint http://127.0.0.1:8768/mcp
```

Флаги HTTP-режима:

| Флаг | Что делает |
| --- | --- |
| `--http` | Обслуживать MCP по HTTP вместо stdio. |
| `--listen <IP:порт>` | Адрес, по умолчанию `127.0.0.1:8768`. |
| `--access-tokens <путь>` | Файл токенов доступа (обязателен). |
| `--key-file <путь>` | Ключ из файла секрета (`0600` или `0400`) вместо системного хранилища. |
| `--allowed-host <имя>` | Дополнительное допустимое значение `Host` (имя — с любым портом, или `имя:порт`); повторяемый. |
| `--allowed-origin <origin>` | Допустимый `Origin` браузерного клиента, например `http://localhost:6274` (`:*` — любой порт); повторяемый. |
| `--max-request-bytes <байты>` | Лимит тела запроса, по умолчанию 1048576 (1 МиБ); больше — `413`. |

Остальные флаги `serve` (`--allow-write`, `--allow-destructive`, `--toolsets`, `--tools-file`, `--allow-path`, `--timeout`, `--max-response-bytes`, `--log-level`) работают как в [справочнике CLI](cli.md#serve). Настройки профиля (имена пакетов, бакет отчётов) берутся из `profiles.toml`, а флаги доступа и наборы профиля — нет: в HTTP-режиме уровень задают флаги сервера и файл токенов.

`Host` запроса должен быть loopback-именем, адресом `--listen` или `--allowed-host`, иначе `403` (защита от DNS rebinding). Запросы из браузера с заголовком `Origin` отклоняются, пока `Origin` не разрешён `--allowed-origin`. Сервер завершается по SIGINT и SIGTERM.

Вне loopback ставьте сервер за reverse proxy с TLS (nginx, Caddy, Traefik) или в закрытую сеть и добавьте имя прокси через `--allowed-host`: сервер говорит по обычному HTTP, а токены доступа идут в заголовках.

## Docker

В репозитории есть `Dockerfile` (статический бинарник musl в минимальном образе Alpine, пользователь `10001`, `HEALTHCHECK` по `/health`) и пример `compose.yaml`.

```bash
mkdir -p secrets
cp ~/Downloads/service-account.json secrets/service-account.json
sudo chown 10001 secrets/service-account.json   # владелец — пользователь контейнера
chmod 600 secrets/service-account.json
# tokens.toml — рядом с compose.yaml, см. «Токены доступа»
docker compose up --build -d
curl http://127.0.0.1:8768/health
```

- Ключ монтируется секретом `/run/secrets/play-console-key` и в образ не попадает (`secrets/` и ключи исключены `.dockerignore` и `.gitignore`). Файл секрета Docker Compose монтирует с правами и владельцем файла хоста, поэтому владельцем должен быть uid `10001` (или запускайте контейнер с `user:` владельца файла). Ключ с правами для группы или остальных сервер не принимает.
- Файл токенов монтируется только на чтение в `/etc/play-console-mcp/tokens.toml`.
- Порт публикуется только на loopback хоста (`127.0.0.1:8768`). `--allowed-host play-console-mcp` в примере разрешает обращения других контейнеров той же сети по имени сервиса.
- Уровень доступа сервера и наборы по умолчанию добавляйте в `command` (`--allow-write`, `--toolsets apps,releases`). Контейнер работает с `read_only`, без capabilities и с `no-new-privileges`. Для инструментов с файлами смонтируйте каталог с правами на запись для uid `10001` и передайте его в `--allow-path`.

Без Compose:

```bash
docker build -t play-console-mcp .
docker run --rm -p 127.0.0.1:8768:8768 \
  -v "$PWD/tokens.toml:/etc/play-console-mcp/tokens.toml:ro" \
  -v "$PWD/secrets/service-account.json:/run/secrets/play-console-key:ro" \
  play-console-mcp
```

## Подключение клиента

Клиенту нужны адрес `/mcp` и токен доступа в заголовке `Authorization`. Claude Code:

```bash
claude mcp add --transport http --scope user play-console http://127.0.0.1:8768/mcp \
  --header "Authorization: Bearer $TOKEN"
```

Токен сохраняется в конфигурации Claude Code (для `--scope project` — в `.mcp.json` проекта, не коммитьте его).

Codex (`~/.codex/config.toml`), токен — из переменной окружения, в которой запускается Codex (сам `play-console-mcp` её не читает):

```toml
[mcp_servers.play-console]
url = "http://127.0.0.1:8768/mcp"
bearer_token_env_var = "PLAY_CONSOLE_MCP_TOKEN"
# Для токена с google_token = "client":
# env_http_headers = { "X-Google-Access-Token" = "GOOGLE_ACCESS_TOKEN" }
```

Клиенты с форматом `mcpServers`:

```json
{
  "mcpServers": {
    "play-console": {
      "type": "http",
      "url": "http://127.0.0.1:8768/mcp",
      "headers": { "Authorization": "Bearer <токен доступа>" }
    }
  }
}
```

Для токена с `google_token = "client"` добавьте заголовок `X-Google-Access-Token: <access token Google>`; он живёт не больше часа, обновляйте его в конфигурации клиента. `connect` и `key exec` к HTTP-режиму не относятся: они работают с локальным бинарником и системным хранилищем машины агента.

## Проверка

```bash
curl http://127.0.0.1:8768/health
curl -s http://127.0.0.1:8768/mcp \
  -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
  -H "Authorization: Bearer $TOKEN" \
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

| Ответ | Причина |
| --- | --- |
| `401` с `WWW-Authenticate: Bearer` | Нет `Authorization: Bearer …`, токен короче 32 символов или его хеша нет в файле токенов. |
| `400 missing_google_token` / `unexpected_google_token` | Токену с `google_token = "client"` не прислали `X-Google-Access-Token`, или прислали токену с ключом сервера. |
| `403` | `Host` не разрешён (`--allowed-host`) или браузерный `Origin` не разрешён (`--allowed-origin`). |
| `413` | Тело больше `--max-request-bytes`. |
