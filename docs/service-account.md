# Сервисный аккаунт и права в Play Console

Сервер работает с Google Play от имени сервисного аккаунта Google Cloud — технической учётной записи с JSON-ключом. По ключу сервер сам получает короткоживущий access token (JWT RS256 → `https://oauth2.googleapis.com/token`, не дольше часа) и подписывает им запросы. Своего ключа или OAuth-приложения у `play-console-mcp` нет: сервисный аккаунт создаёте вы в своём проекте Google Cloud и приглашаете в свой кабинет Play Console.

Что нужно сделать один раз:

1. [Проект Google Cloud и API](#проект-google-cloud-и-api): включить Google Play Android Developer API и Play Developer Reporting API.
2. [Сервисный аккаунт и JSON-ключ](#сервисный-аккаунт-и-json-ключ).
3. [Приглашение в Play Console](#приглашение-в-play-console) с [правами под задачи](#права-по-задачам).
4. [Сохранить ключ](#сохранение-ключа) в системное хранилище (`connect` или `auth login`).

`play-console-mcp auth login` и `play-console-mcp connect` без `--key-file` проводят по этим шагам сами: на каждом шаге открывают нужную страницу в браузере, находят скачанный ключ в папке загрузок, печатают адрес сервисного аккаунта для приглашения в Play Console и проверяют ключ, предлагая повторить проверку, пока права не применятся ([Пошаговая настройка](cli.md#пошаговая-настройка)).

Со стороны Google это описано в [Getting started](https://developers.google.com/android-publisher/getting_started) Google Play Developer API.

## Проект Google Cloud и API

1. Откройте [Google Cloud console](https://console.cloud.google.com/) и выберите проект или создайте новый (например, отдельный проект для публикации). Платёжный аккаунт для этих API не нужен.
2. Включите в проекте API (APIs & Services → Library → Enable):

| API | Зачем | Ссылка |
| --- | --- | --- |
| Google Play Android Developer API | Всё основное: edits, треки и релизы, страница в магазине, отзывы, товары, подписки, покупки, пользователи. | [androidpublisher.googleapis.com](https://console.cloud.google.com/apis/library/androidpublisher.googleapis.com) |
| Google Play Developer Reporting API | Android vitals, список доступных приложений (`search_apps`), проверка ключа в `auth login` и `connect`. | [playdeveloperreporting.googleapis.com](https://console.cloud.google.com/apis/library/playdeveloperreporting.googleapis.com) |
| Google Play Games Services Publishing API, Google Play Games Services Management API | Только для набора `games`. | [gamesconfiguration.googleapis.com](https://console.cloud.google.com/apis/library/gamesconfiguration.googleapis.com), [gamesmanagement.googleapis.com](https://console.cloud.google.com/apis/library/gamesmanagement.googleapis.com) |
| Google Play Custom App Publishing API | Только для приватных приложений Managed Google Play (`create_account_custom_app`). | [playcustomapp.googleapis.com](https://console.cloud.google.com/apis/library/playcustomapp.googleapis.com) |

Отчёты из облачного хранилища Play Console (`report_download`) читаются через Cloud Storage JSON API: в новых проектах он обычно уже включён.

Проверка ключа (`auth login`, `auth status --check`, `connect`) обращается к Play Developer Reporting API, поэтому без него ключ не пройдёт проверку. Включение API начинает действовать через несколько минут.

## Сервисный аккаунт и JSON-ключ

1. Откройте IAM & Admin → [Service accounts](https://console.cloud.google.com/iam-admin/serviceaccounts) в том же проекте и нажмите Create service account.
2. Задайте имя (например, `play-console-agent`). Роли Google Cloud сервисному аккаунту **не нужны**: права в Google Play выдаются в Play Console. Шаг с ролями пропустите.
3. Откройте созданный аккаунт → Keys → Add key → Create new key → JSON. Браузер скачает файл вида `<проект>-<id>.json`.
4. **Google Cloud отдаёт ключ только при создании и не хранит копию.** Если файл потерян — создайте новый ключ и удалите старый.

Запишите адрес сервисного аккаунта (`…@<проект>.iam.gserviceaccount.com`): он нужен для приглашения в Play Console. Он же — поле `client_email` в файле ключа.

Один сервисный аккаунт — один профиль сервера. Для разных агентов, машин или уровней доверия удобнее разные сервисные аккаунты: каждый можно отключить, не трогая остальных.

### Если организация запрещает ключи

В организациях Google Cloud создание ключей сервисных аккаунтов часто запрещено политикой `iam.disableServiceAccountKeyCreation` (или управляемой `iam.managed.disableServiceAccountKeyCreation`); в организациях, созданных с 2024 года, она включена по умолчанию. Тогда кнопка Create new key выдаёт ошибку о политике организации.

Что можно сделать:

- **Попросить администратора организации** снять ограничение для одного проекта: Organization policies → политика `Disable service account key creation` → для этого проекта Override parent's policy → Not enforced. Тогда ключи разрешены только в отдельном проекте для публикации, а не во всей организации. Для этого нужна роль Organization Policy Administrator.
- **Создать проект вне организации** (No organization), если правила компании это допускают.
- Политика `iam.serviceAccountKeyExpiryHours` ограничивает срок жизни ключей: тогда ключ придётся периодически пересоздавать и сохранять заново (`auth login`).

Вход без JSON-ключа (через `gcloud` с имперсонацией сервисного аккаунта или Workload Identity) в этой версии не поддерживается: серверу нужен JSON-ключ в системном хранилище.

## Приглашение в Play Console

1. Откройте Play Console → [Users and permissions](https://play.google.com/console/users-and-permissions) → Invite new users. Нужна учётная запись владельца кабинета или пользователя с правом управлять пользователями.
2. В Email address введите адрес сервисного аккаунта.
3. Выдайте права:
   - на вкладке App permissions → Add app — права на конкретные приложения (предпочтительно: доступ только к нужным приложениям);
   - на вкладке Account permissions — права на все приложения кабинета и права уровня аккаунта (финансовые отчёты, пользователи).
4. Нажмите Invite user. Сервисному аккаунту подтверждать приглашение не нужно.

Новые права иногда начинают действовать не сразу (бывает до суток). Если сразу после приглашения API отвечает `403`, повторите позже.

Отдельную привязку проекта Google Cloud в Play Console (раздел API access) делать не нужно: достаточно включить API в проекте и пригласить сервисный аккаунт.

## Права по задачам

Права в Play Console ограничивают, что сервер может сделать, независимо от его уровня доступа: Google Play отклонит запрос с `403`, если прав не хватает. Флаги `--allow-write` и `--allow-destructive` решают, какие инструменты сервер покажет агенту, а права сервисного аккаунта — что из этого разрешит Google ([Безопасность](security.md#уровни-доступа)). Выдавайте только то, что нужно агенту: утёкший ключ с правами администратора можно использовать в обход сервера.

Ориентиры ниже — по названиям прав в Play Console (английский интерфейс). Состав прав меняет Google; сверяйтесь со справкой Play Console.

| Что нужно агенту | Наборы и инструменты | Права в Play Console |
| --- | --- | --- |
| Читать приложения, треки, отзывы, vitals; сводки | `apps`, `releases` (чтение), `reviews` (чтение), `vitals`, `app_overview`, `release_status`, `vitals_summary` | View app information (read-only) |
| Релизы на тестовых треках, тестировщики | `releases`, `bundle_upload`, `release_manage` на internal, alpha, beta, закрытых треках | Release apps to testing tracks; Manage testing tracks and edit tester lists |
| Релизы в production, поэтапная раскатка, Play App Signing | `releases`, `bundle_upload`, `release_manage` с `track: production`, восстановление приложений, ключ подписи | Release to production, exclude devices, and use Play App Signing |
| Страница в магазине, изображения, «Что нового» | `listing`, `listing_export`, `listing_apply`, `image_sync` | Manage store presence |
| Ответы на отзывы | `reply_review`, промпт `triage_reviews` | Reply to reviews |
| Товары, подписки, базовые планы, предложения, цены | `products`, `subscriptions`, промпт `subscription_setup` | Manage store presence |
| Проверка покупок и подписок, аннулированные покупки | `purchases` (чтение) | View financial data, orders, and cancellation survey responses |
| Возвраты, отмена и отзыв подписок | `purchases` (удаление) | Manage orders and subscriptions |
| Внутренний доступ к сборкам, сгенерированные APK | `distribution`, `internal_share`, `apk_download` | Release apps to testing tracks (для `internal_share` — ещё и включённый internal app sharing в Play Console) |
| Отчёты статистики и отзывов из бакета | `report_download` с `installs`, `ratings`, `crashes`, `store_performance`, `reviews` и т. п. | на уровне аккаунта: View app information and download bulk reports (read-only) |
| Финансовые отчёты из бакета | `report_download` с `earnings`, `sales`, `subscriptions` и т. п. | на уровне аккаунта: View financial data, orders, and cancellation survey responses |
| Пользователи кабинета и их права | `users` | на уровне аккаунта: Admin (all permissions) |
| Play Games Services | `games` | права на приложение-игру (обычно Manage store presence или Admin для игры) |

Отчёты из облачного хранилища (`report_download`) доступны только с правами уровня аккаунта: права на отдельные приложения к бакету отчётов доступа не дают.

## Бакет отчётов

Месячные отчёты Play Console (доходы, оценка продаж, установки, оценки, сбои, отзывы старше недели, статистика подписок) лежат в бакете Cloud Storage кабинета с именем вида `pubsite_prod_rev_01234567890123456789` (у старых кабинетов бывает `pubsite_prod_<число>`). Через Google Play Developer API их не получить: их читает составной инструмент [`report_download`](tools.md#report_download).

Как узнать имя бакета: Play Console → Download reports → раздел (Reviews, Statistics или Financial) → Copy Cloud Storage URI. Скопируется адрес вида `gs://pubsite_prod_rev_01234567890123456789/stats/installs/`; имя бакета — часть между `gs://` и первой `/`.

Сохраните бакет в профиль вместе с ключом:

```bash
play-console-mcp auth login --key-file ~/Downloads/service-account.json \
    --reports-bucket pubsite_prod_rev_01234567890123456789
```

`auth login` всегда принимает ключ заново (из файла, stdin или ответа в терминале). Если исходного файла ключа уже нет, бакет можно дописать в профиль вручную: строка `reports_bucket = "pubsite_prod_rev_…"` в разделе `[profiles.<профиль>]` файла `~/.config/play-console-mcp/profiles.toml`. Если в профиле бакета нет, агент может передать его аргументом `bucket`; если есть — разрешён только бакет профиля.

## Сохранение ключа

```bash
play-console-mcp auth login --key-file ~/Downloads/service-account.json
```

- Файл проверяется до сохранения: `type: service_account`, есть `client_email` и приватный ключ RSA, `token_uri` — на `oauth2.googleapis.com`, размер не больше 16 КиБ.
- Затем сервер получает access token и выполняет `GET /v1beta1/apps:search` к Play Developer Reporting API (без проверки — `--no-verify`). Если проверка не прошла, ничего не сохраняется; ошибка подсказывает, что не так: не включено API или сервисный аккаунт не приглашён в Play Console.
- После сохранения в терминале команда предлагает удалить исходный файл (по умолчанию — нет). Серверу файл больше не нужен, но перед удалением сохраните резервную копию, например в менеджере паролей.
- Ключ можно передать через stdin, не оставляя файла на диске, например из менеджера паролей: `pass show gplay/service-account.json | play-console-mcp auth login --key-stdin`.
- Без `--key-file` и `--key-stdin` в терминале команда проводит по шагам получения ключа. В скриптах и CI добавьте `--silent`: без вопросов, браузера и вывода, кроме ошибок.
- `--package com.example.app` (повторяемый или через запятую) сохраняет имена пакетов по умолчанию: сервер называет их агенту в инструкциях. `--reports-bucket` — [бакет отчётов](#бакет-отчётов).

`connect` принимает ключ так же (`--key-file`, `--no-verify`, `--silent`), поэтому отдельный `auth login` перед ним не нужен. Все флаги — в [справочнике CLI](cli.md#auth-login).

## Где хранится ключ

- Только в системном хранилище: Keychain в macOS, Secret Service в Linux (GNOME Keyring, KDE Wallet, KeePassXC). Сервис записи — `dev.filipov.play-console-mcp`, учётная запись — имя профиля.
- Ключ не читается из переменных окружения (`GOOGLE_APPLICATION_CREDENTIALS` и других), `.env`, файлов `gcloud` и аргументов командной строки и не пишется в конфигурацию MCP-клиента. Файлового хранилища нет.
- В `~/.config/play-console-mcp/profiles.toml` — только несекретные настройки: адрес сервисного аккаунта и проект (для `auth status`), пакеты и бакет отчётов по умолчанию, клиент и уровень доступа.
- Ни одна команда не печатает ключ и access token. Если ключ нужен другой программе (fastlane `supply`, `gcloud`, Terraform), используйте [`key exec`](cli.md#key-exec): он отдаёт ключ дочерней команде временным файлом и удаляет его после завершения.

Подробнее — в [Безопасности](security.md#ключ-сервисного-аккаунта-и-access-token).

## Профили и несколько кабинетов

Один профиль — один сервисный аккаунт и обычно один кабинет разработчика. Для нескольких кабинетов или разных прав заведите несколько профилей:

```bash
play-console-mcp connect claude-code                    # профиль default → сервер play-console
play-console-mcp connect claude-code --profile client   # профиль client → сервер gplay-client
```

Каждый профиль подключается к клиенту отдельным сервером: `play-console` для профиля `default`, `gplay-<профиль>` для остальных. Агент видит, с каким профилем работает каждый сервер: инструкции сервера называют его. Имя сервера не длиннее 17 символов, поэтому имя профиля — не длиннее 11 ([Имя сервера](clients.md#имя-сервера)).

Имя профиля задаётся `--profile`, иначе переменной окружения `PLAY_CONSOLE_MCP_PROFILE`, иначе это `default`.

## Отзыв ключа

Если ключ потерян, мог утечь или больше не нужен:

1. Удалите ключ в Google Cloud: IAM & Admin → Service accounts → аккаунт → Keys → удалить ключ. Удалённый ключ перестаёт работать сразу. Чтобы отключить все ключи разом, отключите сам сервисный аккаунт (Disable).
2. Если сервисный аккаунт больше не нужен, уберите его доступ в Play Console: Users and permissions → пользователь → Remove access.
3. Удалите ключ из профиля и, если нужно, сохраните новый:

```bash
play-console-mcp auth logout --profile <профиль>
play-console-mcp auth login --profile <профиль> --key-file ~/Downloads/new-key.json
```

`auth logout` удаляет ключ только из системного хранилища этого компьютера: в Google Cloud ключ остаётся действующим, пока вы его не удалите.
