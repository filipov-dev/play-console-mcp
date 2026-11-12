//! Клиент API Google Play Console.
//!
//! Операции описаны в discovery-документах Google (снимки в `spec/`) и файле-дополнении
//! с именами инструментов, наборами и уровнями доступа.
//!
//! - [`spec`] — сервисы и операции API, сгенерированные из снимков при сборке.
//! - [`executor`] — выполнение HTTP-запросов к API (хост на сервис, токен, повторы,
//!   выдача, ошибки Google).
//! - [`external`] — запросы на адреса, выданные Google (сессии resumable-загрузки,
//!   подписанные ссылки).
//! - [`path`] — проверка и сборка относительных путей API.
//! - [`oauth`] — access token: источник токенов, кэш, обмен JWT сервисного аккаунта.
//! - [`gcloud`] — access token через gcloud impersonation (без JSON-ключа).
//! - [`user_oauth`] — вход под своим Google-аккаунтом через собственный OAuth-клиент
//!   (Desktop app, PKCE, refresh token).
//! - [`key`] — JSON-ключ сервисного аккаунта: обёртки, которые не попадают в логи и `Debug`.
//! - [`auth`] — хранение ключей в системном хранилище (Keychain и аналоги).
//! - [`scrub`] — вырезание секретов по виду из текстов ошибок.

pub mod auth;
pub mod executor;
pub mod external;
pub mod gcloud;
pub mod key;
pub mod oauth;
pub mod path;
pub mod scrub;
pub mod spec;
pub mod user_oauth;

pub use executor::{ApiClient, ApiError, ApiRequest, ApiResponse, ClientConfig, ServiceHosts};
pub use key::{ClientEmail, KeyError, PrivateKeyId, ProjectId, ServiceAccountKey};
pub use oauth::{AccessToken, CachedTokens, ServiceAccountFetcher, TokenError, TokenSource};
pub use spec::{
    AccessLevel, ApiDef, BodyKind, ExcludedOperationDef, ExclusionReason, HttpMethod,
    MediaUploadDef, OperationDef, PaginationDef, ParamDef, ParamLocation, ParamType, ResponseKind,
    ToolsetDef,
};
