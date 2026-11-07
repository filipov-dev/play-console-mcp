//! Генерация таблиц операций из discovery-документов Google Play API.
//!
//! Вход — снимки discovery-документов `spec/*.json` (без правок, рядом SHA-256) и
//! файл-дополнение `spec/overlay.toml` (сервисы, наборы инструментов, имена, уровни
//! доступа, исключения). Результат — `$OUT_DIR/operations.rs` со статическими таблицами
//! `APIS`, `TOOLSETS`, `OPERATIONS` и `EXCLUDED`, которые подключает `src/spec.rs`.
//! Сеть не используется. Подробности:
//!
//! - `build/overlay.rs` — разбор файла-дополнения;
//! - `build/generate.rs` — разбор методов, параметров, тела, медиа и выдачи, проверки,
//!   вывод кода;
//! - `build/naming.rs` — имена инструментов и краткие описания;
//! - `build/access.rs` — уровни доступа;
//! - `build/schema.rs` — JSON Schema тела запроса с раскрытыми `$ref`.
//!
//! Если задана переменная `PLAY_CONSOLE_SPEC_REPORT`, в указанный файл пишется отчёт
//! (JSON): число операций по уровням и наборам, имена инструментов, исключённые методы,
//! размеры схем. Его читает `spec/update_spec.py`.

#[path = "build/access.rs"]
mod access;
#[path = "build/generate.rs"]
mod generate;
#[path = "build/naming.rs"]
mod naming;
#[path = "build/overlay.rs"]
mod overlay;
#[path = "build/schema.rs"]
mod schema;

use std::{env, fs, path::PathBuf};

const OVERLAY_PATH: &str = "spec/overlay.toml";
const REPORT_ENV: &str = "PLAY_CONSOLE_SPEC_REPORT";

fn main() {
    println!("cargo:rerun-if-changed=spec");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build");
    println!("cargo:rerun-if-env-changed={REPORT_ENV}");

    let overlay_raw =
        fs::read_to_string(OVERLAY_PATH).expect("не удалось прочитать файл-дополнение");
    let overlay = overlay::parse(&overlay_raw);
    let docs: Vec<serde_json::Value> = overlay
        .apis
        .iter()
        .map(|api| {
            let path = format!("spec/{}", api.file);
            let raw = fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("не удалось прочитать {path}: {err}"));
            check_checksum(&path, &raw);
            serde_json::from_str(&raw)
                .unwrap_or_else(|err| panic!("{path} не является корректным JSON: {err}"))
        })
        .collect();

    let output = generate::generate(&docs, &overlay);

    if let Some(path) = env::var_os(REPORT_ENV).filter(|path| !path.is_empty()) {
        fs::write(path, &output.report).expect("не удалось записать отчёт генератора");
    }
    if !output.errors.is_empty() {
        panic!(
            "снимки discovery и spec/overlay.toml не согласованы ({} ошибок):\n- {}",
            output.errors.len(),
            output.errors.join("\n- ")
        );
    }

    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR не задан")).join("operations.rs");
    fs::write(out, output.code).expect("не удалось записать сгенерированные операции");
}

/// Снимок не правится вручную: его SHA-256 должен совпадать с записанным скриптом
/// обновления (`spec/update_spec.py`) в `<снимок>.sha256`.
fn check_checksum(path: &str, raw: &str) {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let checksum_path = format!("{path}.sha256");
    let recorded = fs::read_to_string(&checksum_path)
        .unwrap_or_else(|err| panic!("не удалось прочитать {checksum_path}: {err}"));
    let recorded = recorded
        .split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("в {checksum_path} нет хеша"));
    let actual = Sha256::digest(raw.as_bytes())
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        });
    assert_eq!(
        actual, recorded,
        "SHA-256 {path} не совпадает с {checksum_path}: снимок меняется только скриптом spec/update_spec.py"
    );
}
