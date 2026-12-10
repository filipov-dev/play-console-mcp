# MCP-инструменты

Каждая операция API Google Play из встроенных снимков discovery-документов Google — отдельный MCP-инструмент: Google Play Developer API (`androidpublisher` v3), Play Developer Reporting API (`playdeveloperreporting` v1beta1), Play Games Services Configuration и Management, Play Custom App Publishing, Firebase App Distribution (`firebaseappdistribution` v1), Android Developer Console (`androiddeveloperconsole` v1, ручной снимок — Google не отдаёт discovery-документ без ключа). Поверх операций есть двенадцать [составных инструментов](#составные-инструменты), которые выполняют многошаговые сценарии за один вызов, и восемь [промптов](#промпты). Всегда доступны `api_search` и `api_request`.

Какие инструменты видит агент, задают уровень доступа и наборы из [настроек профиля](cli.md#настройки) (в HTTP-режиме — из [файла настроек](http.md)). С уровнем чтения и четырьмя наборами по умолчанию — это 45 инструментов (включая `api_search` и `api_request`); с уровнем записи — 64, с уровнем удаления — 72. Со всеми наборами: 104, 159 и 237. С динамическими наборами (они включены у нового профиля) при запуске их пять. Посмотреть список для своего профиля: `play-console-mcp tools list`, а только число — `play-console-mcp auth status`.

## Уровни доступа

По умолчанию сервер работает только на чтение. Инструменты выше разрешённого уровня не регистрируются: агент их не видит, а вызов по имени возвращает ошибку с подсказкой, какой доступ нужен инструменту. Уровень — настройка профиля: его меняет пользователь в `play-console-mcp ui`, на macOS — с одобрением через Touch ID или пароль ([Безопасность](security.md#уровни-доступа)).

| Уровень | В профиле | Инструменты |
| --- | --- | --- |
| read-only | по умолчанию | только чтение |
| write | `allow_write = true` | плюс создание и изменение (`POST`, `PUT`, `PATCH`), в том числе всё внутри открытого edit |
| destructive | `allow_destructive = true` (включает запись) | плюс удаление (`DELETE`) и действия с последствиями для пользователей Google Play и денег |

Уровень операции по умолчанию — по методу: `GET` — чтение, `DELETE` — удаление, остальное — запись. Исключения заданы в файле-дополнении спецификации, а причина попадает в описание инструмента («Destructive: …»), поэтому агент видит её.

Уровень удаления, кроме `DELETE`, получают действия, последствия которых сразу видят пользователи, которые затрагивают деньги или которые нельзя отменить:

| Действие | Примеры инструментов |
| --- | --- |
| Публикация edit: все изменения (релизы, раскатка, страница в магазине) выходят в Google Play | `commit_edit`; `commit: true` у составных инструментов с edit |
| Публичный ответ на отзыв | `reply_review` |
| Состояние покупок: подтверждение и потребление | `acknowledge_product_purchase`, `consume_product_purchase`, `acknowledge_subscription_purchase` |
| Отмена, перенос и отзыв подписок пользователей | `cancel_subscription_purchase_v2`, `defer_subscription_purchase_v2`, `revoke_subscription_purchase_v2` |
| Деньги: возвраты и внешние транзакции | `refund_order`, `review_order_refund`, `create_external_transaction`, `refund_external_transaction` |
| Что можно купить и сколько платят подписчики: активация и деактивация, миграция цен | `activate_base_plan`, `deactivate_base_plan`, `migrate_base_plan_prices`, `activate_subscription_offer`, `activate_one_time_offer` |
| Изменение существующих товаров и предложений, в том числе цен | `patch_subscription`, `patch_subscription_offer`, `patch_in_app_product`, `patch_one_time_product`, `batch_update_*` |
| Удаление товаров пакетом | `batch_delete_in_app_products`, `batch_delete_one_time_products` |
| Пользователи кабинета и их права | `create_user`, `patch_user`, `create_grant`, `patch_grant` |
| Восстановление приложений у пользователей | `deploy_app_recovery`, `cancel_app_recovery` |
| Ключ подписи приложения (необратимо) | `enroll_app_signing`, `rotate_app_signing_key` |
| Декларация безопасности данных | `update_data_safety` |
| Новое приватное приложение Managed Google Play (удалить его нельзя) | `create_account_custom_app` |
| Отправка приложения стороннего магазина на проверку и его статус | `update_hosted_app`, `update_hosted_app_publish_status` |
| Сброс прогресса всех игроков (только черновые элементы) | `reset_draft_achievements`, `reset_all_draft_events`, `reset_draft_leaderboard_scores` и др. |
| Firebase App Distribution: письма тестировщикам о релизе и приглашения новым | `distribute_firebase_release`; `testers` и `groups` у `firebase_release_upload` |
| Firebase App Distribution: удаление тестировщиков из проекта и релизов вместе со сборками | `remove_firebase_testers`, `batch_delete_firebase_releases` |
| Android Developer Console: регистрация package name или ключа подписи, доказательство владения ключом и обоснование (заявки уходят на проверку Google, удалить регистрацию через API нельзя) | `create_android_package`, `create_android_package_key`, `verify_android_package_key_ownership`, `justify_android_package_key_registration` |

Исключения в обратную сторону:

- удаление внутри открытого edit (`delete_edit`, `delete_edit_listing`, `delete_all_edit_listings`, `delete_edit_image`, `delete_all_edit_images`) — уровень записи: оно вступает в силу только при публикации edit;
- `unhide_player` — уровень записи: игрока можно снова скрыть;
- `POST`-методы, которые ничего не меняют, — уровень чтения: `validate_edit`, `convert_region_prices`, `batch_get_*` предложений, запросы метрик vitals (`query_crash_rate` и др.).

У каждого инструмента есть аннотации MCP `readOnlyHint` и `destructiveHint`, соответствующие его уровню. Уровень доступа сервера не расширяет права сервисного аккаунта: Google Play всё равно проверяет права в Play Console ([Права по задачам](service-account.md#права-по-задачам)).

## Наборы инструментов

Набор — раздел API (группа ресурсов discovery). Наборы выбираются в `play-console-mcp ui` (вкладка 2, Settings). Если ничего не выбрано и динамические наборы выключены, включены `apps`, `releases`, `reviews` и `vitals`. Неизвестный набор — ошибка запуска со списком допустимых.

| Набор | Чтение | Запись | Удаление | По умолчанию | Что внутри |
| --- | ---: | ---: | ---: | --- | --- |
| `apps` | 3 | 0 | 4 | да | Приложения, доступные сервисному аккаунту (`search_apps`), варианты фильтров релизов, декларация безопасности данных, Play App Signing с ключом в Cloud KMS, приватные приложения Managed Google Play; `app_overview`. |
| `releases` | 14 | 19 | 3 | да | Релизы через edits: открыть, проверить и опубликовать edit, треки и их релизы, загрузка AAB, APK, файлов деобфускации и expansion-файлов, доступность по странам, тестировщики, конфигурации уровней устройств, восстановление приложений; `release_status`, `release_manage`, `bundle_upload`. |
| `listing` | 5 | 11 | 0 | | Страница в магазине внутри edit: локализованные тексты (название, краткое и полное описание, видео), скриншоты и графика, сведения о приложении (язык по умолчанию, контакты); `listing_export`, `listing_apply`, `image_sync`. |
| `reviews` | 2 | 0 | 1 | да | Отзывы пользователей за последнюю неделю, публичный ответ на отзыв. |
| `vitals` | 24 | 0 | 0 | да | Android vitals (Play Developer Reporting API): сбои, ANR, медленный запуск и отрисовка, пробуждения, wake lock, LMK, память, число ошибок, кластеры и отчёты об ошибках, аномалии; `vitals_summary`. |
| `products` | 9 | 1 | 17 | | Разовые товары: товары, варианты покупки и предложения, старые встроенные товары (in-app products), пересчёт цен по регионам. |
| `subscriptions` | 6 | 2 | 15 | | Подписки: товары-подписки, базовые планы (активация, миграция цен), предложения. |
| `purchases` | 7 | 0 | 10 | | Покупки и заказы: проверка, подтверждение и потребление покупок, покупки подписок (отмена, перенос, отзыв), аннулированные покупки, заказы и возвраты, внешние транзакции. |
| `users` | 1 | 0 | 6 | | Пользователи кабинета разработчика и их права, в том числе по приложениям. |
| `distribution` | 6 | 4 | 0 | | Внутренний доступ к сборкам (internal app sharing), APK, собранные Google Play из AAB, системные APK; `internal_share`, `apk_download`. |
| `reports` | 1 | 0 | 0 | | Отчёты из бакета Cloud Storage кабинета: доходы, продажи, статистика и другие месячные отчёты; `report_download`. |
| `games` | 5 | 6 | 11 | | Play Games Services: конфигурации достижений и таблиц лидеров, сброс черновых достижений, событий и результатов, скрытые игроки. |
| `app-stores` | 2 | 4 | 2 | | Зарегистрированные сторонние магазины приложений: размещённые приложения, их APK, изображения и декларации, статус публикации, последние просмотры и обновления в каталоге. |
| `firebase-distribution` | 10 | 8 | 5 | | Firebase App Distribution — тестовые сборки мимо Google Play, в проекте Firebase: релизы, заметки к ним и рассылка тестировщикам и группам, тестировщики, группы, операции загрузки, отзывы тестировщиков, состояние связи AAB с Google Play; `firebase_release_upload`. |
| `dev-verification` | 7 | 0 | 4 | | Проверка разработчика Android для приложений вне Play (Android Developer Console): кабинеты и состояние проверки, регистрация package names и ключей подписи, проверка владения ключом подписанным snippet-APK, обоснование регистрации, статус регистрации. Только вход через OAuth-клиент: токены сервисного аккаунта Google отклоняет. |
| **итого** | **102** | **55** | **78** | | |

Числа включают составные инструменты и инструменты загрузки и скачивания файлов и соответствуют выводу `play-console-mcp toolsets` для этой версии; при обновлении снимков они меняются. `api_search` и `api_request` не входят ни в один набор.

### Динамические наборы

Клиенты, которые не откладывают загрузку инструментов, кладут описания всех зарегистрированных инструментов в контекст модели сразу. С динамическими наборами (`dynamic_toolsets = true` в профиле, у нового профиля они включены) сервер при запуске регистрирует только:

- `api_search` и `api_request`;
- `list_toolsets` — наборы с описанием, числом инструментов на уровне доступа сервера, примерами имён и признаком, включён ли набор;
- `enable_toolset` — включить набор (аргумент `toolset`, можно несколько через запятую);
- `disable_toolset` — выключить набор;
- наборы, выбранные в профиле (по умолчанию — ни одного), и [пользовательские инструменты](#пользовательские-инструменты).

После `enable_toolset` и `disable_toolset` сервер отправляет клиенту `notifications/tools/list_changed`. Уровень доступа действует как обычно: включение набора не регистрирует инструменты выше него. Если клиент не перечитывает список инструментов, агент может вызвать ту же операцию через `api_request`.

## Edits и commit

Всё, что пользователи видят на странице приложения в Google Play, меняется через edit — черновик изменений приложения: треки и релизы, загрузка сборок, страница в магазине и изображения, тестировщики, доступность по странам, сведения о приложении.

1. `create_edit` открывает edit (уровень записи); его `id` — аргумент `editId` остальных инструментов edit.
2. Инструменты edit меняют черновик: `update_edit_track`, `upload_edit_bundle`, `patch_edit_listing`, `upload_edit_image` и т. п. (уровень записи). Пользователи ничего не видят.
3. `validate_edit` проверяет edit, как это сделает Google Play при публикации (уровень чтения).
4. `commit_edit` публикует все изменения edit разом (уровень удаления) или `delete_edit` отбрасывает их (уровень записи).

Что важно знать:

- **У приложения один активный edit.** Новый edit — открытый здесь, другой программой (fastlane, CI) или человеком в Play Console — может сделать прежний недействительным вместе с неопубликованными изменениями. Один edit на задачу; когда закончили — публикуйте или удаляйте. Не запускайте параллельно несколько инструментов с edit для одного приложения.
- **Edit истекает** после периода бездействия; опубликованный или удалённый edit использовать нельзя. Ошибка `400`, `409` или `412` с таким смыслом — повод открыть новый edit ([Конфликт edit](troubleshooting.md#конфликт-edit-и-один-активный-edit)).
- **`update_edit_track` заменяет список релизов трека целиком.** Сначала прочитайте трек (`get_edit_track`) и передайте все релизы, которые должны остаться (завершённый релиз при поэтапной раскатке, черновики). Тело только с изменённым релизом удалит остальные. Составные инструменты делают это сами.
- **`changesNotSentForReview`** у `commit_edit` передаётся, только когда об этом просит пользователь или Google Play отвечает, что изменения нельзя отправить на проверку автоматически: тогда их отправляют на проверку вручную в Play Console.

Составные инструменты с edit (`bundle_upload`, `release_manage`, `listing_apply`, `image_sync`) сами открывают edit, вносят изменения и проверяют их. Опубликовать они могут только с `commit: true` на сервере с уровнем удаления; иначе проверенный edit остаётся открытым, а ответ содержит его `editId` и что осталось сделать — опубликовать его можно `commit_edit`, когда пользователь согласен. При ошибке незакоммиченный edit удаляется. Составные инструменты чтения (`app_overview` с `packageName`, `release_status`, `listing_export`) читают данные во временном edit, который удаляют сразу и никогда не публикуют; уровень записи им не нужен, но и они вытесняют чужой открытый edit.

## Имена и исключённые операции

Имя инструмента — `глагол_ресурс` в snake_case из `id` метода discovery: `list_reviews`, `get_edit_track`, `update_edit_track`, `create_subscription`, `query_crash_rate`. Имена не длиннее 40 символов: длинные сокращаются и задаются в файле-дополнении.

Своего инструмента нет у трёх видов операций:

- устаревших (`deprecated` в discovery и явный список: например, `subscriptions.archive`, `purchases.subscriptions.cancel` и `defer` — у них есть замены `deactivate_base_plan`, `cancel_subscription_purchase_v2`, `defer_subscription_purchase_v2`);
- сброса данных текущего игрока в Play Games Services (`achievements.reset` и т. п.): сервисный аккаунт — не игрок; для тестовых данных есть сброс черновых элементов для всех игроков;
- загрузки сборки в Firebase App Distribution (`media.upload`, её заменяет `firebase_release_upload`) и общих методов длительных операций Firebase (`operations.list`, `cancel`, `delete`): загрузку проверяют `get_firebase_release_operation` и `wait_firebase_release_operation`.

`api_search` находит и их: результат говорит, чем заменить операцию, а вызвать её можно через `api_request`.

## Аргументы

- Параметры пути и запроса — обычные аргументы с именами, как в API: `packageName`, `editId`, `track`, `pageSize`, `maxResults`.
- Тело запроса — аргумент `body` (JSON-объект).
- Неизвестные, недостающие и неверные по типу или `enum` аргументы отклоняются до запроса.
- 64-битные числа (ID, version code, суммы в микроединицах `priceMicros`) в API Google — строки.
- Повторяющиеся параметры запроса передаются JSON-массивом и уходят в запрос повтором `?a=1&a=2`.
- Инструменты Reporting API принимают имя ресурса в `name` или `parent`, например `apps/com.example.app/crashRateMetricSet`.
- В Google Play Developer API нет списка приложений кабинета: его даёт `search_apps` (Reporting API) — приложения, к которым у сервисного аккаунта есть доступ. Имена пакетов по умолчанию можно сохранить в профиле (`auth login --package`).

## Ответы и постраничная выдача

Ответ — JSON-ответ API Google как есть. Если есть следующая страница, ответ оборачивается:

```json
{"result": {"reviews": []}, "pagination": {"next_page_token": "…", "pass_as": "token"}}
```

Следующая страница — тот же инструмент с теми же аргументами и токеном в аргументе, который назван в `pass_as` (`pageToken`, `token` у отзывов, встроенных товаров и аннулированных покупок, или `pageToken` внутри `body` для `body.pageToken`); повторять, пока `pagination` есть. Если из ответа вырезаны секреты, обёртка получает поле `note` с пояснением.

Ошибки Google (`4xx`, `5xx`) возвращаются результатом с `isError: true`: HTTP-статус, статус и сообщение Google, причины (`reason`) и подсказка, что делать. Результат больше предела ответа (`max_response_bytes`, 256 КиБ по умолчанию) — ошибка с подсказкой сузить запрос (`pageSize`, `maxResults`, фильтры, меньше измерений и метрик, `jq`).

## Загрузка и скачивание файлов

Операции, которые загружают файлы в Google Play (`supportsMediaUpload` в discovery), — инструменты с аргументом пути к локальному файлу вместо тела файла: `upload_edit_bundle`, `upload_edit_apk`, `upload_edit_deobfuscation_file`, `upload_edit_expansion_file`, `upload_edit_image`, `upload_internal_sharing_bundle`, `upload_internal_sharing_apk`, `upload_hosted_app_apk`, `upload_hosted_app_image`, `upload_hosted_app_policy_file`, `create_account_custom_app`. Небольшие файлы отправляются одним запросом, крупные (AAB, APK) — resumable-загрузкой по частям с повторами. Адрес сессии загрузки агенту не показывается.

Операции, которые отдают файл (`supportsMediaDownload`), — `download_generated_apk` и `download_system_apk_variant` — требуют `save_to`: путь нового локального файла. Содержимое файла в ответ не попадает: только путь, размер и SHA-256.

Файлы читаются и пишутся только в [разрешённых каталогах](security.md#локальные-файлы), существующие файлы не перезаписываются. Для частых сценариев удобнее составные инструменты: `bundle_upload` (сборка, mapping и символы, трек в одном edit), `internal_share`, `image_sync`, `apk_download`, `firebase_release_upload` (сборка в Firebase App Distribution).

## api_search и api_request

- `api_search` ищет по всем операциям API без обращения к нему: инструменты операций (включая невключённые наборы, инструменты выше уровня доступа и операции с файлами) и исключённые операции. Слова — на английском или русском: русские термины Play Console переводятся словарём («релиз» → release, track; «отзыв» → review; «подписка» → subscription и т. д.), английские сравниваются по началу слова (`bundle` находит и `bundles`, и `list_edit_bundles`). Каждый результат говорит, можно ли вызвать операцию на этом сервере и что для неё нужно (уровень доступа, набор, вызов через `api_request`). Аргументы: `query`, `toolset`, `limit`; с `tool_name` — полное описание и схема одного инструмента.
- `api_request` вызывает любой путь API Google Play в пределах уровня доступа сервера (наборы его не ограничивают): `method` (`GET` по умолчанию, `POST`, `PATCH`, `PUT`, `DELETE`), `path` — путь от корня хоста сервиса (`/androidpublisher/v3/applications/com.example.app/reviews`, `/v1beta1/apps/com.example.app/crashRateMetricSet:query`; query — после `?` или объектом `query`), `service` (по умолчанию определяется по началу пути), `body`. Уровень берётся у операции, которой соответствует путь (в том числе у исключённых); для неизвестного пути — по методу. Полные адреса, `..`, `//`, `;` (и закодированный `%3B`), пути, которые API может привести к другой операции, параметры с учётными данными (`access_token`, `key`) отклоняются; заголовков инструмент не принимает, `Authorization` добавляет сервер. Загрузка и скачивание файлов через `api_request` недоступны.

Пример: отзывы через `api_request`, если набор `reviews` выключен:

```json
{"path": "/androidpublisher/v3/applications/com.example.app/reviews", "query": {"maxResults": 20}, "jq": "[.reviews[] | {reviewId, authorName}]"}
```

## Фильтр jq

Инструменты операций с JSON-ответом, составные и пользовательские инструменты и `api_request` принимают необязательный аргумент `jq` — фильтр в диалекте [jaq](https://github.com/01mf02/jaq), например `[.reviews[] | {reviewId, authorName}]` или `[.tracks[] | .track]`.

- Фильтр применяется к телу ответа после вырезания секретов; постраничная обёртка остаётся снаружи: `{"result": <результат фильтра>, "pagination": {...}}`. Предел ответа действует на результат фильтра, поэтому большой ответ можно сузить фильтром. Несколько результатов возвращаются массивом, ни одного — `[]`.
- Синтаксис проверяется до запроса к API: сломанный фильтр не оставляет выполненной записи без ответа. Ошибка выполнения фильтра после изменяющего запроса прямо говорит, что запрос выполнен и повторять его не нужно.
- Фильтру недоступны окружение (`env`, `$ENV`), файлы и `input`/`inputs`. `serve` выполняет фильтры в дочернем процессе того же бинарника (скрытая подкоманда `jq-worker`) с пустым окружением и таймаутом 10 с: зацикливание или переполнение стека завершают только этот процесс.

## Составные инструменты

Составной инструмент делает несколько запросов к API (и к адресам, которые выдаёт Google) за один вызов. Ответ проходит ту же обработку, что и ответы операций (вырезание секретов, `jq`, лимит размера), и собирается из выбранных полей: адресов сессий загрузки, подписанных ссылок, содержимого файлов и ключей в нём нет.

| Инструмент | Набор | Уровень | Что делает |
| --- | --- | --- | --- |
| [`app_overview`](#app_overview) | `apps` | чтение | Обзор доступных приложений или одного приложения. |
| [`release_status`](#release_status) | `releases` | чтение | Все треки и релизы приложения, crash и ANR rate и подсказки. |
| [`release_manage`](#release_manage) | `releases` | запись (публикация — удаление) | Продвижение между треками, доля раскатки, остановка, возобновление, завершение. |
| [`bundle_upload`](#bundle_upload) | `releases` | запись (публикация — удаление) | AAB или APK с mapping и символами в edit, по желанию — на трек. |
| [`internal_share`](#internal_share) | `distribution` | запись | Сборка во внутренний доступ (internal app sharing) со ссылкой для тестировщиков. |
| [`apk_download`](#apk_download) | `distribution` | чтение | APK, собранные Google Play из AAB, и системные APK — в файл. |
| [`vitals_summary`](#vitals_summary) | `vitals` | чтение | Стабильность приложения против порогов Google. |
| [`report_download`](#report_download) | `reports` | чтение | Месячные отчёты Play Console из Cloud Storage — в файл со сводкой. |
| [`listing_export`](#listing_export-listing_apply-и-image_sync) | `listing` | чтение | Страница в магазине — в каталог формата fastlane `supply`. |
| [`listing_apply`](#listing_export-listing_apply-и-image_sync) | `listing` | запись (публикация — удаление) | Тексты из каталога — в Google Play, с предварительным просмотром разницы. |
| [`image_sync`](#listing_export-listing_apply-и-image_sync) | `listing` | запись (публикация — удаление) | Скриншоты и графика из каталога — в Google Play. |
| [`firebase_release_upload`](#firebase_release_upload) | `firebase-distribution` | запись (рассылка — удаление) | APK или AAB в Firebase App Distribution: релиз, заметки, рассылка тестировщикам и группам. |

Аргументы ниже — в том виде, в каком их передаёт агент; обычно агент сам подбирает их по просьбе пользователя.

### app_overview

Без `packageName` — приложения, которые нашёл Reporting API, плюс пакеты профиля, у каждого релизы на треках production, beta, alpha и internal (без edit). С `packageName` — одно приложение подробно: язык по умолчанию и контакты, языки страницы с названиями и краткими описаниями, все треки с релизами (статус, version code, доля раскатки) и число отзывов за неделю со средней оценкой (без текстов). Аргументы: `packageName`, `maxApps` (1–100, по умолчанию 20).

```json
{"packageName": "com.example.app"}
```

### release_status

Состояние релиза одного приложения за один вызов: все треки (production, beta, alpha, internal, закрытые и треки форм-факторов) с релизами — статус (`draft`, `inProgress`, `halted`, `completed`), version code, доля раскатки, страны, языки release notes; что раскатывается сейчас, что остановлено, черновики; crash и ANR rate за 7 дней по Android vitals против порогов Google и подсказки `next_steps`. Аргументы: `packageName` (обязателен), `includeReleaseNotes` (по умолчанию `false`).

```json
{"packageName": "com.example.app"}
```

### release_manage

Изменение релиза на треке за один вызов. Действия (`action`): `promote` — скопировать релиз с `fromTrack` на `track` (всем или поэтапно с `userFraction`), `rollout` (или `set_rollout`) — увеличить долю поэтапной раскатки (только растёт), `halt` — остановить раскатку, `resume` — возобновить, `complete` — выпустить для всех. `versionCodes` выбирает релиз, если на треке их несколько.

- Аргументы: `packageName`, `action`, `track` (обязательны), `fromTrack`, `userFraction` (`0.1` — 10 %), `versionCodes`, `dryRun` (по умолчанию `false`), `changesNotSentForReview`.
- `dryRun: true` показывает трек до и после, даёт Google Play проверить изменение и удаляет edit, ничего не публикуя. Начинайте с него.
- Публикация — только на сервере с уровнем удаления; иначе проверенный edit остаётся открытым и возвращается его id.

```json
{"packageName": "com.example.app", "action": "promote", "fromTrack": "beta", "track": "production", "userFraction": 0.05, "dryRun": true}
```

```json
{"packageName": "com.example.app", "action": "rollout", "track": "production", "userFraction": 0.2}
```

### bundle_upload

Загружает `.aab` или `.apk` без fastlane и плагинов Gradle. В одном edit: файл (крупный — resumable-загрузкой по частям, которая продолжается после сетевых ошибок), файл mapping R8/ProGuard и нативные символы для нового version code и, по желанию, назначение версии на трек со статусом, именем релиза и release notes по языкам. Прежние релизы трека сохраняются.

- Аргументы: `packageName` и `file` (обязательны), `mapping_file`, `native_debug_symbols`, `track`, `release_status` (`draft`, `inProgress`, `halted`, `completed`; обязателен с `track`), `user_fraction`, `release_name`, `release_notes` (`{"en-US": "…"}`, до 500 символов на язык), `in_app_update_priority` (0–5), `device_tier_config_id`, `ack_bundle_installation_warning`, `commit`, `changesNotSentForReview`.
- Ответ: version code, SHA-256 файла (и совпадает ли он с посчитанным Google), id edit и что делать дальше.
- Без `commit: true` (или на сервере без уровня удаления) проверенный edit остаётся неопубликованным: ничего не видно пользователям до `commit_edit`.

```json
{"packageName": "com.example.app", "file": "app/build/outputs/bundle/release/app-release.aab",
 "mapping_file": "app/build/outputs/mapping/release/mapping.txt",
 "track": "internal", "release_status": "completed", "release_notes": {"en-US": "Bug fixes"}}
```

Первую сборку нового приложения Google Play через API не принимает: её загружают в Play Console.

### internal_share

Загружает `.aab` или `.apk` во внутренний доступ (internal app sharing) и возвращает ссылку для тестировщиков, без релиза и edit. Ответ: `downloadUrl` (открывается только у тестировщиков, которым внутренний доступ разрешён в Play Console), отпечаток сертификата подписи, SHA-256 от Google и локальный SHA-256. Аргументы: `packageName`, `file`.

```json
{"packageName": "com.example.app", "file": "build/app-debug.apk"}
```

### apk_download

APK, которые Google Play собрал и подписал из загруженного AAB (Play App Signing), — для проверки на устройстве или распространения вне Google Play.

- `mode: "list"` (по умолчанию без `save_to`) — что есть: по каждому ключу подписи универсальный APK, standalone-APK по вариантам устройств и split-APK по вариантам и модулям с таргетингом (SDK, ABI, плотность экрана); с `kind: "system"` — системные варианты.
- `mode: "download"` сохраняет файлы и возвращает пути, размеры и SHA-256: `kind: "universal"` (по умолчанию) — один APK для всех устройств; `standalone` — один standalone-APK; `split` — все split-APK одного варианта в каталог `save_to` (ставятся вместе, например `adb install-multiple`; `modules` ограничивает модули); `system` — системный вариант.
- Вариант выбирается по `variant_id` из списка или по описанию устройства `device` (`sdk_version`, `abis`, `screen_density`).
- Аргументы: `package_name` и `version_code` (обязательны), `mode`, `kind`, `save_to`, `variant_id`, `device`, `modules`, `certificate_sha256`.
- Инструмент только читает: системный вариант создаёт `create_system_apk_variant` (уровень записи).

```json
{"package_name": "com.example.app", "version_code": 42, "kind": "universal", "save_to": "build/app-universal.apk"}
```

### vitals_summary

Сводка Android vitals одного приложения: user-perceived и общий crash и ANR rate, медленный запуск (холодный, тёплый, горячий), медленная отрисовка (только игры), избыточные пробуждения, зависшие фоновые wake lock и user-perceived LMK rate — за последний полный день и как 28-дневное среднее по пользователям, которое Google сравнивает с порогами плохого поведения (user-perceived crash rate 1,09 %, ANR rate 0,47 %, 8 % на модель телефона). С `byVersion` — последние версии против предыдущей, с `byDevice` — худшие модели устройств; топ кластеров сбоев и ANR с id (без отчётов об ошибках), аномалии за 28 дней и итоговые `alerts`. Берутся только полные дни: день, который ещё обрабатывается, не выглядит падением.

- Аргументы: `packageName` (обязателен), `byVersion` (по умолчанию `true`), `byDevice` (`false`), `topIssues` (0–20, по умолчанию 5), `includeTimeline` (`false`).
- Стеки вызовов — `search_error_reports` с id кластера.

```json
{"packageName": "com.example.app", "byDevice": true}
```

### report_download

Месячные отчёты Play Console из бакета Cloud Storage кабинета (`pubsite_prod_rev_…`) — те же файлы, что Play Console → Download reports. Нужен для данных, которых нет в Developer API: доходы, оценка продаж, установки, оценки и статистика сбоев, эффективность страницы, статистика подписок и отзывы старше недели.

| `kind` | Что | Охват |
| --- | --- | --- |
| `earnings` | доходы | весь кабинет |
| `sales` | оценка продаж | весь кабинет |
| `invoice_billing` | счета | весь кабинет |
| `play_balance_krw` | баланс Play в Корее | весь кабинет |
| `installs`, `ratings`, `crashes` | статистика; `dimension`: `overview` (по умолчанию), `app_version`, `device`, `os_version`, для установок и оценок ещё `carrier`, `country`, `language` | приложение |
| `store_performance` | эффективность страницы; `dimension`: `country` или `traffic_source` | приложение |
| `subscriptions` | статистика подписки по странам (`product_id`) | приложение |
| `reviews` | все отзывы за месяц | приложение |
| `subscription_cancellations` | ответы опроса об отмене подписки | приложение |
| `retained_installers`, `buyers_7d` | старые отчёты привлечения (больше не обновляются) | приложение |

- `mode: "list"` (по умолчанию без `save_to`) — какие файлы есть, с фильтрами `kind`, `package_name`, `month` (`YYYY-MM`), `dimension`; ничего не скачивается.
- `mode: "download"` сохраняет один отчёт в новый файл `save_to` (обязателен) и возвращает строки, столбцы, размер и сводку (диапазон дат, итоги, итоги по валютам, число стран и товаров) вместо содержимого. Файл выбирается по `kind` и `month` (и `package_name`, `dimension`, `product_id`) или точным именем объекта `object` из списка.
- zip распаковывается (`unzip`, по умолчанию `true`; CSV одного архива склеиваются под одним заголовком), CSV в UTF-16 перекодируются в UTF-8 (`to_utf8`, по умолчанию `true`).
- Бакет берётся из профиля (`auth login --reports-bucket`); `bucket` передаётся, только если в профиле его нет ([Бакет отчётов](service-account.md#бакет-отчётов)). Права — уровня аккаунта: View app information and download bulk reports, для финансовых отчётов ещё View financial data.
- Файлы появляются раз в месяц, через несколько дней после окончания периода (доходы — примерно к 5-му числу следующего месяца); статистика текущего месяца обновляется по мере поступления данных. Ссылки на скачивание в ответ не попадают.

```json
{"kind": "installs", "package_name": "com.example.app", "month": "2026-10", "save_to": "reports/installs-2026-10.csv"}
```

```json
{"mode": "list", "kind": "earnings"}
```

### firebase_release_upload

Тестовая сборка в [Firebase App Distribution](https://firebase.google.com/docs/app-distribution) за один вызов, без Firebase CLI и плагина Gradle. Это Firebase, а не Google Play: в Google Play ничего не публикуется.

1. Для `.aab` сначала проверяется, что приложение Firebase связано с приложением в Google Play (`get_firebase_app_aab_info`): без связи Firebase не примет AAB, и инструмент говорит, что сделать.
2. Файл передаётся потоком с диска (протокол raw, как у Firebase CLI), адрес загрузки в ответ не попадает.
3. Инструмент ждёт, пока Firebase обработает сборку (`wait_seconds`, по умолчанию 300, до 1800). Если не дождался — возвращает имя операции: проверить её можно `get_firebase_release_operation` или `wait_firebase_release_operation`.
4. Заметки к релизу (`release_notes`) задаются у созданного релиза.
5. Рассылка тестировщикам (`testers`, адреса почты) и группам (`groups`, алиасы групп) — только на сервере с уровнем удаления: Firebase отправляет письма живым людям (приглашения новым тестировщикам, письмо о новом релизе остальным). На других уровнях сборка загружается и заметки задаются, а в ответе `distribution.distributed: false` с объяснением; разослать релиз потом можно `distribute_firebase_release` или в консоли Firebase.

- Аргументы: `app` (обязателен) — ID приложения Firebase вида `1:1234567890:android:0a1b2c3d4e5f67890` (консоль Firebase → Project settings → Your apps) или имя ресурса `projects/1234567890/apps/<ID>`; `file` (обязателен) — `.apk` или `.aab`; `release_notes`, `testers`, `groups` (вместе не больше 999), `wait_seconds`.
- Ответ: результат загрузки (`RELEASE_CREATED`, `RELEASE_UPDATED` или `RELEASE_UNMODIFIED`, если такая сборка уже была), релиз (имя, версии, `testingUri`, `firebaseConsoleUri`), размер и SHA-256 файла, что задано и кому разослано. Подписанная ссылка на скачивание сборки (`binaryDownloadUri`) не возвращается.
- Права и токены — [Firebase App Distribution](service-account.md#firebase-app-distribution).

```json
{"app": "1:1234567890:android:0a1b2c3d4e5f67890", "file": "app/build/outputs/apk/release/app-release.apk", "release_notes": "Новый экран оплаты", "groups": ["qa"]}
```

### listing_export, listing_apply и image_sync

Работа со страницей приложения в Google Play через локальный каталог в формате fastlane `supply` (`metadata/android`): выгрузить, отредактировать (вручную или агентом), посмотреть разницу и применить.

Формат каталога: `<locale>/title.txt`, `short_description.txt`, `full_description.txt`, `video.txt`, `changelogs/<versionCode>.txt` (release notes релизов на треках), `images/icon.png`, `featureGraphic.png`, `tvBanner.png`, `images/phoneScreenshots/1.png` и другие типы скриншотов (`sevenInchScreenshots`, `tenInchScreenshots`, `tvScreenshots`, `wearScreenshots`; порядок — по имени файла), а в корне — сведения о приложении (`default_language.txt`, `contact_email.txt`, `contact_phone.txt`, `contact_website.txt`). Каталог, созданный `fastlane supply init`, подходит.

`listing_export` (чтение): `packageName` и `dir` (обязательны), `include_changelogs`, `include_images` (по умолчанию `true`). Каталог должен быть новым или пустым: существующие файлы не перезаписываются. Читает через временный edit.

`listing_apply` (запись): тексты, release notes из `changelogs/` и сведения о приложении.

- Аргументы: `packageName` и `dir` (обязательны), `dry_run` (по умолчанию `true`), `apply_changelogs`, `apply_details` (по умолчанию `true`), `delete_missing_languages` (по умолчанию `false`), `commit`, `changesNotSentForReview`.
- Длина проверяется до первого запроса: название — 30 символов, краткое описание — 80, полное — 4000, release notes — 500.
- С `dry_run: true` возвращает только разницу; с `dry_run: false` отправляет только изменённые поля в одном edit. Языки, которых нет в каталоге, остаются, если не задан `delete_missing_languages`. Изображения не меняет.

`image_sync` (запись): изображения сравниваются с Google Play по SHA-256; недостающие загружаются, лишние удаляются только с `delete_extra` (он же пересобирает тип, у которого другой порядок). Типы без локального файла или каталога не трогаются. Формат, размер файла, размер в пикселях и число проверяются до первого запроса. Аргументы: `packageName` и `dir` (обязательны), `languages`, `image_types`, `delete_extra`, `dry_run` (по умолчанию `false`), `commit`, `changesNotSentForReview`.

```json
{"packageName": "com.example.app", "dir": "fastlane/metadata/android"}
```

```json
{"packageName": "com.example.app", "dir": "fastlane/metadata/android", "dry_run": false, "commit": true}
```

Обычный порядок: `listing_export` → правка файлов → `listing_apply` с `dry_run: true` → показать разницу пользователю → `listing_apply` и `image_sync` с `dry_run: false` → публикация (`commit: true` или `commit_edit`) после подтверждения. Его же описывает промпт `listing_update`.

## Промпты

Сервер отдаёт восемь промптов (`prompts/list`) — готовые сценарии для частых задач. Промпт только описывает шаги для агента и называет инструменты; сам он запросов не делает. Шаги, которые публикуют изменения или затрагивают деньги (публикация edit, раскатка, ответ на отзыв, активация подписки), агент выполняет только после явного подтверждения пользователя, и эти инструменты требуют уровня удаления. С динамическими наборами промпт подсказывает агенту включить нужные наборы через `enable_toolset`.

| Промпт | Аргументы | Сценарий |
| --- | --- | --- |
| `prepare_release` | `package_name`, `file`, `track` | Проверить текущее состояние, загрузить AAB с release notes на всех языках на трек, проверить edit и опубликовать только после подтверждения. |
| `staged_rollout` | `package_name`, `version_code`, `from_track`, `steps` | Продвинуть проверенный релиз в production на малую долю пользователей и расширять по шагам (по умолчанию 1, 5, 10, 20, 50, 100 %), проверяя vitals между шагами; остановить при росте сбоев и ANR. |
| `triage_reviews` | `package_name`, `translation_language` | Свежие отзывы: группировка по темам, оценкам и версиям, черновики ответов; ответ публикуется только после одобрения точного текста. |
| `vitals_regression` | `package_name`, `version_code` | Сравнить vitals последних версий, найти новые кластеры сбоев и ANR, связать с релизами и долями раскатки. Только чтение. |
| `subscription_setup` | `package_name`, `product_id`, `price` | Подписка с базовыми планами, региональными ценами (`convert_region_prices`) и предложениями; активация — только после подтверждения. |
| `listing_update` | `package_name`, `dir` | Сохранить копию текущей страницы, применить тексты и изображения из каталога fastlane, показать разницу и опубликовать после подтверждения. |
| `monthly_report` | `month`, `package_name`, `save_dir` | Месячные отчёты (доходы, продажи, установки, подписки) из бакета и сводка за месяц. Только чтение. |
| `internal_testing` | `package_name`, `file` | Быстро раздать сборку через внутренний доступ или выпустить на internal-трек и получить APK для устройств. |

Обязательны `package_name` (кроме `monthly_report`) и `dir` у `listing_update`; остальные агент спросит или возьмёт по умолчанию.

## Пользовательские инструменты

Частые запросы можно оформить своими инструментами: операция API с фиксированными аргументами и фильтром `jq` в `~/.config/play-console-mcp/tools.toml`. Уровень доступа такого инструмента — уровень его операции, наборы его не ограничивают.

```toml
[[tools]]
name = "main_app_top_crashes"
description = "Crash and ANR clusters of the main app with the most affected users"
operation = "search_error_issues"
jq = "[.errorIssues[] | {name, type, cause, distinctUsers, lastAppVersion}]"

[tools.args]
parent = "apps/com.example.app"
pageSize = 10
```

Формат, правила имён и команды `tools list` и `tools check` — в [справочнике CLI](cli.md#tools).

## Ограничения Google Play API

Что нельзя сделать через API Google Play (и, значит, через сервер) — только в Play Console:

- создать приложение и загрузить его первую сборку;
- отчёты предзапускного тестирования (pre-launch reports);
- входящие сообщения (Inbox), статус соответствия правилам и нарушения;
- эксперименты со страницей в магазине (store listing experiments) и дополнительные страницы (custom store listings);
- промокоды;
- настройку уведомлений в реальном времени (RTDN, Real-time developer notifications).

Кроме того:

- `list_reviews` отдаёт только отзывы, созданные или изменённые за последнюю неделю, и только с текстом; все отзывы за месяц — в отчёте `report_download` с `kind: "reviews"`;
- списка приложений кабинета в Developer API нет: `search_apps` (Reporting API) показывает приложения, к которым у сервисного аккаунта есть доступ;
- финансовые и статистические отчёты (доходы, установки, оценки) — только в бакете Cloud Storage, через `report_download`;
- ответы на анкеты о контенте приложения через API не отправляются.

## Частые задачи

| Задача | Инструменты |
| --- | --- |
| Какие приложения видит сервер | `search_apps`, `app_overview` |
| Что с релизом | `release_status` |
| Загрузить сборку на internal-трек | `bundle_upload` с `track: "internal"`, публикация — `commit_edit` (уровень удаления) |
| Поэтапная раскатка в production | промпт `staged_rollout`, `release_manage` (`promote`, `rollout`, `halt`, `complete`) |
| Отдать сборку тестировщикам | `internal_share`, промпт `internal_testing` |
| Сборка тестировщикам через Firebase App Distribution | `firebase_release_upload`, рассылка — уровень удаления |
| Стабильность после релиза | `vitals_summary`, промпт `vitals_regression`, `search_error_reports` |
| Отредактировать описание и «Что нового» | `listing_export` → правка файлов → `listing_apply` |
| Обновить скриншоты | `image_sync` |
| Отзывы и ответы | `list_reviews`, `reply_review` (уровень удаления), промпт `triage_reviews` |
| Доходы и установки за месяц | `report_download`, промпт `monthly_report` |
| Проверить покупку | `get_product_purchase_v2`, `get_subscription_purchase_v2` |
| APK для устройства из AAB | `apk_download` |

Если подходящего инструмента не видно, агент находит операцию через `api_search`.
