//! Маскирование ключа сервисного аккаунта и токенов в потоковом выводе дочерней команды
//! (`key exec`).
//!
//! Образцы для поиска ([`needles_for_key`]):
//!
//! - JSON-ключ целиком (с завершающим переводом строки и без) и его base64;
//! - приватный ключ PEM целиком, его base64, каждая строка тела PEM, всё тело одной строкой
//!   (DER в base64) и PEM в JSON-экранировании (`\n` вместо переводов строк), как он
//!   выглядит внутри файла ключа;
//! - `client_email` и `private_key_id`.
//!
//! Так `cat "$GOOGLE_APPLICATION_CREDENTIALS"`, `grep private_key …`, вывод отдельных строк
//! и `base64 < …` показывают `***`. Строки `-----BEGIN/END PRIVATE KEY-----` сами по себе не
//! секрет и не маскируются.
//!
//! Кроме образцов маскируются access token Google: от префикса `ya29.` до конца символов
//! токена (буквы, цифры, `-`, `_`, `.`) — дочерняя команда получает их по ключу сама.
//!
//! Алгоритм ([`Masker`]):
//!
//! - Ищутся все вхождения всех образцов, в том числе перекрывающиеся. Пересекающиеся и
//!   соседние вхождения сливаются в одну область, и вся область заменяется одним [`MASK`]:
//!   так при перекрытии двух образцов не остаётся видимого «хвоста» ни одного из них.
//! - Вывод приходит кусками. Позиция в буфере «решена», если любой образец (или префикс
//!   токена), начинающийся в ней, либо целиком помещается в буфер, либо уже не совпадает.
//!   Нерешённый хвост (короче самого длинного образца и совпадает с началом какого-то
//!   образца) переносится в следующий кусок, поэтому значение, разрезанное границей кусков,
//!   всё равно маскируется. Хвост, который не может быть началом значения, выводится сразу:
//!   приглашения без перевода строки не задерживаются.
//! - Открытая область маски и «внутри токена» тоже переносятся между кусками: [`MASK`]
//!   выводится один раз, а токен, разрезанный границей кусков, скрывается целиком.
//!
//! Маскирование — страховка от случайной утечки, а не граница безопасности: ключ,
//! преобразованный дочерней командой (hex, другая разбивка на строки), не распознаётся.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use play_console_api::ServiceAccountKey;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Чем заменяется секрет в выводе.
pub const MASK: &[u8] = b"***";

/// Префиксы access token Google: после префикса скрываются все символы токена.
const TOKEN_PREFIXES: [&[u8]; 1] = [b"ya29."];

/// Образцы короче этого не маскируются: короткая строка совпадёт с чем угодно и испортит
/// вывод.
const MIN_MASK_LEN: usize = 4;

/// Минимальная длина отдельной строки тела PEM, которая маскируется сама по себе
/// (последняя строка тела бывает короткой).
const MIN_LINE_LEN: usize = 8;

/// Размер буфера чтения вывода дочерней команды.
const READ_BUF: usize = 8 * 1024;

/// Текст и его base64 (стандартный и URL-safe алфавиты без `=`, так base64 находится и
/// внутри более длинной строки, и с паддингом); то же без завершающих пробельных символов и
/// с одним переводом строки в конце (так текст лежит в файле).
fn with_base64(needles: &mut Vec<Vec<u8>>, value: &str) {
    let value = value.as_bytes();
    let trimmed = value.trim_ascii_end();
    let mut line = trimmed.to_vec();
    line.push(b'\n');
    for form in [value, trimmed, line.as_slice()] {
        needles.push(form.to_vec());
        needles.push(STANDARD_NO_PAD.encode(form).into_bytes());
        needles.push(URL_SAFE_NO_PAD.encode(form).into_bytes());
    }
}

/// Строки, которые нужно маскировать для ключа сервисного аккаунта (см. описание модуля).
pub fn needles_for_key(key: &ServiceAccountKey) -> Vec<Vec<u8>> {
    let mut needles = Vec::new();
    with_base64(&mut needles, key.expose_json());
    let pem = key.expose_private_key_pem();
    with_base64(&mut needles, pem);
    let body: Vec<&str> = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    for line in &body {
        if line.len() >= MIN_LINE_LEN {
            needles.push(line.as_bytes().to_vec());
        }
    }
    needles.push(body.concat().into_bytes());
    // PEM внутри JSON-файла: строка JSON без кавычек, с `\n` вместо переводов строк.
    if let Ok(escaped) = serde_json::to_string(pem) {
        let inner = escaped.trim_matches('"');
        needles.push(inner.as_bytes().to_vec());
        needles.push(inner.trim_end_matches("\\n").as_bytes().to_vec());
    }
    needles.push(key.client_email().as_str().as_bytes().to_vec());
    needles.push(key.private_key_id().as_str().as_bytes().to_vec());
    needles.retain(|needle| needle.len() >= MIN_MASK_LEN);
    needles.sort_unstable();
    needles.dedup();
    needles
}

/// Символ access token Google.
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// Потоковый маскировщик. Не `Clone`/`Debug`: внутри части ключа.
pub struct Masker {
    needles: Vec<Vec<u8>>,
    /// Байты, с которых начинается хотя бы один образец или префикс токена (быстрый пропуск
    /// остальных).
    starts: [bool; 256],
    max_len: usize,
    /// Нерешённый хвост предыдущего куска.
    carry: Vec<u8>,
    /// До какой позиции (относительно начала `carry`) байты уже скрыты открытой областью.
    masked_until: usize,
    /// Область маски открыта: [`MASK`] для неё уже выведен.
    region_open: bool,
    /// Идёт токен: следующие символы токена тоже скрываются.
    in_token: bool,
}

impl Masker {
    pub fn new(needles: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let needles: Vec<Vec<u8>> = needles.into_iter().filter(|n| !n.is_empty()).collect();
        let mut starts = [false; 256];
        for needle in needles.iter().map(Vec::as_slice).chain(TOKEN_PREFIXES) {
            if let Some(&first) = needle.first() {
                starts[usize::from(first)] = true;
            }
        }
        let max_len = needles
            .iter()
            .map(Vec::len)
            .chain(TOKEN_PREFIXES.iter().map(|p| p.len()))
            .max()
            .unwrap_or(0);
        Self {
            needles,
            starts,
            max_len,
            carry: Vec::new(),
            masked_until: 0,
            region_open: false,
            in_token: false,
        }
    }

    /// Обрабатывает очередной кусок; возвращает то, что уже можно вывести.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.process(chunk, false)
    }

    /// Конец потока: выводит остаток.
    pub fn finish(&mut self) -> Vec<u8> {
        self.process(&[], true)
    }

    fn open_region(&mut self, out: &mut Vec<u8>, until: usize) {
        if !self.region_open {
            out.extend_from_slice(MASK);
            self.region_open = true;
        }
        self.masked_until = self.masked_until.max(until);
    }

    fn process(&mut self, chunk: &[u8], eof: bool) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(chunk);
        let limit = if eof {
            buf.len()
        } else {
            self.decided_len(&buf)
        };

        let mut out = Vec::with_capacity(limit + MASK.len());
        for pos in 0..limit {
            let byte = buf[pos];
            if self.starts[usize::from(byte)] {
                let rest = &buf[pos..];
                let mut until = None;
                for needle in &self.needles {
                    if rest.starts_with(needle) {
                        until = until.max(Some(pos + needle.len()));
                    }
                }
                for prefix in TOKEN_PREFIXES {
                    if rest.starts_with(prefix) {
                        until = until.max(Some(pos + prefix.len()));
                        self.in_token = true;
                    }
                }
                if let Some(until) = until {
                    self.open_region(&mut out, until);
                }
            }
            if pos < self.masked_until {
                continue;
            }
            if self.in_token && is_token_byte(byte) {
                // Область маски остаётся открытой: токен скрывается одним `***`.
                continue;
            }
            self.in_token = false;
            self.region_open = false;
            out.push(byte);
        }

        if eof {
            self.masked_until = 0;
            self.region_open = false;
            self.in_token = false;
        } else {
            self.masked_until = self.masked_until.saturating_sub(limit);
            self.carry = buf.split_off(limit);
        }
        out
    }

    /// Длина решённой части буфера: первая позиция, с которой хвост буфера — собственный
    /// префикс какого-то образца или префикса токена (дальше без следующего куска решить
    /// нельзя).
    fn decided_len(&self, buf: &[u8]) -> usize {
        let from = buf.len().saturating_sub(self.max_len.saturating_sub(1));
        (from..buf.len())
            .find(|&pos| {
                let tail = &buf[pos..];
                self.needles
                    .iter()
                    .map(Vec::as_slice)
                    .chain(TOKEN_PREFIXES)
                    .any(|needle| needle.len() > tail.len() && needle.starts_with(tail))
            })
            .unwrap_or(buf.len())
    }
}

/// Копирует поток `reader` в `writer`, маскируя значения. Ошибка записи (например, закрытый
/// канал у `| head`) прекращает копирование: `reader` закрывается, как в обычном конвейере.
pub async fn pump<R, W>(mut reader: R, mut writer: W, mut masker: Masker) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; READ_BUF];
    loop {
        let read = reader.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        let out = masker.push(&buf[..read]);
        if !out.is_empty() {
            writer.write_all(&out).await?;
            writer.flush().await?;
        }
    }
    let out = masker.finish();
    writer.write_all(&out).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::testing::generated_key;

    fn masker(values: &[&str]) -> Masker {
        Masker::new(values.iter().map(|v| v.as_bytes().to_vec()))
    }

    /// Прогоняет текст кусками заданного размера.
    fn run(masker: &mut Masker, text: &str, chunk: usize) -> String {
        let mut out = Vec::new();
        for part in text.as_bytes().chunks(chunk) {
            out.extend(masker.push(part));
        }
        out.extend(masker.finish());
        String::from_utf8(out).unwrap()
    }

    /// Результат должен совпадать при любом разбиении на куски.
    fn all_chunkings(make: impl Fn() -> Masker, text: &str) -> String {
        let whole = run(&mut make(), text, text.len().max(1));
        for size in 1..=text.len().max(1) {
            assert_eq!(run(&mut make(), text, size), whole, "chunk size {size}");
        }
        whole
    }

    #[test]
    fn masks_single_value() {
        assert_eq!(
            all_chunkings(
                || masker(&["s3cret-value"]),
                "token=s3cret-value; again s3cret-value\n"
            ),
            "token=***; again ***\n"
        );
    }

    #[test]
    fn masks_value_split_across_chunks() {
        let mut m = masker(&["s3cret-value"]);
        let mut out = m.push(b"before s3cr");
        // Начало значения задержано, остальное выведено сразу.
        assert_eq!(out, b"before ");
        out.extend(m.push(b"et-val"));
        out.extend(m.push(b"ue after"));
        out.extend(m.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "before *** after");
    }

    #[test]
    fn does_not_hold_unrelated_tail() {
        let mut m = masker(&["s3cret-value"]);
        assert_eq!(m.push(b"Password: "), b"Password: ");
        assert_eq!(m.push(b"xyz"), b"xyz");
        // Хвост, похожий на начало значения, ждёт; на конце потока выводится как есть.
        assert_eq!(m.push(b" s3c"), b" ");
        assert_eq!(m.finish(), b"s3c");
    }

    #[test]
    fn masks_overlapping_values_as_one_region() {
        assert_eq!(
            all_chunkings(|| masker(&["abcdefgh", "efghijkl"]), "x abcdefghijkl y"),
            "x *** y"
        );
        assert_eq!(
            all_chunkings(
                || masker(&["pass", "password-long"]),
                "1 password-long 2 pass 3 passw"
            ),
            "1 *** 2 *** 3 ***w"
        );
        assert_eq!(all_chunkings(|| masker(&["abcd"]), "abcdabcd!"), "***!");
    }

    #[test]
    fn masks_access_tokens() {
        let token = ["ya29", "a0AfB_byC-1x.Zq9"].join(".");
        assert_eq!(
            all_chunkings(
                || Masker::new(Vec::new()),
                &format!("Authorization: Bearer {token}\n{{\"access_token\":\"{token}\"}}\n")
            ),
            "Authorization: Bearer ***\n{\"access_token\":\"***\"}\n"
        );
        // Похожее начало без точки — не токен.
        assert_eq!(
            all_chunkings(|| Masker::new(Vec::new()), "ya29 is fine; ya2"),
            "ya29 is fine; ya2"
        );
    }

    #[test]
    fn masks_every_form_of_the_key() {
        let key = generated_key("test-project");
        let json = key.expose_json().to_owned();
        let pem = key.expose_private_key_pem().to_owned();
        let masker = || Masker::new(needles_for_key(&key));
        let body: Vec<&str> = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        assert!(body.len() >= 2, "{pem}");

        // `cat` файла ключа.
        assert_eq!(run(&mut masker(), &format!("{json}\n"), 7), "***");
        // Строки файла ключа: `grep private_key`, `jq .client_email`.
        let value: Value = serde_json::from_str(&json).unwrap();
        let escaped = serde_json::to_string(&value["private_key"]).unwrap();
        assert_eq!(
            run(&mut masker(), &format!("\"private_key\": {escaped},\n"), 5),
            "\"private_key\": \"***\",\n"
        );
        assert_eq!(
            run(
                &mut masker(),
                "\"publisher@test-project.iam.gserviceaccount.com\"\n",
                3
            ),
            "\"***\"\n"
        );
        assert_eq!(
            run(
                &mut masker(),
                "kid=0123456789abcdef0123456789abcdef01234567\n",
                9
            ),
            "kid=***\n"
        );
        // PEM целиком, отдельная строка тела и тело одной строкой.
        assert_eq!(run(&mut masker(), &pem, 7), "***");
        assert_eq!(
            run(&mut masker(), &format!("line: {}\n", body[0]), 3),
            "line: ***\n"
        );
        assert_eq!(
            run(&mut masker(), &format!("der={}\n", body.concat()), 64),
            "der=***\n"
        );
        // base64 всего файла (`base64 < key.json`), с паддингом.
        let encoded = base64::engine::general_purpose::STANDARD.encode(&json);
        let out = run(&mut masker(), &encoded, 11);
        assert!(!out.contains(encoded.trim_end_matches('=')), "{out}");
        assert!(out.starts_with("***"), "{out}");
        // Заголовки PEM и поля без секретов остаются. Маркер собирается из частей:
        // gitleaks экспорта не должен принимать тест за ключ.
        let header_only = format!(
            "{}{}\n\"type\": \"service_account\"\n",
            "-----BEGIN PRIVATE", " KEY-----"
        );
        assert_eq!(run(&mut masker(), &header_only, 4), header_only);
    }

    #[test]
    fn passes_through_without_values() {
        let mut m = Masker::new(Vec::new());
        assert_eq!(m.push(b"plain"), b"plain");
        assert_eq!(m.finish(), b"");
    }

    #[test]
    fn handles_binary_output() {
        let value = [0xffu8, 0x00, 0x10, 0x80, 0x7f];
        let mut m = Masker::new([value.to_vec()]);
        let mut input = vec![1u8, 2];
        input.extend_from_slice(&value);
        input.push(3);
        let mut out = Vec::new();
        for byte in &input {
            out.extend(m.push(std::slice::from_ref(byte)));
        }
        out.extend(m.finish());
        assert_eq!(out, [1, 2, b'*', b'*', b'*', 3]);
    }

    #[tokio::test]
    async fn pump_masks_stream() {
        let input: &[u8] = b"line one s3cret-value\nline two\n";
        let mut output = Vec::new();
        pump(input, &mut output, masker(&["s3cret-value"]))
            .await
            .unwrap();
        assert_eq!(output, b"line one ***\nline two\n");
    }
}
