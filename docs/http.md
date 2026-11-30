# HTTP-режим и Docker

Обычно MCP-клиент сам запускает `play-console-mcp serve` на машине агента и говорит с ним через stdio. HTTP-режим (`serve --http-config <файл>`) нужен, когда у клиента нет локального бинарника (облачный агент, клиент только с удалёнными MCP-серверами) или когда один сервер с одним сервисным аккаунтом обслуживает нескольких агентов.

Ключ сервисного аккаунта при этом остаётся на стороне сервера и по сети не ходит. Клиенты приходят со своими токенами доступа к MCP; у каждого токена свой уровень доступа и наборы инструментов. Правила безопасности — в [Безопасности](security.md#http-режим).

## Как это устроено

- `POST /mcp` — Streamable HTTP без сессий: каждый запрос обрабатывается отдельно, ответы — `application/json`. `GET /health` — проверка готовности без токена.
- Все настройки — в одном [файле TOML](#файл-настроек), он читается при запуске. Неизвестное поле — ошибка запуска. После изменений перезапустите сервер.
- Адрес по умолчанию — `127.0.0.1:8768` (`listen`), то есть только локальные подключения.
- Учётные данные Google — из профиля на машине сервера (`profile`), как у stdio-сервера: ключ сервисного аккаунта в системном хранилище, gcloud impersonation или свой OAuth-клиент ([способы входа](service-account.md)). В контейнере — ключ сервисного аккаунта из файла секрета (`key_file`) с правами `0600` или `0400`: у gcloud impersonation и OAuth-клиента ключа нет, им нужен профиль на хосте.
- Клиент присылает `Authorization: Bearer <токен доступа>`. Сервер знает только SHA-256 токенов (`[[tokens]]`): без токена, с чужим или коротким токеном — `401`.
- Уровень доступа сервера (`access`) — потолок для токенов: токен с уровнем выше — ошибка запуска. `toolsets` — наборы для токенов, у которых своих наборов нет.
- Динамических наборов в HTTP-режиме нет. Пользовательские инструменты — только из `tools_file`: `tools.toml` пользователя не читается.
- У сервера нет доступа к файлам машины агента. Инструменты с файлами (загрузка сборок, экспорт страницы в магазине, отчёты, скачивание APK, `save_to`) работают только с каталогами сервера из `allow_path`; без него они не регистрируются.

## Файл настроек

Полный пример. Обязателен только раздел `[[tokens]]`. Пример для Docker — `http.example.toml` в корне репозитория.

```toml
# http.toml
listen = "127.0.0.1:8768"
allowed_hosts = ["play.example.com"]
allowed_origins = ["http://localhost:6274"]
max_request_bytes = 1048576

profile = "shared"
# key_file = "/run/secrets/play-console-key"   # вместо учётных данных профиля

access = "write"
allow_path = ["/srv/play-console"]
toolsets = ["apps", "releases", "reviews", "vitals"]
tools_file = ["/etc/play-console-mcp/tools.toml"]
timeout = 60
max_response_bytes = 262144
log_level = "info"

[[tokens]]
name = "ci"
sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"

[[tokens]]
name = "release-bot"
sha256 = "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"
access = "write"
toolsets = ["apps", "releases", "listing"]
```

| Поле | Что задаёт | По умолчанию |
| --- | --- | --- |
| `listen` | Адрес `<IP>:<порт>`. | `127.0.0.1:8768` |
| `allowed_hosts` | Дополнительные допустимые значения `Host`: имя (с любым портом) или `имя:порт`. | нет |
| `allowed_origins` | Допустимые `Origin` браузерных клиентов, например `http://localhost:6274` (`:*` — любой порт). | нет |
| `max_request_bytes` | Предел тела запроса, байты; больше — `413`. | `1048576` (1 МиБ) |
| `profile` | Профиль с учётными данными. Из него же берутся имена пакетов и бакет отчётов, в том числе с `key_file`, если такой профиль есть. | `default` |
| `key_file` | JSON-ключ сервисного аккаунта из файла секрета (`0600` или `0400`) вместо учётных данных профиля. | нет |
| `access` | Уровень доступа сервера и потолок для токенов: `read`, `write` или `destructive`. | `read` |
| `allow_path` | Каталоги сервера для инструментов с файлами. Относительный путь — от рабочего каталога сервера, каталоги должны существовать. | нет — файлы недоступны |
| `toolsets` | Наборы токенов без своих наборов или `["all"]`. | `apps`, `releases`, `reviews`, `vitals` |
| `tools_file` | Файлы [пользовательских инструментов](cli.md#tools). | нет |
| `timeout` | Таймаут одного запроса к API, секунды. Передача файлов — не меньше 300 секунд. | `60` |
| `max_response_bytes` | Предел текста результата для агента, байты. | `262144` (256 КиБ) |
| `log_level` | Уровень или фильтр логов в stderr. | `RUST_LOG`, иначе `warn` |
| `[[tokens]]` | [Токены доступа](#токены-доступа), хотя бы один. | обязательно |

Остальные настройки профиля (права, наборы, файлы инструментов, таймаут, пределы, логи) в HTTP-режиме не действуют, но его права остаются границей, как описано ниже.

### Права

Файл настроек может изменить и агент, поэтому с учётными данными профиля (ключ, gcloud impersonation или OAuth-клиент) он не даёт больше прав, чем есть у профиля:

- уровень `access` и каталоги `allow_path` нужно задать **и в файле, и в профиле** ([`play-console-mcp ui`](cli.md#ui)). Если в файле больше, чем в профиле, сервер не запустится;
- на macOS права профиля ещё и одобрены владельцем. Неодобренные права не действуют: сервер работает с одобренными, уровни токенов понижаются вместе с ними, в stderr выводится предупреждение.

С `key_file` права задаёт только файл настроек. Если у всех токенов [свой токен Google](#свой-токен-google-у-клиента), учётные данные сервера не используются и права тоже задаёт только файл. Защитите его от изменений: сделайте его владельцем другого пользователя или монтируйте только на чтение.

## Токены доступа

Токен доступа — случайная строка не короче 32 символов, которую оператор сервера выдаёт клиенту. Это не ключ и не access token Google: токен только пускает к серверу. Создайте токен и его хеш:

```bash
TOKEN="$(openssl rand -hex 32)"
printf '%s' "$TOKEN" | sha256sum      # macOS: shasum -a 256
```

Токен отдайте клиенту (в конфигурацию его MCP-клиента), в файл настроек запишите только хеш:

```toml
[[tokens]]
name = "ci"
sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
```

| Поле токена | Что задаёт | По умолчанию |
| --- | --- | --- |
| `name` | Имя в логах сервера: `A-Z`, `a-z`, `0-9`, `.`, `_`, `-`, до 64 символов. | обязательно |
| `sha256` | SHA-256 токена, 64 шестнадцатеричных символа. | обязательно |
| `access` | Уровень доступа, не выше `access` сервера. | `read` |
| `toolsets` | Наборы токена или `["all"]`. | наборы сервера |
| `google_token` | `server` — запросы с учётными данными сервера, `client` — с [токеном Google клиента](#свой-токен-google-у-клиента). | `server` |

Имена и хеши не должны повторяться; неизвестные поля, неизвестные наборы и уровни — ошибка запуска. Чтобы отозвать токен, удалите его запись и перезапустите сервер.

### Свой токен Google у клиента

У записи с `google_token = "client"` учётные данные сервера не используются: клиент присылает свой access token Google в заголовке `X-Google-Access-Token` (например, полученный `gcloud auth print-access-token` для своего аккаунта с доступом к Play Console). Сервер передаёт его в API Google только в этом запросе и нигде не сохраняет. Без заголовка такой запрос получает `400`; токену с учётными данными сервера (`google_token = "server"`, по умолчанию) присылать заголовок нельзя.

Токен клиента один на все API: для инструментов Firebase App Distribution (`firebase-distribution`) он должен быть выпущен с областью `https://www.googleapis.com/auth/cloud-platform` (у `gcloud auth print-access-token` для своего аккаунта она есть). С учётными данными сервера (`google_token = "server"`) токен Firebase с этой областью сервер выпускает сам, отдельно от токена Google Play ([Firebase App Distribution](service-account.md#firebase-app-distribution)).

```toml
[[tokens]]
name = "own-google"
sha256 = "..."
google_token = "client"
```

Если у всех токенов `google_token = "client"`, ключ серверу не нужен: уберите `key_file`, с ним сервер не запустится.

## Запуск на машине

```bash
play-console-mcp auth login --profile shared --key-file ~/Downloads/service-account.json
play-console-mcp serve --http-config ~/play-console/http.toml   # profile = "shared"
# play-console-mcp: MCP endpoint http://127.0.0.1:8768/mcp
```

Профиль задаёт поле `profile` файла. С `--profile` или переменной `PLAY_CONSOLE_MCP_PROFILE` сервер не запустится. Если нужны права сверх чтения, сначала дайте их профилю в `play-console-mcp ui` ([Права](#права)).

`Host` запроса должен быть loopback-именем, адресом `listen` или именем из `allowed_hosts`, иначе `403` (защита от DNS rebinding). Запросы из браузера с заголовком `Origin` отклоняются, пока `Origin` не разрешён в `allowed_origins`. Сервер завершается по SIGINT и SIGTERM.

Вне loopback ставьте сервер за reverse proxy с TLS (nginx, Caddy, Traefik) или в закрытую сеть и добавьте имя прокси в `allowed_hosts`: сервер говорит по обычному HTTP, а токены доступа идут в заголовках.

## Docker

В репозитории есть `Dockerfile` (статический бинарник musl в минимальном образе Alpine, пользователь `10001`, `HEALTHCHECK` по `/health`) и примеры `compose.yaml` и `http.example.toml`.

```bash
mkdir -p secrets
cp ~/Downloads/service-account.json secrets/service-account.json
sudo chown 10001 secrets/service-account.json   # владелец — пользователь контейнера
chmod 600 secrets/service-account.json
cp http.example.toml http.toml                  # впишите в него SHA-256 своего токена
docker compose up --build -d
curl http://127.0.0.1:8768/health
```

- Ключ монтируется секретом `/run/secrets/play-console-key` и в образ не попадает (`secrets/` и ключи исключены `.dockerignore` и `.gitignore`). Файл секрета Docker Compose монтирует с правами и владельцем файла хоста, поэтому владельцем должен быть uid `10001` (или запускайте контейнер с `user:` владельца файла). Ключ с правами для группы или остальных сервер не принимает.
- `http.toml` монтируется только на чтение в `/etc/play-console-mcp/http.toml`. Его должен читать uid `10001` (например, права `0644`): ключей и самих токенов в нём нет. В образе файла настроек нет, без него контейнер не запустится.
- В контейнере нужен `listen = "0.0.0.0:8768"`, как в примере: иначе опубликованный порт не ответит.
- Порт публикуется только на loopback хоста (`127.0.0.1:8768`). `allowed_hosts = ["play-console-mcp"]` в примере разрешает обращения других контейнеров той же сети по имени сервиса.
- Уровень доступа, наборы и другие настройки меняйте в `http.toml`, затем перезапустите контейнер (`docker compose restart`). Контейнер работает с `read_only`, без capabilities и с `no-new-privileges`. Для инструментов с файлами смонтируйте каталог с правами на запись для uid `10001` и добавьте его путь в контейнере в `allow_path`.

Без Compose:

```bash
docker build -t play-console-mcp .
docker run --rm -p 127.0.0.1:8768:8768 \
  -v "$PWD/http.toml:/etc/play-console-mcp/http.toml:ro" \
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
| `401` с `WWW-Authenticate: Bearer` | Нет `Authorization: Bearer …`, токен короче 32 символов или его хеша нет в `[[tokens]]`. |
| `400 missing_google_token` / `unexpected_google_token` | Токену с `google_token = "client"` не прислали `X-Google-Access-Token`, или прислали токену с `google_token = "server"`. |
| `403` | `Host` не разрешён (`allowed_hosts`) или браузерный `Origin` не разрешён (`allowed_origins`). |
| `413` | Тело больше `max_request_bytes`. |

## Переход с флагов

Раньше HTTP-режим запускался как `serve --http …` и все настройки передавались флагами. С этими флагами сервер теперь не запускается и называет `--http-config`. Перенесите их в файл:

| Флаг | Поле файла |
| --- | --- |
| `--http` | `serve --http-config <файл>` |
| `--listen` | `listen` |
| `--profile`, `PLAY_CONSOLE_MCP_PROFILE` | `profile` |
| `--key-file` | `key_file` |
| `--access-tokens <файл>` | записи `[[tokens]]` из этого файла, без изменений |
| `--allowed-host`, `--allowed-origin` | `allowed_hosts`, `allowed_origins` (списки) |
| `--max-request-bytes` | `max_request_bytes` |
| `--allow-write` | `access = "write"` |
| `--allow-destructive` | `access = "destructive"` |
| `--allow-path`, `--toolsets`, `--tools-file` | `allow_path`, `toolsets`, `tools_file` (списки) |
| `--timeout`, `--max-response-bytes`, `--log-level` | `timeout`, `max_response_bytes`, `log_level` |

С учётными данными профиля права теперь ограничены правами профиля, на macOS — одобренными. Задайте их в `play-console-mcp ui` ([Права](#права)).
