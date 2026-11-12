//! Вход под своим Google-аккаунтом через OAuth-клиент пользователя (Desktop app):
//! общая часть `auth login --oauth-client`.
//!
//! Порядок: файл клиента (`client_secret_….json`) → loopback-адрес `http://127.0.0.1:<порт>/`
//! на свободном порту → страница согласия Google с PKCE (S256) и случайным `state` →
//! код с loopback-адреса (или из вставленного пользователем адреса, если браузер на другой
//! машине) → обмен кода на refresh и access token → проверка, что выданы все запрошенные
//! области.
//!
//! Loopback-сервер отвечает только на `GET /` с правильным `state`; остальные запросы
//! получают 404 или 400 и вход не прерывают. Страница ответа — фиксированный текст без
//! значений из запроса. Код, verifier и токены не печатаются.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use play_console_api::oauth::SCOPES;
use play_console_api::user_oauth::{
    MAX_CLIENT_FILE_BYTES, OAuthClient, Pkce, UserGrant, authorization_url, exchange_code,
    random_state,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::browser::{BrowserDecision, SkipReason};
use crate::credentials::TokenEndpoints;
use crate::ui::Ui;

/// Сколько ждать входа в браузере.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Сколько ждать запрос браузера после того, как пользователь нажал Enter.
const AFTER_ENTER_TIMEOUT: Duration = Duration::from_secs(10);

/// Таймаут чтения одного запроса на loopback-адрес.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Предел заголовков запроса на loopback-адрес.
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Префикс областей API Google, которые можно запросить дополнительно.
const SCOPE_PREFIX: &str = "https://www.googleapis.com/auth/";

/// Параметры входа.
#[derive(Debug, Clone)]
pub struct OAuthLoginOptions<'a> {
    /// Файл OAuth-клиента Desktop app.
    pub client_file: &'a Path,
    /// Дополнительные области (`--oauth-scope`), кроме областей сервера.
    pub extra_scopes: &'a [String],
    /// Открывать ли браузер.
    pub browser: BrowserDecision,
    /// Адреса Google (подмена в тестах).
    pub endpoints: TokenEndpoints,
    /// Сколько ждать входа.
    pub timeout: Duration,
}

/// Области входа: области сервера и дополнительные, без повторов.
pub fn requested_scopes(extra: &[String]) -> anyhow::Result<Vec<String>> {
    let mut scopes: Vec<String> = SCOPES.iter().map(|s| (*s).to_owned()).collect();
    for scope in extra {
        let scope = scope.trim();
        let valid = scope.len() <= 200
            && scope.starts_with(SCOPE_PREFIX)
            && scope.len() > SCOPE_PREFIX.len()
            && scope
                .chars()
                .all(|c| c.is_ascii_graphic() && !matches!(c, ',' | '"' | '\\'));
        if !valid {
            bail!(
                "--oauth-scope `{scope}` is not a Google API scope; pass a full scope URL that \
                 starts with {SCOPE_PREFIX}, for example {SCOPE_PREFIX}cloud-platform"
            );
        }
        if !scopes.iter().any(|s| s == scope) {
            scopes.push(scope.to_owned());
        }
    }
    Ok(scopes)
}

/// Читает и проверяет файл OAuth-клиента.
pub fn read_client_file(path: &Path) -> anyhow::Result<OAuthClient> {
    let mut file =
        fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut text = Zeroizing::new(String::new());
    file.by_ref()
        .take(MAX_CLIENT_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("cannot read {}", path.display()))?;
    OAuthClient::parse_client_file(&text).map_err(|err| anyhow!("{}: {err}", path.display()))
}

/// Что пришло на loopback-адрес с правильным `state`.
enum Callback {
    Code(Zeroizing<String>),
    /// Google вернул ошибку (`access_denied` и т. п.).
    Denied(String),
}

/// Входит под Google-аккаунтом пользователя: возвращает запись для хранилища и первый
/// access token. Ничего не сохраняет.
pub async fn sign_in(
    ui: &mut dyn Ui,
    options: &OAuthLoginOptions<'_>,
) -> anyhow::Result<UserGrant> {
    let client = read_client_file(options.client_file)?;
    let scopes = requested_scopes(options.extra_scopes)?;
    let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
    if !ui.is_interactive() {
        bail!(
            "signing in with a Google account needs a terminal and a browser; run `auth login \
             --oauth-client` in a terminal without --silent"
        );
    }
    ui.say(&format!(
        "OAuth client: {}{}.",
        client.masked_client_id(),
        client
            .project_id()
            .map(|p| format!(" (project {p})"))
            .unwrap_or_default()
    ));

    let endpoints = options.endpoints.oauth()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("cannot listen on a loopback port for the Google sign-in")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/");
    let pkce = Pkce::generate()?;
    let state = random_state()?;
    let url = authorization_url(
        &client,
        &endpoints,
        &redirect_uri,
        &scope_refs,
        &pkce,
        &state,
    );

    let (tx, mut rx) = mpsc::channel(1);
    let server = tokio::spawn(serve_loopback(listener, state.clone(), tx));

    let code = wait_for_code(ui, options, url.as_str(), &state, &mut rx).await;
    server.abort();
    let code = code?;

    ui.say("Exchanging the authorization code for tokens...");
    let grant = exchange_code(
        &client,
        &endpoints,
        &code,
        &pkce,
        &redirect_uri,
        &scope_refs,
    )
    .await
    .map_err(|err| anyhow!("{err}"))?;
    let missing = grant.credential.missing_scopes(&scope_refs);
    if !missing.is_empty() {
        bail!(
            "Google did not grant access to {}. On the consent page allow all the requested \
             access (select every checkbox) and sign in again; nothing was saved",
            missing.join(", ")
        );
    }
    ui.say(&format!(
        "Signed in; granted scopes: {}.",
        short_scopes(grant.credential.scopes())
    ));
    Ok(grant)
}

/// Области без общего префикса, через запятую: для вывода.
pub fn short_scopes(scopes: &[String]) -> String {
    scopes
        .iter()
        .map(|s| s.strip_prefix(SCOPE_PREFIX).unwrap_or(s))
        .collect::<Vec<_>>()
        .join(", ")
}

async fn wait_for_code(
    ui: &mut dyn Ui,
    options: &OAuthLoginOptions<'_>,
    url: &str,
    state: &str,
    rx: &mut mpsc::Receiver<Callback>,
) -> anyhow::Result<Zeroizing<String>> {
    let mut paste = true;
    match options.browser {
        BrowserDecision::Open => match ui.open_url(url) {
            Ok(()) => {
                ui.say("Opened the Google sign-in page in your browser. If it did not open, open this link:");
                ui.say(url);
                paste = false;
            }
            Err(err) => ui.say(&format!(
                "Could not open a browser ({err}). Open this link in a browser:"
            )),
        },
        BrowserDecision::Skip(reason) => {
            let why = match reason {
                SkipReason::Flag => "--no-browser",
                SkipReason::Ssh => "this is an SSH session",
                SkipReason::NoDisplay => "there is no graphical session",
            };
            ui.say(&format!(
                "Not opening a browser ({why}). Open this link in a browser on any device:"
            ));
        }
    }
    if !paste {
        ui.say(&format!(
            "Waiting for the sign-in in the browser (up to {} minutes)...",
            options.timeout.as_secs() / 60
        ));
        let callback = tokio::time::timeout(options.timeout, rx.recv())
            .await
            .map_err(|_| anyhow!("timed out waiting for the Google sign-in; nothing was saved"))?;
        return callback_code(callback);
    }

    ui.say(url);
    ui.say(
        "Sign in and allow access. The browser then goes to an http://127.0.0.1 address. On \
         this machine the sign-in finishes by itself; on another device that page does not \
         load: copy its full address from the address bar and paste it here.",
    );
    let answer = Zeroizing::new(
        ui.ask("Address from the browser (or press Enter when the page says you are signed in): ")
            .context("cannot read the answer")?,
    );
    if answer.trim().is_empty() {
        let callback = tokio::time::timeout(AFTER_ENTER_TIMEOUT, rx.recv())
            .await
            .map_err(|_| {
                anyhow!(
                    "the browser did not return to this machine; run the command again and \
                     paste the address from the browser"
                )
            })?;
        return callback_code(callback);
    }
    parse_pasted(&answer, state)
}

fn callback_code(callback: Option<Callback>) -> anyhow::Result<Zeroizing<String>> {
    match callback {
        Some(Callback::Code(code)) => Ok(code),
        Some(Callback::Denied(error)) => Err(denied(&error)),
        None => Err(anyhow!("the loopback listener stopped before the sign-in")),
    }
}

fn denied(error: &str) -> anyhow::Error {
    anyhow!(
        "Google did not grant access ({error}). If the consent screen of the OAuth client is in \
         Testing mode, add your Google account to its test users; nothing was saved"
    )
}

/// Код из адреса, который пользователь скопировал из браузера, или сам код.
fn parse_pasted(answer: &str, state: &str) -> anyhow::Result<Zeroizing<String>> {
    let text = answer.trim();
    let query = match text.split_once('?') {
        Some((_, query)) => Some(query),
        None if text.contains("code=") || text.contains("error=") => Some(text),
        None => None,
    };
    let Some(query) = query else {
        return checked_code(text);
    };
    let query = query.split('#').next().unwrap_or_default();
    let mut code = None;
    let mut got_state = None;
    let mut error = None;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match name.as_ref() {
            "code" => code = Some(Zeroizing::new(value.into_owned())),
            "state" => got_state = Some(value.into_owned()),
            "error" => error = Some(safe_error(&value)),
            _ => {}
        }
    }
    if got_state.as_deref() != Some(state) {
        bail!(
            "the pasted address is not from this sign-in (the state does not match); paste the \
             address the browser showed after this sign-in"
        );
    }
    if let Some(error) = error {
        return Err(denied(&error));
    }
    match code {
        Some(code) => checked_code(&code),
        None => bail!("the pasted address has no authorization code"),
    }
}

fn checked_code(code: &str) -> anyhow::Result<Zeroizing<String>> {
    let code = code.trim();
    if code.is_empty() || code.len() > 1024 || !code.chars().all(|c| c.is_ascii_graphic()) {
        bail!("this is not an authorization code or an address from the browser");
    }
    Ok(Zeroizing::new(code.to_owned()))
}

/// Код ошибки OAuth для вывода: только короткий идентификатор.
fn safe_error(value: &str) -> String {
    if !value.is_empty()
        && value.len() <= 64
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        value.to_owned()
    } else {
        "error".to_owned()
    }
}

/// Принимает запросы браузера на loopback-адрес, пока не придёт ответ с правильным `state`.
async fn serve_loopback(listener: TcpListener, state: String, tx: mpsc::Sender<Callback>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        if let Some(callback) = handle_request(stream, &state).await {
            let _ = tx.send(callback).await;
            return;
        }
    }
}

const PAGE_DONE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>play-console-mcp</title></head><body><h1>Signed in</h1><p>You can close this tab and return to the terminal.</p></body></html>";
const PAGE_DENIED: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>play-console-mcp</title></head><body><h1>Access was not granted</h1><p>Return to the terminal.</p></body></html>";
const PAGE_UNEXPECTED: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>play-console-mcp</title></head><body><h1>Unexpected request</h1><p>This address only receives the Google sign-in of play-console-mcp.</p></body></html>";

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Один запрос браузера. `Some` — ответ входа с правильным `state`.
async fn handle_request(mut stream: TcpStream, state: &str) -> Option<Callback> {
    let mut buf = Zeroizing::new(Vec::with_capacity(2048));
    let read = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let mut chunk = [0u8; 2048];
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return Some(());
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > MAX_REQUEST_BYTES {
                return Some(());
            }
        }
    })
    .await;
    if !matches!(read, Ok(Some(()))) {
        return None;
    }
    let head = String::from_utf8_lossy(&buf);
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let (method, target) = (parts.next(), parts.next());
    let Some(target) = target.filter(|_| method == Some("GET")) else {
        respond(&mut stream, "405 Method Not Allowed", PAGE_UNEXPECTED).await;
        return None;
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/" {
        respond(&mut stream, "404 Not Found", PAGE_UNEXPECTED).await;
        return None;
    }
    let mut code = None;
    let mut got_state = None;
    let mut error = None;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match name.as_ref() {
            "code" => code = Some(Zeroizing::new(value.into_owned())),
            "state" => got_state = Some(value.into_owned()),
            "error" => error = Some(safe_error(&value)),
            _ => {}
        }
    }
    if got_state.as_deref() != Some(state) {
        respond(&mut stream, "400 Bad Request", PAGE_UNEXPECTED).await;
        return None;
    }
    if let Some(error) = error {
        respond(&mut stream, "200 OK", PAGE_DENIED).await;
        return Some(Callback::Denied(error));
    }
    match code.and_then(|code| checked_code(&code).ok()) {
        Some(code) => {
            respond(&mut stream, "200 OK", PAGE_DONE).await;
            Some(Callback::Code(code))
        }
        None => {
            respond(&mut stream, "400 Bad Request", PAGE_UNEXPECTED).await;
            None
        }
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// Адрес страницы согласия из вывода входа.
    pub fn consent_url(output: &[String]) -> url::Url {
        let line = output
            .iter()
            .find(|line| line.contains("/auth?"))
            .expect("the consent URL is printed");
        url::Url::parse(line.trim()).unwrap()
    }

    /// Параметр адреса.
    pub fn param(url: &url::Url, name: &str) -> String {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default()
    }

    /// Запрос «браузера» на loopback-адрес; возвращает строку статуса ответа.
    pub async fn browser_get(url: &str) -> String {
        let parsed = url::Url::parse(url).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", parsed.port().unwrap()))
            .await
            .unwrap();
        let target = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_owned(),
        };
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response.lines().next().unwrap_or_default().to_owned()
    }

    /// Ui без браузера: на первый вопрос вставляет адрес, на который Google вернул бы код
    /// (`state` — из напечатанной ссылки), остальные ответы — из сценария.
    pub struct PasteUi(pub crate::ui::testing::ScriptedUi);

    impl Ui for PasteUi {
        fn say(&mut self, line: &str) {
            self.0.say(line);
        }
        fn ask(&mut self, prompt: &str) -> std::io::Result<String> {
            if self.0.questions.iter().any(|q| q.starts_with("Address")) {
                return self.0.ask(prompt);
            }
            self.0.questions.push(prompt.to_owned());
            let consent = consent_url(&self.0.output);
            Ok(format!(
                "  http://127.0.0.1:1/?state={}&code=test-code&scope=x  ",
                param(&consent, "state")
            ))
        }
        fn confirm(&mut self, q: &str, d: bool) -> std::io::Result<bool> {
            self.0.confirm(q, d)
        }
        fn is_interactive(&self) -> bool {
            true
        }
        fn open_url(&mut self, _: &str) -> std::io::Result<()> {
            panic!("the browser must not be opened");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::testing::*;
    use super::*;
    use crate::testing::oauth_client_file;
    use crate::ui::testing::ScriptedUi;

    async fn token_server(scope: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=test-code"))
            .and(body_string_contains("code_verifier="))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.login-token",
                "expires_in": 3599,
                "refresh_token": "test-refresh-from-login",
                "scope": scope,
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        server
    }

    fn client_file(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("client_secret_test.json");
        fs::write(&path, oauth_client_file()).unwrap();
        path
    }

    fn options<'a>(
        file: &'a Path,
        extra: &'a [String],
        browser: BrowserDecision,
        server: &MockServer,
    ) -> OAuthLoginOptions<'a> {
        OAuthLoginOptions {
            client_file: file,
            extra_scopes: extra,
            browser,
            endpoints: TokenEndpoints {
                token_url: Some(format!("{}/token", server.uri())),
                revoke_url: Some(format!("{}/revoke", server.uri())),
                auth_url: Some(format!("{}/auth", server.uri())),
            },
            timeout: Duration::from_secs(20),
        }
    }

    /// Ui, который «открывает браузер»: в фоне проходит вход и запрашивает loopback-адрес.
    struct BrowserUi {
        inner: ScriptedUi,
        statuses: Arc<Mutex<Vec<String>>>,
    }

    impl Ui for BrowserUi {
        fn say(&mut self, line: &str) {
            self.inner.say(line);
        }
        fn ask(&mut self, prompt: &str) -> std::io::Result<String> {
            self.inner.ask(prompt)
        }
        fn confirm(&mut self, question: &str, default: bool) -> std::io::Result<bool> {
            self.inner.confirm(question, default)
        }
        fn is_interactive(&self) -> bool {
            true
        }
        fn open_url(&mut self, url: &str) -> std::io::Result<()> {
            self.inner.opened.push(url.to_owned());
            let consent = url::Url::parse(url).unwrap();
            let redirect = param(&consent, "redirect_uri");
            let state = param(&consent, "state");
            let statuses = Arc::clone(&self.statuses);
            tokio::spawn(async move {
                // Чужие запросы не прерывают вход.
                let favicon = browser_get(&format!("{redirect}favicon.ico")).await;
                let forged = browser_get(&format!("{redirect}?state=other&code=evil")).await;
                let done = browser_get(&format!("{redirect}?state={state}&code=test-code")).await;
                statuses.lock().unwrap().extend([favicon, forged, done]);
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn signs_in_through_the_loopback_redirect() {
        let server = token_server(&SCOPES.join(" ")).await;
        let dir = tempfile::tempdir().unwrap();
        let file = client_file(dir.path());
        let mut ui = BrowserUi {
            inner: ScriptedUi::default(),
            statuses: Arc::default(),
        };
        let grant = sign_in(
            &mut ui,
            &options(&file, &[], BrowserDecision::Open, &server),
        )
        .await
        .unwrap();
        assert_eq!(grant.token.token.expose(), "ya29.login-token");
        assert_eq!(grant.credential.scopes(), SCOPES);
        let statuses = ui.statuses.lock().unwrap().clone();
        assert_eq!(
            statuses,
            [
                "HTTP/1.1 404 Not Found",
                "HTTP/1.1 400 Bad Request",
                "HTTP/1.1 200 OK"
            ]
        );
        let consent = url::Url::parse(&ui.inner.opened[0]).unwrap();
        assert!(param(&consent, "redirect_uri").starts_with("http://127.0.0.1:"));
        assert_eq!(param(&consent, "code_challenge_method"), "S256");
        let out = ui.inner.text();
        assert!(
            out.contains("Signed in; granted scopes: androidpublisher"),
            "{out}"
        );
        assert!(!out.contains("test-refresh-from-login"), "{out}");
        assert!(!out.contains("test-client-secret"), "{out}");
        assert!(ui.inner.questions.is_empty());
    }

    #[tokio::test]
    async fn signs_in_with_a_pasted_address_without_a_browser() {
        let cloud = format!("{SCOPE_PREFIX}cloud-platform");
        let granted = format!("{} {cloud}", SCOPES.join(" "));
        let server = token_server(&granted).await;
        let dir = tempfile::tempdir().unwrap();
        let file = client_file(dir.path());
        let extra = vec![cloud.clone()];
        let opts = options(
            &file,
            &extra,
            BrowserDecision::Skip(SkipReason::Ssh),
            &server,
        );

        // Ответ (вставленный адрес) зависит от state, который печатается до вопроса.
        let mut ui = PasteUi(ScriptedUi::default());
        let grant = sign_in(&mut ui, &opts).await.unwrap();
        assert!(grant.credential.scopes().contains(&cloud));
        assert!(param(&consent_url(&ui.0.output), "scope").contains("cloud-platform"));
        assert!(
            ui.0.text().contains("this is an SSH session"),
            "{}",
            ui.0.text()
        );
        assert_eq!(ui.0.questions.len(), 1);
    }

    #[tokio::test]
    async fn refuses_partial_consent_and_foreign_addresses() {
        // Пользователь снял галочку: выдана только одна область.
        let server = token_server(SCOPES[0]).await;
        let dir = tempfile::tempdir().unwrap();
        let file = client_file(dir.path());
        let mut ui = BrowserUi {
            inner: ScriptedUi::default(),
            statuses: Arc::default(),
        };
        let err = sign_in(
            &mut ui,
            &options(&file, &[], BrowserDecision::Open, &server),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("did not grant access to"), "{err}");
        assert!(err.contains("playdeveloperreporting"), "{err}");

        assert!(parse_pasted("http://127.0.0.1:1/?state=x&code=c", "y").is_err());
        let err = parse_pasted("http://127.0.0.1:1/?state=s&error=access_denied", "s")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("access_denied") && err.contains("test users"),
            "{err}"
        );
        assert_eq!(
            parse_pasted("4/0Abc-def", "s").unwrap().as_str(),
            "4/0Abc-def"
        );
        assert!(parse_pasted("two words", "s").is_err());
    }

    #[tokio::test]
    async fn needs_a_terminal_and_valid_inputs() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let file = client_file(dir.path());
        let mut ui = crate::ui::SilentUi;
        let err = sign_in(
            &mut ui,
            &options(&file, &[], BrowserDecision::Open, &server),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("needs a terminal"), "{err}");

        let bad = dir.path().join("web.json");
        fs::write(&bad, json!({"web": {}}).to_string()).unwrap();
        let mut ui = ScriptedUi::answering(&[]);
        let err = sign_in(&mut ui, &options(&bad, &[], BrowserDecision::Open, &server))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Desktop app"), "{err}");

        assert!(requested_scopes(&["cloud-platform".into()]).is_err());
        let scopes = requested_scopes(&[SCOPES[0].into()]).unwrap();
        assert_eq!(scopes.len(), SCOPES.len());
    }
}
