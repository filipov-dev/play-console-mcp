# play-console-mcp

MCP-сервер и CLI для API [Google Play Console](https://developers.google.com/android-publisher). Даёт Claude Code, Codex и другим MCP-клиентам работать с кабинетом разработчика Google Play: приложения, треки и релизы, загрузка сборок, страница в магазине и изображения, отзывы, Android vitals, товары, подписки и покупки, пользователи и права, отчёты, Play Games Services, тестовые сборки в Firebase App Distribution.

- **Все операции API — MCP-инструменты.** Они генерируются при сборке из discovery-документов Google: Google Play Developer API (`androidpublisher` v3), Play Developer Reporting API, Play Games Services Configuration и Management, Play Custom App Publishing, Firebase App Distribution. `api_search` находит нужную операцию (по-английски или по-русски), `api_request` вызывает любую в пределах уровня доступа.
- **Составные инструменты** делают за один вызов то, что в API требует нескольких шагов: загрузка AAB и APK с файлами деобфускации, внутренний доступ к сборке, сводка и управление релизами, сводка vitals, экспорт и применение страницы в магазине в формате fastlane, синхронизация изображений, отчёты из облачного хранилища Play Console, скачивание APK, сборка в Firebase App Distribution с рассылкой тестировщикам.
- **Ключ — только в системном хранилище.** JSON-ключ сервисного аккаунта Google Cloud лежит в Keychain (macOS), Secret Service (Linux) или Credential Manager (Windows) и не читается из переменных окружения, `GOOGLE_APPLICATION_CREDENTIALS` и файлов gcloud (единственное исключение — файл секрета Docker в HTTP-режиме). Если организация запрещает ключи, можно обойтись без ключа: токены сервисного аккаунта выдаёт gcloud, в которую вы вошли своим аккаунтом (`auth login --impersonate`), или сервер работает от имени вашего Google-аккаунта через ваш собственный OAuth-клиент (`auth login --oauth-client`). Access token выпускается в памяти процесса. Один профиль — один сервисный аккаунт.
- **По умолчанию только чтение.** Запись и действия с последствиями для пользователей и денег включаются явно; инструменты выше разрешённого уровня агенту не видны.
- **Секреты не попадают к агенту.** Ключи, токены, подписанные ссылки и адреса сессий загрузки вырезаются из ответов и ошибок.

Обычно сервер работает через stdio: MCP-клиент сам запускает `play-console-mcp serve`. Для клиентов без локального бинарника и одного сервера на несколько агентов есть HTTP-режим (`serve --http`, в том числе в Docker): ключ остаётся на сервере, клиенты приходят с токенами доступа — [docs/http.md](docs/http.md).

## Установка

### Установочный скрипт (Linux и macOS)

```bash
curl -fsSL https://codeload.sourcecraft.tech/filipov-dev/play-console-mcp/tarball/refs/heads/install | tar -xzO | sh
```

Скрипт ставит последнюю версию в `~/.local/bin` без `sudo` и сверяет архив с `SHA256SUMS` релиза; повторный запуск обновляет бинарник.

### Homebrew (macOS и Linux)

```bash
brew tap filipov-dev/tap https://git.sourcecraft.dev/filipov-dev/homebrew-tap.git
brew install filipov-dev/tap/play-console-mcp
```

Готовые архивы — на [странице релизов](https://sourcecraft.dev/filipov-dev/play-console-mcp/releases): macOS (универсальный, подписан и нотаризован), Linux x86_64 и aarch64 (статические, без зависимостей), Windows x86_64 (архив `.zip`, без подписи кода: SmartScreen может предупредить при первом запуске). Параметры скрипта, проверка контрольных сумм, сборка из исходников, обновление и удаление — в [docs/install.md](docs/install.md).

## Быстрый старт

1. Подготовьте сервисный аккаунт (один раз, подробно — в [docs/service-account.md](docs/service-account.md)). Этот пункт можно пропустить: `connect` проведёт по нему сам.
   - в Google Cloud выберите или создайте проект и включите **Google Play Android Developer API** и **Google Play Developer Reporting API**;
   - создайте сервисный аккаунт (роли Google Cloud ему не нужны) и JSON-ключ к нему;
   - в Play Console откройте Users and permissions → Invite new users, укажите адрес сервисного аккаунта и выдайте права на нужные приложения.
2. Подключите сервер к клиенту:

   ```bash
   play-console-mcp connect claude-code
   # или
   play-console-mcp connect codex
   ```

   Если ключа ещё нет, `connect` проведёт по шагам: сам откроет нужные страницы Google Cloud и Play Console, найдёт скачанный ключ в папке загрузок, проверит его запросом к Play Developer Reporting API, сохранит в системное хранилище и после подтверждения зарегистрирует сервер `play-console`. Перезапустите клиент. Для скриптов и агентов — `--silent`: без вопросов, браузера и вывода, кроме ошибок.

3. Попросите агента, например: «Покажи мои приложения в Google Play и что сейчас раскатывается в production».

Ключ можно сохранить и отдельно: `play-console-mcp auth login --key-file ~/Downloads/service-account.json`. Для второго кабинета заведите отдельный профиль: `play-console-mcp connect codex --profile client` — сервер в клиенте будет называться `gplay-client`. Другие клиенты и ручное подключение — [docs/clients.md](docs/clients.md).

## Уровни доступа

| Уровень | Как включить | Что доступно |
| --- | --- | --- |
| Чтение | по умолчанию | Только инструменты, которые читают данные: приложения, треки, отзывы, vitals, сводки релиза и vitals, отчёты, экспорт страницы в магазине, скачивание APK. |
| Запись | `--allow-write` | Создание и изменение: edits и всё внутри них (треки, релизы, загрузка сборок, страница в магазине, изображения, тестировщики), новые товары и подписки, внутренний доступ к сборке. Внутри edit ничего не видно пользователям до публикации. |
| Удаление | `--allow-destructive` (включает запись) | Удаление и действия с последствиями для пользователей и денег: публикация edit (`commit_edit`), возвраты и отмены покупок и подписок, цены и активация товаров и подписок, пользователи и права, публичные ответы на отзывы, восстановление приложений, ключ подписи. |

```bash
play-console-mcp connect claude-code --allow-write
```

Инструменты выше разрешённого уровня не регистрируются: агент их не видит и не может вызвать. `--toolsets` выбирает разделы API: по умолчанию `apps`, `releases`, `reviews`, `vitals`; `--toolsets all` включает все. `connect` по умолчанию включает динамические наборы: агент сам подключает нужные разделы. Уровень доступа сервера не расширяет права сервисного аккаунта в Play Console. Подробнее: [docs/tools.md](docs/tools.md).

## Чего нет в API Google Play

Создать приложение и загрузить его первую сборку можно только в Play Console. Через API недоступны отчёты предзапускного тестирования (pre-launch reports), входящие сообщения и статус соответствия правилам, эксперименты со страницей в магазине, дополнительные страницы (custom store listings), промокоды и настройка уведомлений RTDN. `list_reviews` отдаёт отзывы только за последнюю неделю; старые — в месячных отчётах (`report_download`). Подробнее — в [docs/tools.md](docs/tools.md#ограничения-google-play-api).

## Документация

- [Установка и обновление](docs/install.md)
- [Сервисный аккаунт и права в Play Console](docs/service-account.md)
- [Подключение к MCP-клиентам](docs/clients.md)
- [HTTP-режим и Docker](docs/http.md)
- [Справочник CLI](docs/cli.md)
- [MCP-инструменты](docs/tools.md)
- [Безопасность](docs/security.md)
- [Решение проблем](docs/troubleshooting.md)
- [Разработка](docs/development.md)

## Лицензия

`MIT OR Apache-2.0` — на ваш выбор: [LICENSE-MIT](LICENSE-MIT) или [LICENSE-APACHE](LICENSE-APACHE).
