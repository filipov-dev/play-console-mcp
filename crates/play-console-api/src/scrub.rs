//! Вырезание секретов из текстов, которые исполнитель отдаёт наружу (ошибки API и сервера
//! токенов, текстовые ответы).
//!
//! Это защита в глубину: известные исполнителю токены вырезаются точным совпадением
//! ([`crate::executor::ApiClient::scrub_token`]), а здесь — секреты по виду, даже если они
//! исполнителю не известны:
//! - access token Google (`ya29.…`);
//! - значение после `Bearer `;
//! - JWT (`eyJ….eyJ….…`), например отражённое утверждение сервисного аккаунта;
//! - refresh token Google (`1//…`) и client secret OAuth-клиентов (`GOCSPX-…`);
//! - PEM-блоки приватных ключей, в том числе внутри JSON (с `\n` вместо переводов строк);
//! - адреса resumable-сессий загрузки (`…?upload_id=…`): адрес сессии сам даёт право
//!   загружать, он заменяется целиком.
//!
//! Полное вырезание секретов для ответов MCP (подписанные ссылки, адреса сессий загрузки,
//! JSON-ключи) — в ядре MCP-сервера.

/// Чем заменяется секрет.
pub const MASK: &str = "***";

/// Символы токенов OAuth и JWT (base64url, точки).
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '=')
}

/// Заменяет секреты по виду на [`MASK`].
pub fn scrub_secrets(text: &str) -> String {
    let text = scrub_pem_blocks(text);
    let text = scrub_after_prefix(&text, "ya29.", 8, true);
    let text = scrub_after_prefix(&text, "Bearer ", 8, false);
    let text = scrub_after_prefix(&text, "bearer ", 8, false);
    let text = scrub_after_prefix(&text, "1//", 20, false);
    let text = scrub_after_prefix(&text, "GOCSPX-", 10, false);
    let text = scrub_upload_sessions(&text);
    scrub_jwts(&text)
}

/// Символ адреса в тексте: не пробел, не кавычка и не скобка разметки.
fn is_url_char(c: char) -> bool {
    !(c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\'))
}

/// Заменяет адреса resumable-сессий загрузки: адрес с параметром `upload_id` — целиком
/// (от `http` до конца адреса), значение `upload_id=` вне адреса — только само значение.
fn scrub_upload_sessions(text: &str) -> String {
    const PARAM: &str = "upload_id=";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(PARAM) {
        let value_start = pos + PARAM.len();
        let after = &rest[value_start..];
        let value_len = after
            .char_indices()
            .find(|(_, c)| !is_url_char(*c) || matches!(c, '&' | '#'))
            .map_or(after.len(), |(i, _)| i);
        if value_len == 0 {
            out.push_str(&rest[..value_start]);
            rest = after;
            continue;
        }
        // Начало адреса: `http` в том же слове перед параметром.
        let head = &rest[..pos];
        let word_start = head
            .char_indices()
            .rev()
            .find(|(_, c)| !is_url_char(*c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let url_start = head[word_start..].find("http").map(|i| word_start + i);
        match url_start {
            Some(start) => {
                // Остаток адреса после значения (`&…`) — тоже часть сессии.
                let tail = &after[value_len..];
                let tail_len = tail
                    .char_indices()
                    .find(|(_, c)| !is_url_char(*c))
                    .map_or(tail.len(), |(i, _)| i);
                out.push_str(&rest[..start]);
                out.push_str(MASK);
                rest = &tail[tail_len..];
            }
            None => {
                out.push_str(&rest[..value_start]);
                out.push_str(MASK);
                rest = &after[value_len..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Заменяет токен после `prefix` (не короче `min` символов). `drop_prefix` — заменить и
/// сам префикс (он часть токена).
fn scrub_after_prefix(text: &str, prefix: &str, min: usize, drop_prefix: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(prefix) {
        let after = &rest[pos + prefix.len()..];
        let len = after
            .char_indices()
            .find(|(_, c)| !is_token_char(*c))
            .map_or(after.len(), |(i, _)| i);
        if len >= min {
            out.push_str(&rest[..pos]);
            if !drop_prefix {
                out.push_str(prefix);
            }
            out.push_str(MASK);
        } else {
            out.push_str(&rest[..pos + prefix.len() + len]);
        }
        rest = &after[len..];
    }
    out.push_str(rest);
    out
}

/// Заменяет JWT: три части base64url через точки, первые две начинаются с `eyJ`
/// (`{"` в base64).
fn scrub_jwts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("eyJ") {
        let candidate = &rest[pos..];
        let len = candidate
            .char_indices()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            .map_or(candidate.len(), |(i, _)| i);
        let token = &candidate[..len];
        let parts: Vec<&str> = token.split('.').collect();
        let looks_like_jwt = parts.len() == 3
            && parts[1].starts_with("eyJ")
            && parts.iter().all(|part| !part.is_empty());
        out.push_str(&rest[..pos]);
        if looks_like_jwt {
            out.push_str(MASK);
        } else {
            out.push_str(token);
        }
        rest = &candidate[len..];
    }
    out.push_str(rest);
    out
}

/// Заменяет PEM-блоки приватных ключей (`BEGIN … PRIVATE KEY` … `END … PRIVATE KEY`).
/// Незакрытый блок заменяется до конца текста.
fn scrub_pem_blocks(text: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    const TAIL: &str = "PRIVATE KEY-----";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(BEGIN) {
        let after = &rest[pos + BEGIN.len()..];
        // Заголовок блока: `BEGIN PRIVATE KEY-----`, `BEGIN RSA PRIVATE KEY-----` и т. п.
        let header_end = after.find("-----").map(|i| i + "-----".len());
        let is_private = header_end.is_some_and(|end| after[..end].ends_with(TAIL));
        let Some(header_end) = header_end.filter(|_| is_private) else {
            out.push_str(&rest[..pos + BEGIN.len()]);
            rest = after;
            continue;
        };
        out.push_str(&rest[..pos]);
        out.push_str(MASK);
        let body = &after[header_end..];
        rest = match body.find(END) {
            Some(end) => {
                let footer = &body[end + END.len()..];
                match footer.find(TAIL) {
                    Some(tail) => &footer[tail + TAIL.len()..],
                    None => "",
                }
            }
            None => "",
        };
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_google_tokens_and_bearer_values() {
        assert_eq!(
            scrub_secrets("token ya29.a0AfH6SMBx-abc_def.ghi rejected"),
            "token *** rejected"
        );
        assert_eq!(
            scrub_secrets("Authorization: Bearer abcdefgh12345678"),
            "Authorization: Bearer ***"
        );
        // Короткие значения — не токены.
        assert_eq!(
            scrub_secrets("ya29.x and Bearer abc"),
            "ya29.x and Bearer abc"
        );
    }

    #[test]
    fn scrubs_refresh_tokens_and_client_secrets() {
        let refresh = ["1//", "0gAbCdEfGhIjKlMnOpQrStUvWxYz"].concat();
        let secret = ["GOCSPX-", "AbCdEfGhIjKlMnOp"].concat();
        assert_eq!(
            scrub_secrets(&format!("refresh {refresh} secret {secret}.")),
            "refresh 1//*** secret GOCSPX-***"
        );
        // Короткие совпадения не трогаются.
        assert_eq!(scrub_secrets("path v1//x"), "path v1//x");
    }

    #[test]
    fn scrubs_jwts() {
        // Собран из частей, чтобы сканер секретов не принял тестовую строку за токен.
        let jwt = ["eyJhbGciOiJSUzI1NiJ9", "eyJpc3MiOiJ4In0", "c2lnbmF0dXJl"].join(".");
        assert_eq!(
            scrub_secrets(&format!("assertion={jwt}&x=1")),
            "assertion=***&x=1"
        );
        assert_eq!(scrub_secrets("eyJ only"), "eyJ only");
        assert_eq!(scrub_secrets("eyJa.b.c"), "eyJa.b.c");
    }

    #[test]
    fn scrubs_upload_session_urls() {
        let session = "https://androidpublisher.googleapis.com/resumable/upload/androidpublisher/v3/applications/com.example/edits/1/bundles?uploadType=resumable&upload_id=ADPycdtSESSION-01_x";
        assert_eq!(
            scrub_secrets(&format!("session {session} failed")),
            "session *** failed"
        );
        assert_eq!(
            scrub_secrets(&format!("{{\"location\":\"{session}&x=1\"}}")),
            "{\"location\":\"***\"}"
        );
        assert_eq!(
            scrub_secrets("upload_id=ADPycdtSESSION&other=1"),
            "upload_id=***&other=1"
        );
        assert_eq!(scrub_secrets("no upload_id= here"), "no upload_id= here");
        assert_eq!(
            scrub_secrets("https://example.com/a?b=1 upload"),
            "https://example.com/a?b=1 upload"
        );
    }

    #[test]
    fn scrubs_private_key_blocks() {
        let begin = concat!("-----", "BEGIN PRIVATE KEY-----");
        let end = concat!("-----", "END PRIVATE KEY-----");
        let text = format!("key: {begin}\\nMIIEabc\\nxyz\\n{end}\\n tail");
        assert_eq!(scrub_secrets(&text), "key: ***\\n tail");
        let rsa = format!(
            "{}\nAAAA\n{}",
            concat!("-----", "BEGIN RSA PRIVATE KEY-----"),
            concat!("-----", "END RSA PRIVATE KEY-----")
        );
        assert_eq!(scrub_secrets(&format!("[{rsa}]")), "[***]");
        assert_eq!(scrub_secrets(&format!("x {begin}\nAAAA")), "x ***");
        // Сертификаты не трогаются.
        let cert = concat!(
            "-----",
            "BEGIN CERTIFICATE-----\nAAAA\n-----",
            "END CERTIFICATE-----"
        );
        assert_eq!(scrub_secrets(cert), cert);
    }
}
