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
| Firebase App Distribution API | Только для набора `firebase-distribution`; включается в проекте Firebase ([Firebase App Distribution](#firebase-app-distribution)). | [firebaseappdistribution.googleapis.com](https://console.cloud.google.com/apis/library/firebaseappdistribution.googleapis.com) |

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

- **Обойтись без ключа**: [вход через gcloud impersonation](#вход-без-ключа-gcloud-impersonation) — сервисный аккаунт тот же, но токены для него выдаёт Google Cloud CLI, в которую вы вошли своим аккаунтом. Политика запрета ключей на это не влияет.

## Вход без ключа: gcloud impersonation

Сервер может получать токены сервисного аккаунта без JSON-ключа: вы входите в Google Cloud CLI своим аккаунтом Google, а gcloud выпускает короткий токен от имени сервисного аккаунта (impersonation). Файла ключа нет ни на диске, ни в системном хранилище; права в Google Play по-прежнему определяет приглашение сервисного аккаунта в Play Console.

Что нужно один раз:

1. [Проект и API](#проект-google-cloud-и-api), [сервисный аккаунт](#сервисный-аккаунт-и-json-ключ) без ключа (шаг с JSON-ключом пропустите) и [приглашение в Play Console](#приглашение-в-play-console) — как обычно.
2. Включить в проекте сервисного аккаунта IAM Service Account Credentials API ([iamcredentials.googleapis.com](https://console.cloud.google.com/apis/library/iamcredentials.googleapis.com)): через него gcloud получает токены.
3. Выдать вашему аккаунту Google роль Service Account Token Creator (`roles/iam.serviceAccountTokenCreator`) на этом сервисном аккаунте: IAM & Admin → Service accounts → аккаунт → Principals with access → Grant access, или командой

   ```bash
   gcloud iam service-accounts add-iam-policy-binding publisher@my-project.iam.gserviceaccount.com \
       --member=user:you@example.com --role=roles/iam.serviceAccountTokenCreator
   ```

   Роль на проекте целиком тоже работает, но даёт право выпускать токены всех сервисных аккаунтов проекта. Роль начинает действовать через несколько минут.
4. Установить [Google Cloud CLI](https://cloud.google.com/sdk/docs/install) и войти: `gcloud auth login`.

Затем создайте профиль (или сразу подключите сервер к клиенту):

```bash
play-console-mcp auth login --impersonate publisher@my-project.iam.gserviceaccount.com
play-console-mcp connect claude-code --impersonate publisher@my-project.iam.gserviceaccount.com
```

- Команда находит gcloud в `PATH` (или берёт `--gcloud <путь>`), получает через него токен и выполняет `GET /v1beta1/apps:search`; без проверки — `--no-verify`. Если проверка не прошла, ничего не сохраняется.
- В `profiles.toml` записываются `type = "gcloud"`, адрес сервисного аккаунта (`client_email`), проект и абсолютный путь к gcloud: MCP-клиент может запустить сервер с другим `PATH`. В системное хранилище ничего не пишется; ключ, сохранённый в этом профиле раньше, удаляется.
- Сервер запускает `gcloud auth print-access-token --impersonate-service-account=<адрес> --scopes=<области> --format=json` при первом запросе к API и затем, когда токен подходит к концу (токен живёт около часа, gcloud кэширует его сам). gcloud запускается без оболочки, без ввода и с таймаутом 60 секунд; файлы gcloud (`~/.config/gcloud`) сервер не читает.
- Сервер работает, пока действует ваш вход в gcloud. Если организация требует периодически входить заново, сервер вернёт ошибку с подсказкой `gcloud auth login`.
- `key exec` для такого профиля недоступен: ключа нет. Программы, которым нужен доступ, запускайте с той же impersonation (`gcloud --impersonate-service-account=…`).

Частые ошибки — в [Решении проблем](troubleshooting.md#gcloud-impersonation).

## Вход под своим Google-аккаунтом: свой OAuth-клиент

Без сервисного аккаунта сервер может работать от имени вашего собственного аккаунта Google — того, которым вы входите в Play Console. Права в Google Play тогда — ваши права пользователя кабинета. Для этого нужен свой OAuth-клиент в вашем проекте Google Cloud: у `play-console-mcp` нет общего клиента, и ваши токены не проходят ни через чьи серверы.

Что нужно один раз:

1. [Проект Google Cloud и два API](#проект-google-cloud-и-api) — как для сервисного аккаунта. API включаются в проекте OAuth-клиента.
2. Экран согласия: Google Cloud console → Google Auth Platform (APIs & Services → [OAuth consent screen](https://console.cloud.google.com/auth/overview)) → Get started. Тип аудитории — External (или Internal, если проект в организации Google Workspace и все пользователи из неё). Название приложения и адрес поддержки — любые свои.
3. Пока приложение в режиме Testing, добавьте свой аккаунт в тестовые пользователи (Audience → Test users → Add users). Без этого Google ответит `access_denied`. При входе Google покажет предупреждение, что приложение не проверено: это ваше же приложение, нажмите Continue.
4. OAuth-клиент: Google Auth Platform → Clients (APIs & Services → [Credentials](https://console.cloud.google.com/apis/credentials)) → Create client → тип **Desktop app** → Create → Download JSON. Получится файл `client_secret_….json` с объектом `installed`. Клиент типа Web application не подходит.

Затем войдите:

```bash
play-console-mcp auth login --profile me --oauth-client ~/Downloads/client_secret_1234.json
play-console-mcp connect claude-code --profile me
```

- Команда открывает страницу согласия Google в браузере (authorization code flow с PKCE). Google возвращает браузер на адрес `http://127.0.0.1:<порт>/`, который команда слушает на этой машине, и вход завершается сам. Разрешите все запрошенные доступы: если снять хотя бы одну галочку, ничего не сохраняется.
- По SSH, без графической сессии и с `--no-browser` ссылка только печатается. Откройте её в браузере на любом устройстве; если это другая машина, страница `127.0.0.1` после входа не откроется — скопируйте её адрес из адресной строки и вставьте в терминал.
- Без `--no-verify` команда получает access token и выполняет `GET /v1beta1/apps:search`; если проверка не прошла, ничего не сохраняется.
- В системное хранилище записываются OAuth-клиент (client id и client secret), refresh token и выданные области; в `profiles.toml` — только `type = "oauth"` и проект клиента. Файл `client_secret_….json` после входа не нужен.
- `connect` повторно использует такой профиль, если вход работает; создаётся он только командой `auth login --oauth-client`. `--silent` с `--oauth-client` не работает: нужен терминал и браузер.
- `key exec` для такого профиля недоступен: ключа нет.

Области входа — те же, что у сервисного аккаунта: `androidpublisher`, `playdeveloperreporting`, `games` и `devstorage.read_only`. Они фиксируются при входе: refresh token выдаёт токены только на разрешённые области. Если тот же вход нужен для других API Google, запросите их сразу флагом `--oauth-scope` (повторяемый), например `--oauth-scope https://www.googleapis.com/auth/cloud-platform`. Если позже понадобится новая область, войдите заново с нужными `--oauth-scope`: запрос токена с областью, которой нет среди разрешённых, завершается ошибкой с этой подсказкой.

Срок действия входа:

- Пока экран согласия в режиме **Testing**, Google выдаёт refresh token на **7 дней**: через неделю сервер вернёт ошибку `invalid_grant` с подсказкой, и нужно снова выполнить `auth login --oauth-client`. Чтобы вход не истекал, переведите приложение в режим In production (Audience → Publish app). Для личного использования проверка приложения Google не обязательна, но предупреждение о непроверенном приложении останется.
- Вход перестаёт работать и после смены пароля аккаунта (для некоторых областей), удаления клиента или сброса его секрета, а также если вы сняли доступ на странице [Сторонние приложения и сервисы](https://myaccount.google.com/connections).

Выход: `auth logout --profile me` удаляет вход из хранилища, но доступ клиента к аккаунту остаётся в Google, пока вы его не снимете. `auth logout --profile me --forget` ещё и отзывает вход в Google и удаляет профиль. Отзыв снимает доступ клиента к аккаунту целиком: другим профилям с тем же клиентом и аккаунтом нужно будет войти заново.

Частые ошибки — в [Решении проблем](troubleshooting.md#вход-через-oauth-клиент).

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

Права в Play Console ограничивают, что сервер может сделать, независимо от его уровня доступа: Google Play отклонит запрос с `403`, если прав не хватает. Уровень доступа профиля (`allow_write`, `allow_destructive`) решает, какие инструменты сервер покажет агенту, а права сервисного аккаунта — что из этого разрешит Google ([Безопасность](security.md#уровни-доступа)). Выдавайте только то, что нужно агенту: утёкший ключ с правами администратора можно использовать в обход сервера.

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
| Firebase App Distribution | `firebase-distribution`, `firebase_release_upload` | не в Play Console: роль Firebase App Distribution Admin в проекте Firebase ([Firebase App Distribution](#firebase-app-distribution)) |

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

## Firebase App Distribution

Набор `firebase-distribution` работает с [Firebase App Distribution](https://firebase.google.com/docs/app-distribution): тестовые сборки для тестировщиков мимо Google Play. Это проект Firebase, а не кабинет Play Console, поэтому права выдаются отдельно:

1. В проекте Google Cloud, к которому привязан проект Firebase, включите [Firebase App Distribution API](https://console.cloud.google.com/apis/library/firebaseappdistribution.googleapis.com). Если сервисный аккаунт создан в другом проекте, API нужен и там.
2. Выдайте сервисному аккаунту роль **Firebase App Distribution Admin** (`roles/firebaseappdistro.admin`) в проекте Firebase: Google Cloud console → IAM & Admin → IAM → Grant access, адрес сервисного аккаунта (`client_email` из ключа). Приглашать его в Play Console для этого не нужно.
3. Для загрузки `.aab` приложение Firebase должно быть связано с приложением в Google Play (консоль Firebase → Project settings → Integrations → Google Play); APK загружаются без связи.

Токены. API Firebase принимает только область `https://www.googleapis.com/auth/cloud-platform`, а сервер намеренно не просит её для API Google Play: токены Google Play остаются узкими. Для Firebase сервер выпускает отдельный токен с `cloud-platform`, только когда агент вызывает инструмент Firebase; запуск сервера в сеть не ходит.

- Ключ сервисного аккаунта и `auth login --impersonate` — ничего настраивать не нужно: токен с `cloud-platform` выпускается из того же ключа или той же gcloud. Права всё равно ограничены ролями сервисного аккаунта.
- Свой OAuth-клиент (`auth login --oauth-client`) — область фиксируется при входе. Чтобы работали инструменты Firebase, войдите с `--oauth-scope https://www.googleapis.com/auth/cloud-platform`; без неё инструменты Firebase возвращают ошибку с этой подсказкой, а остальные работают как обычно. `cloud-platform` даёт токенам этого входа доступ ко всем API Google Cloud, которые разрешены вашему аккаунту, поэтому добавляйте её, только если нужен Firebase.
- HTTP-режим с `google_token = "client"` ([HTTP-режим](http.md)) — сервер использует токен клиента для всех API, в том числе Firebase: для инструментов Firebase клиент должен прислать токен с `cloud-platform`, иначе Google ответит `403`.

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

- Только в системном хранилище: Keychain в macOS, Secret Service в Linux (GNOME Keyring, KDE Wallet, KeePassXC), Credential Manager в Windows. Сервис записи — `dev.filipov.play-console-mcp`, учётная запись — имя профиля (в Windows ключ занимает несколько записей, см. [Безопасность](security.md#ключ-сервисного-аккаунта-и-access-token)).
- Ключ не читается из переменных окружения (`GOOGLE_APPLICATION_CREDENTIALS` и других), `.env`, файлов `gcloud` и аргументов командной строки и не пишется в конфигурацию MCP-клиента. Файлового хранилища нет.
- В `~/.config/play-console-mcp/profiles.toml` — только несекретные настройки: способ входа, адрес сервисного аккаунта и проект (для `auth status`), путь к gcloud (для профиля gcloud), пакеты и бакет отчётов по умолчанию, клиент и [настройки сервера](cli.md#настройки).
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
