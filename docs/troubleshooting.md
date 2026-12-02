# Решение проблем

Первым делом посмотрите, готов ли профиль и с какими настройками запустится сервер:

```bash
play-console-mcp auth status --profile <профиль>          # без сети: вход и настройки сервера
play-console-mcp auth status --profile <профиль> --check  # то же и проверочный запрос к API
```

Команда показывает, есть ли ключ (без значения), адрес сервисного аккаунта в маске, проект, действующие права и их одобрение, разрешённые каталоги, наборы, число инструментов, пользовательские инструменты, пределы и логи. С `--check` она ещё получает access token и выполняет `GET /v1beta1/apps:search` к Play Developer Reporting API. Если профиль не готов или сервер с его настройками не запустится, команда называет причину и завершается ненулевым кодом ([подробнее](cli.md#auth-status)).

## Вместо инструментов только `setup_required`

Запись в клиенте сделана прежней версией и содержит флаги, которых больше нет. Исправьте её в `play-console-mcp ui` и проверьте настройки профиля: [Переход с прежних версий](cli.md#переход-с-прежних-версий).

## Homebrew не ставит формулу из стороннего tap

Устанавливайте по полному имени, а tap добавляйте с полным адресом: он размещён на SourceCraft, а не на GitHub.

```bash
brew tap filipov-dev/tap https://git.sourcecraft.dev/filipov-dev/homebrew-tap.git
brew install filipov-dev/tap/play-console-mcp
```

## «no service account key is stored for profile …»

Для профиля из `serve --profile` нет ключа в системном хранилище. Проверьте имя профиля в конфигурации клиента (`play-console` — профиль `default`, `gplay-<профиль>` — остальные) и сохраните ключ:

```bash
play-console-mcp auth status --profile <профиль>
play-console-mcp auth login --profile <профиль> --key-file ~/Downloads/service-account.json
```

Если файла ключа больше нет, создайте новый ключ в Google Cloud ([Сервисный аккаунт и JSON-ключ](service-account.md#сервисный-аккаунт-и-json-ключ)): скачать прежний повторно нельзя.

## Ключ не принят при сохранении

`auth login` и `connect` проверяют файл до запроса к API:

- **Не JSON-ключ сервисного аккаунта.** Нужен файл, который скачивается в Google Cloud: Service accounts → Keys → Add key → JSON. Файл OAuth-клиента (`client_secret_….json`), ключ P12 или файл `gcloud auth application-default login` не подходят.
- **`token_uri` не на `oauth2.googleapis.com`.** Файл изменён или получен не из Google Cloud: создайте новый ключ.
- **Файл больше 16 КиБ.** Это не JSON-ключ сервисного аккаунта.

## API не включено

Ошибка вида `the Google Play Developer Reporting API is not enabled in Google Cloud project …` при `auth login`, `connect` или `auth status --check`, либо ошибка инструмента с причиной `SERVICE_DISABLED` или `accessNotConfigured` и текстом Google `… API has not been used in project … before or it is disabled`.

Включите в проекте сервисного аккаунта (APIs & Services → Library) **Google Play Android Developer API** и **Google Play Developer Reporting API** ([Проект Google Cloud и API](service-account.md#проект-google-cloud-и-api)); для набора `games` — ещё Play Games Services Publishing и Management API. Включение начинает действовать через несколько минут; затем повторите запрос. Проект — тот, в котором создан сервисный аккаунт (`project_id` ключа, его показывает `auth status`).

## Нет доступа: HTTP 403

Ошибка `HTTP 403` у инструмента (`PERMISSION_DENIED`, `The caller does not have permission`, `The current user has insufficient permissions…`) или `the service account has no access to Play Console` при проверке ключа:

- **Сервисный аккаунт не приглашён в Play Console** или приглашён в другой кабинет. Play Console → Users and permissions → Invite new users, адрес сервисного аккаунта ([Приглашение](service-account.md#приглашение-в-play-console)).
- **Нет прав на это приложение или действие.** Например, релизы в production требуют права Release to production, ответы на отзывы — Reply to reviews, проверка покупок — View financial data, возвраты — Manage orders and subscriptions. Права выдаются на приложение (App permissions) или на весь кабинет (Account permissions) — [Права по задачам](service-account.md#права-по-задачам).
- **Права выданы только что.** Новые права иногда начинают действовать не сразу (бывает до суток).
- **Отчёты из бакета (`report_download`).** Нужны права уровня аккаунта: View app information and download bulk reports, для финансовых отчётов ещё View financial data. Права на отдельные приложения к бакету доступа не дают. Проверьте и имя бакета ([Бакет отчётов](service-account.md#бакет-отчётов)).
- **API не включено** — `403` с причиной `SERVICE_DISABLED`, см. [выше](#api-не-включено).

`403` — не временная ошибка: повтор без изменения прав не поможет. Агент получает подсказку проверить приглашение и права и сообщает пользователю, что проверить.

## Ключ отклонён: HTTP 401

`Google rejected the access token of the service account (… HTTP 401)` или ошибка получения access token (`could not get an access token for the stored service account key`):

- **Ключ удалён** в Google Cloud или **сервисный аккаунт отключён.** Создайте новый ключ и сохраните: `play-console-mcp auth login --profile <профиль> --key-file <новый ключ>`.
- **Срок ключа истёк**, если политика организации ограничивает срок жизни ключей (`iam.serviceAccountKeyExpiryHours`).
- **Часы компьютера сильно расходятся с реальным временем.** JWT для получения токена содержит время выпуска; при большом расхождении Google его отклоняет. Включите синхронизацию времени (NTP).

После замены ключа перезапустите сервер в клиенте (`/mcp` в Claude Code или перезапуск клиента).

## Организация не даёт создать ключ

Create new key в Google Cloud выдаёт ошибку о политике организации (`iam.disableServiceAccountKeyCreation`). Войдите без ключа через [gcloud impersonation](service-account.md#вход-без-ключа-gcloud-impersonation), попросите администратора разрешить ключи для отдельного проекта или создайте проект вне организации — [Если организация запрещает ключи](service-account.md#если-организация-запрещает-ключи).

## gcloud impersonation

Ошибки профиля gcloud (`auth login --impersonate`) начинаются с `could not get an access token through gcloud impersonation` и содержат подсказку и обрезанный вывод gcloud:

- **`gcloud (the Google Cloud CLI) was not found`** — gcloud не установлен или не найден по сохранённому пути (например, после переустановки). Установите [Google Cloud CLI](https://cloud.google.com/sdk/docs/install) и повторите `auth login --impersonate <адрес>` (при необходимости с `--gcloud <путь>`): путь в профиле обновится.
- **`gcloud is not signed in or the sign-in has expired`** — выполните `gcloud auth login` (в терминале, не через агента) и повторите запрос. Если организация требует периодически входить заново, это повторяется.
- **`Your gcloud account may not impersonate …`** (`PERMISSION_DENIED`, `iam.serviceAccounts.getAccessToken`) — вашему аккаунту не выдана роль Service Account Token Creator на сервисном аккаунте или она ещё не применилась (несколько минут). Проверьте и аккаунт gcloud: `gcloud auth list` показывает активный.
- **`The IAM Service Account Credentials API … is not enabled`** — включите iamcredentials.googleapis.com в проекте сервисного аккаунта.
- **`gcloud did not finish in 60 seconds`** — gcloud завис (например, ждёт сеть или обновление компонентов). Проверьте, что `gcloud auth print-access-token --impersonate-service-account=<адрес>` работает в терминале.

Токен выдан, но API отвечает `403` — значит, сервисный аккаунт не приглашён в Play Console или у него нет прав: см. [Нет доступа: HTTP 403](#нет-доступа-http-403).

## Вход через OAuth-клиент

Ошибки профиля `oauth` (`auth login --oauth-client`):

- **`this client is of type Web application`** или **`the installed object is missing`** — нужен JSON клиента типа Desktop app ([Свой OAuth-клиент](service-account.md#вход-под-своим-google-аккаунтом-свой-oauth-клиент)).
- **`Google did not grant access (access_denied)`** — вход отменён или аккаунт не добавлен в тестовые пользователи приложения в режиме Testing (Google Auth Platform → Audience → Test users).
- **`Google did not grant access to …`** — на странице согласия снята галочка у одной из областей. Войдите снова и разрешите все доступы.
- **`invalid_grant` и `The saved sign-in has expired or was revoked`** — refresh token истёк или отозван. В режиме Testing он живёт 7 дней: войдите снова (`auth login --oauth-client …`) или переведите приложение в режим In production.
- **`invalid_client`** — клиент удалён, выключен или его секрет сброшен: скачайте JSON клиента заново и войдите снова.
- **`does not include the scope …`** — запрошена область, на которую не было согласия при входе (например, другим API Google). Войдите снова с `--oauth-scope <область>`.
- **HTTP 403 `your Google account has no access to Play Console`** — аккаунт, которым вы вошли, не пользователь этого кабинета Play Console, или в проекте OAuth-клиента не включены Google Play Android Developer API и Google Play Developer Reporting API.
- Браузер на другой машине и страница `127.0.0.1` не открылась — это ожидаемо: скопируйте адрес из адресной строки и вставьте в терминал, где ждёт `auth login`.

## Конфликт edit и один активный edit

У приложения в Google Play может быть только один активный edit. Новый edit, открытый другим инструментом, fastlane, CI или человеком в Play Console, делает прежний недействительным, а edit, который давно не трогали, истекает. Признаки — ошибка `HTTP 400`, `409` или `412` у инструмента с `editId`, например `This Edit has been deleted`, или подсказка сервера `An edit can be used only while it is open`.

- Откройте новый edit (`create_edit`) и повторите изменения в нём; составной инструмент просто вызовите ещё раз — он открывает свой edit.
- Не запускайте параллельно несколько инструментов с edit для одного приложения, в том числе `release_status`, `app_overview` с `packageName` и `listing_export`: они читают данные во временном edit и тоже вытесняют открытый.
- Пока кто-то правит приложение в Play Console или CI выкладывает сборку, не работайте с edits этого приложения через агента.
- Неопубликованные изменения прежнего edit теряются: если edit вернул составной инструмент без `commit`, а потом был вытеснен, повторите вызов.

Ещё одна частая ошибка `commit_edit`: `Changes cannot be sent for review automatically. Please set the query parameter changesNotSentForReview to true.` Так Google Play сообщает, что изменения нужно отправить на проверку вручную. Опубликуйте edit с `changesNotSentForReview: true` и отправьте изменения на проверку в Play Console (Publishing overview). Обратная ошибка (`… must not be set`) значит, что параметр передавать не нужно.

Ошибка `update_edit_track` о недопустимом наборе релизов или пропавший релиз после изменения трека: `update_edit_track` заменяет список релизов целиком — передавайте все релизы, которые должны остаться ([Edits и commit](tools.md#edits-и-commit)), или пользуйтесь `release_manage` и `bundle_upload`.

## Квоты и HTTP 429

Квоты Google Play Developer API и Play Developer Reporting API задаются на проект Google Cloud сервисного аккаунта. Сервер сам повторяет запрос после `429` и квотных `403` (`rateLimitExceeded`, `RESOURCE_EXHAUSTED`) с учётом `Retry-After`: до трёх раз, пауза растёт и не больше 30 секунд. Если квота исчерпана надолго, инструмент возвращает ошибку `Rate limited: the API quota is used up for now; retry later`.

- Делайте меньше запросов: страницы побольше и только нужные поля (`jq`), составные инструменты вместо серии запросов (`release_status`, `vitals_summary`, `app_overview`).
- Текущие квоты и расход — Google Cloud console → APIs & Services → нужное API → Quotas; там же можно запросить увеличение.
- Если один проект Google Cloud используют несколько программ (CI, fastlane, другие агенты), они делят его квоту.

## Ошибки сервера Google: HTTP 5xx

Идемпотентные запросы (`GET`, `PUT`, `DELETE`) и шаги resumable-загрузки после `500`, `502`, `503` и `504` сервер повторяет сам. `POST` и `PATCH` не повторяются, чтобы не выполнить действие дважды: проверьте, выполнилось ли оно (например, списком ресурсов или `release_status`), прежде чем повторять.

## Linux: Secret Service недоступен

В Linux ключ хранится через Secret Service (D-Bus); `libdbus-1` не нужна. Ошибка

```
the system keychain is not available: no Secret Service (org.freedesktop.secrets) is available …
```

при `connect`, `auth` или `serve` означает одно из:

- в сессии не запущен провайдер Secret Service — GNOME Keyring, KeePassXC (с включённой интеграцией Secret Service), KDE Wallet и т. п.;
- нет сессионной шины D-Bus: например, при входе по SSH на сервер без графической сессии;
- связка ключей заблокирована и разблокировать её некому.

Запасного файлового хранилища нет, и хранить ключ в переменной окружения или файле нельзя — это намеренное ограничение. На машине без графической сессии можно поднять шину и разблокированное хранилище вручную (пример для Debian/Ubuntu; в Alpine — пакеты `dbus gnome-keyring libsecret`):

```bash
sudo apt-get install dbus-daemon gnome-keyring libsecret-tools
dbus-run-session -- sh
# внутри новой оболочки: введите пароль связки ключей и нажмите Ctrl-D
gnome-keyring-daemon --unlock --components=secrets
play-console-mcp auth login --key-file service-account.json
play-console-mcp auth status
```

Хранилище живёт, пока жива эта сессия D-Bus: MCP-клиент, который запускает `play-console-mcp serve`, должен работать внутри неё. Удобнее запускать агента на рабочей машине с графической сессией.

## Linux: ошибка проверки сертификата

Сертификаты API Google проверяются по корневым сертификатам системы. Если запросы падают с ошибкой TLS или сертификата, поставьте пакет `ca-certificates` (в минимальных образах — Debian/Ubuntu slim, Alpine — его нет).

## macOS: Keychain спрашивает разрешение

macOS может спросить, разрешить ли `play-console-mcp` доступ к записи `dev.filipov.play-console-mcp` в связке ключей — обычно когда ключ сохранила одна сборка бинарника, а читает другая. Нажмите «Всегда разрешать», иначе вопрос будет повторяться при каждом запуске сервера.

Бинарник из Homebrew и релизных архивов подписан Developer ID, поэтому после обновления разрешение, как правило, сохраняется. Бинарник, собранный из исходников, не подписан: после пересборки macOS может считать его новой программой и спросить снова.

Когда сервер запускает MCP-клиент, окно с вопросом появляется поверх других окон, а клиент ждёт ответа. Если клиент пишет, что сервер не запустился или не ответил, проверьте, нет ли такого окна. По SSH связка ключей входа может быть заблокирована: разблокируйте её (`security unlock-keychain`) или выполните `connect` в обычном сеансе.

## macOS: сервер не смог прочитать одобрение

В stderr сервера и в строке `Warning` команды `auth status` — «cannot read the approved access of profile … from the keychain», действует только чтение. Частые причины:

- **Связка ключей заблокирована** (например, по SSH). Разблокируйте её (`security unlock-keychain`) и перезапустите клиент.
- **Запись создала или изменила другая программа.** Окон для записей одобрений сервер не показывает, поэтому прочитать её не может. Так может быть и с записью, которую сохранила другая сборка `play-console-mcp` из исходников. Откройте `play-console-mcp ui`, проверьте права профиля на вкладке 2 (Settings), сохраните их клавишей `s` и перезапустите клиент: `ui` заменит запись своей. Права сверх чтения нужно одобрить заново. Если сборка та же, проверьте, какая программа могла изменить запись ([Безопасность](security.md#уровни-доступа)).

## Windows: Credential Manager недоступен

В Windows Credential Manager есть только в сеансе, вошедшем с паролем: в SSH-сеансе со входом по ключу, в службе или задаче планировщика без сохранённого пароля `auth`, `connect` и `serve` падают с ошибкой «A specified logon session does not exist». Выполните `connect` и запускайте MCP-клиент в обычном сеансе пользователя ([Windows](clients.md#windows)).

## Windows: SmartScreen не даёт запустить бинарник

Бинарник для Windows не подписан сертификатом подписи кода. Если SmartScreen показывает «Система Windows защитила ваш компьютер», проверьте контрольную сумму архива по `SHA256SUMS` и нажмите «Подробнее» → «Выполнить в любом случае»; чтобы предупреждение не появлялось, перед распаковкой выполните `Unblock-File` для архива ([Установка: Windows](install.md#windows)). Smart App Control в Windows 11 блокирует неподписанные программы без возможности запуска.

## Агенту не хватает инструмента

Вызов незарегистрированного инструмента по имени возвращает ошибку с причиной:

- инструмент выше уровня доступа сервера — поднимите уровень профиля в `play-console-mcp ui` (вкладка 2, Settings), затем перезапустите клиент. На macOS проверьте одобрение: `play-console-mcp auth status --profile <имя>` показывает строку `Approval`, а сервер без одобрения пишет предупреждение в stderr. Список действий уровня удаления — в [MCP-инструментах](tools.md#уровни-доступа);
- набор не включён — с динамическими наборами агент включает его сам через `enable_toolset`; без них добавьте набор в профиль в `play-console-mcp ui` и перезапустите клиент. Операцию в пределах уровня доступа можно вызвать и через `api_request`;
- операции нет среди инструментов вовсе (устаревшая или исключённая) — `api_search` найдёт её, скажет, чем её заменить, и её можно вызвать через `api_request`;
- с динамическими наборами клиент не показывает новые инструменты после `enable_toolset`: не все клиенты перечитывают список по `notifications/tools/list_changed`. Агент может вызывать те же операции через `api_request`, или выключите динамические наборы в `play-console-mcp ui`, выберите нужные наборы и перезапустите клиент.

Какие наборы и сколько инструментов включено, показывает `play-console-mcp auth status`; все наборы с числом инструментов — `play-console-mcp toolsets`; конкретный список — `play-console-mcp tools list`. В HTTP-режиме уровень и наборы задаёт [файл настроек](http.md#файл-настроек).

## Ответ слишком большой

Результат больше предела ответа (256 КиБ по умолчанию) возвращается ошибкой с подсказкой сузить запрос:

- уменьшите страницу (`pageSize`, `maxResults`) и уточните фильтры;
- у метрик vitals запрашивайте меньше измерений, метрик и дней;
- выберите нужное фильтром `jq` — лимит действует на результат фильтра;
- большие данные (отчёты, APK) сохраняйте в файл: `report_download`, `apk_download`, инструменты с `save_to`.

Предел можно увеличить в `play-console-mcp ui` на вкладке 2 (Settings), в HTTP-режиме — полем `max_response_bytes`. Если ответ изменяющего запроса не поместился, ошибка прямо говорит, что запрос выполнен и повторять его не нужно.

## Файл «is outside the allowed directories» или «already exists»

Инструменты работают с локальными файлами только в рабочем каталоге сервера, системном временном каталоге и каталогах `allow_path` профиля. Если клиент запускает сервер в домашнем каталоге или в `/`, рабочий каталог не разрешён. Добавьте нужный каталог в профиль: `play-console-mcp ui`, вкладка 2 (Settings), клавиша `a`, затем `s`. В HTTP-режиме разрешены только каталоги из `allow_path` файла настроек ([Безопасность](security.md#локальные-файлы)).

Скачивание никогда не перезаписывает существующий файл: укажите новое имя в `save_to` (или новый пустой каталог в `dir` для `listing_export`).

## Нет отзывов или старых данных

`list_reviews` отдаёт только отзывы с текстом, созданные или изменённые за последнюю неделю. Старые отзывы — в месячном отчёте: `report_download` с `kind: "reviews"`. Статистика установок и доходов в Developer API тоже отсутствует — она только в отчётах бакета ([Ограничения Google Play API](tools.md#ограничения-google-play-api)).

## Vitals: «not enough data»

Метрики Android vitals считаются по пользователям, которые согласились отправлять диагностику; у новых и небольших приложений данных бывает недостаточно, и `vitals_summary` возвращает `available: false` с пояснением. Последний день Google обрабатывает с задержкой: сводка берёт только полные дни.

## Клиент не видит сервер или его инструменты

- Перезапустите клиент после `connect` или правки конфигурации.
- Укажите в конфигурации клиента абсолютный путь к бинарнику (`command -v play-console-mcp`).
- Запустите команду из конфигурации вручную, например `play-console-mcp serve --profile default`. Ошибки запуска (нет ключа, недоступно хранилище, неверные настройки профиля) печатаются в stderr, в stdout при этом ничего нет. Если ошибок нет, сервер ждёт сообщений MCP на stdin — остановите его `Ctrl-C`.
- Для подробных логов задайте в `play-console-mcp ui` уровень логов `debug` и перезапустите клиент. Логи пишутся только в stderr, ключ и access token в них не попадают.
- Имя сервера длиннее 17 символов `connect` не принимает; при ручной регистрации клиент может укоротить или отклонить часть инструментов ([Имя сервера](clients.md#имя-сервера)).

## Запрос отклонён: HTTP 400, 409, 412, 422

Google Play отклонил аргументы или тело запроса. Ошибка содержит статус и сообщение Google и, если есть, поле, которое не прошло проверку. Сверьте аргументы со схемой инструмента (`api_search` с `tool_name`). Тело передаётся в `body` JSON-объектом, 64-битные числа (ID, version code, суммы в микроединицах) — строками. Если запрос шёл в edit, проверьте, что edit ещё открыт ([Конфликт edit](#конфликт-edit-и-один-активный-edit)).
