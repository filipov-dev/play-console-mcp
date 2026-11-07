//! Генератор операций: детерминизм (та же пара «снимки + дополнение» даёт тот же код,
//! и он совпадает с тем, что собрал `build.rs`), правила имён и ошибки согласования
//! дополнения со снимками.
//!
//! Тест подключает модули генератора из `build/` напрямую.

#[path = "../build/access.rs"]
mod access;
#[path = "../build/generate.rs"]
mod generate;
#[path = "../build/naming.rs"]
mod naming;
#[path = "../build/overlay.rs"]
mod overlay;
#[path = "../build/schema.rs"]
mod schema;

use std::sync::OnceLock;

use serde_json::Value;

const OVERLAY: &str = include_str!("../spec/overlay.toml");
const BUILT: &str = include_str!(concat!(env!("OUT_DIR"), "/operations.rs"));

fn docs() -> &'static [Value] {
    static DOCS: OnceLock<Vec<Value>> = OnceLock::new();
    DOCS.get_or_init(|| {
        overlay::parse(OVERLAY)
            .apis
            .iter()
            .map(|api| {
                let path = format!("{}/spec/{}", env!("CARGO_MANIFEST_DIR"), api.file);
                let raw = std::fs::read_to_string(&path).expect("снимок читается");
                serde_json::from_str(&raw).expect("снимок — JSON")
            })
            .collect()
    })
}

fn run(overlay_raw: &str) -> generate::Output {
    generate::generate(docs(), &overlay::parse(overlay_raw))
}

#[test]
fn generation_is_deterministic_and_matches_build() {
    let first = run(OVERLAY);
    let second = run(OVERLAY);
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    assert_eq!(
        first.code, second.code,
        "два прогона генератора различаются"
    );
    assert_eq!(
        first.report, second.report,
        "отчёты двух прогонов различаются"
    );
    assert_eq!(
        first.code, BUILT,
        "код build.rs отличается от прогона генератора"
    );
}

#[test]
fn generation_does_not_depend_on_key_order() {
    // Google отдаёт ключи discovery в случайном порядке: документ с переставленными
    // ключами даёт тот же код. Перестановка видна генератору, если у `serde_json`
    // включена фича `preserve_order` (её может включить любая зависимость); без неё
    // объекты и так упорядочены.
    fn reversed(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.reverse();
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k.clone(), reversed(v)))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(reversed).collect()),
            other => other.clone(),
        }
    }
    let shuffled: Vec<Value> = docs().iter().map(reversed).collect();
    let output = generate::generate(&shuffled, &overlay::parse(OVERLAY));
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.code, BUILT);
}

#[test]
fn naming_rules() {
    use naming::{Nouns, apply, singularize, to_snake_case};

    assert_eq!(to_snake_case("deviceTierConfigs"), "device_tier_configs");
    assert_eq!(to_snake_case("crashrate"), "crashrate");
    assert_eq!(singularize("anomalies"), "anomaly");
    assert_eq!(singularize("tracks"), "track");
    assert_eq!(singularize("address"), "address");

    let overlay = overlay::parse(OVERLAY);
    let nouns = Nouns::new(&overlay.naming);
    let name = |resource: &str, template: &str| {
        let (singular, plural) = nouns.forms(resource);
        apply(template, &singular, &plural)
    };
    assert_eq!(
        name("androidpublisher.edits.tracks", "update_{singular}"),
        "update_edit_track"
    );
    assert_eq!(
        name("androidpublisher.edits.tracks", "list_{plural}"),
        "list_edit_tracks"
    );
    assert_eq!(
        name("androidpublisher.reviews", "reply_{singular}"),
        "reply_review"
    );
    assert_eq!(
        name(
            "playdeveloperreporting.vitals.crashrate",
            "query_{singular}"
        ),
        "query_crash_rate"
    );
    // Пустое имя ресурса убирает сегмент из имён вложенных ресурсов.
    assert_eq!(
        name(
            "androidpublisher.monetization.subscriptions.basePlans",
            "activate_{singular}"
        ),
        "activate_base_plan"
    );
    assert_eq!(
        name(
            "androidpublisher.monetization.subscriptions",
            "list_{plural}"
        ),
        "list_subscriptions"
    );
    assert_eq!(
        name(
            "playdeveloperreporting.vitals.errors.issues",
            "search_{plural}"
        ),
        "search_error_issues"
    );
}

#[test]
fn summaries_are_first_sentences() {
    use naming::{first_sentence, rest_after_first_sentence};

    assert_eq!(first_sentence("Lists all reviews."), "Lists all reviews.");
    assert_eq!(
        first_sentence("Reads a single offer"),
        "Reads a single offer."
    );
    assert_eq!(
        first_sentence(
            "Deprecated: Use purchases.subscriptionsv2.cancel instead. Cancels a purchase."
        ),
        "Deprecated: Use purchases.subscriptionsv2.cancel instead."
    );
    assert_eq!(
        first_sentence("Size of the app, e.g. 26 MB. Second."),
        "Size of the app, e.g. 26 MB."
    );
    assert_eq!(
        rest_after_first_sentence("Commits an edit. It goes   live."),
        "It goes   live."
    );
    assert_eq!(rest_after_first_sentence("Single."), "");
}

/// Дополнение с заменой: `from` должен встречаться в нём ровно один раз.
fn patched(from: &str, to: &str) -> String {
    assert_eq!(OVERLAY.matches(from).count(), 1, "{from}");
    OVERLAY.replacen(from, to, 1)
}

fn errors_of(overlay_raw: &str) -> Vec<String> {
    let output = run(overlay_raw);
    assert!(output.code.is_empty(), "при ошибках код не выводится");
    assert!(!output.errors.is_empty(), "ожидались ошибки генератора");
    output.errors
}

#[test]
fn resource_without_toolset_is_an_error() {
    let errors = errors_of(&patched(
        "resources = [\"androidpublisher.reviews\"]",
        "resources = []",
    ));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("androidpublisher.reviews")
                && e.contains("не входит ни в один набор")),
        "{errors:?}"
    );
}

#[test]
fn duplicate_tool_name_is_an_error() {
    let errors = errors_of(&patched(
        "\"androidpublisher.monetization.convertRegionPrices\" = \"convert_region_prices\"",
        "\"androidpublisher.monetization.convertRegionPrices\" = \"list_reviews\"",
    ));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("имя инструмента list_reviews у")),
        "{errors:?}"
    );
}

#[test]
fn long_tool_name_is_an_error() {
    let long = "convert_region_prices_with_a_name_that_is_far_too_long";
    let errors = errors_of(&patched(
        "\"androidpublisher.monetization.convertRegionPrices\" = \"convert_region_prices\"",
        &format!("\"androidpublisher.monetization.convertRegionPrices\" = \"{long}\""),
    ));
    assert!(
        errors
            .iter()
            .any(|e| e.contains(long) && e.contains("длиннее 40")),
        "{errors:?}"
    );
}

#[test]
fn unknown_overlay_references_are_errors() {
    let errors = errors_of(&patched(
        "\"androidpublisher.monetization.convertRegionPrices\" = \"convert_region_prices\"",
        "\"androidpublisher.monetization.convertRegionPrices\" = \"convert_region_prices\"\n\
         \"androidpublisher.edits.missing\" = \"missing_method\"",
    ));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("[naming.overrides]")
                && e.contains("androidpublisher.edits.missing")),
        "{errors:?}"
    );

    let errors = errors_of(&patched(
        "resources = [\"androidpublisher.reviews\"]",
        "resources = [\"androidpublisher.reviews\", \"androidpublisher.ratings\"]",
    ));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("androidpublisher.ratings") && e.contains("нет в снимках")),
        "{errors:?}"
    );
}

#[test]
fn unknown_overlay_keys_are_rejected() {
    // Неизвестный ключ верхнего уровня роняет разбор (deny_unknown_fields).
    let broken = format!("{OVERLAY}\n[unknown_section]\nkey = 1\n");
    let result = std::panic::catch_unwind(|| overlay::parse(&broken));
    assert!(result.is_err());
}
