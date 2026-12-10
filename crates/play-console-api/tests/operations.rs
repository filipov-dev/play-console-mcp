//! Инварианты таблиц операций, сгенерированных `build.rs`, и снапшоты характерных операций.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use play_console_api::spec::{
    AccessLevel, BodyKind, ExclusionReason, OperationDef, ParamLocation, ParamType, ResponseKind,
    apis, excluded_operations, find, find_api, find_excluded, find_toolset, operations, toolsets,
};
use serde_json::{Value, json};

/// Наборы инструментов — ровно эти, в этом порядке.
const TOOLSETS: [&str; 15] = [
    "apps",
    "releases",
    "listing",
    "reviews",
    "vitals",
    "products",
    "subscriptions",
    "purchases",
    "users",
    "distribution",
    "reports",
    "games",
    "app-stores",
    "firebase-distribution",
    "dev-verification",
];

const SNAPSHOTS: [&str; 7] = [
    "androidpublisher.v3.json",
    "playdeveloperreporting.v1beta1.json",
    "gamesConfiguration.v1configuration.json",
    "gamesManagement.v1management.json",
    "playcustomapp.v1.json",
    "firebaseappdistribution.v1.json",
    "androiddeveloperconsole.v1.json",
];

/// Методы снимков по `id`.
fn spec_methods() -> &'static BTreeMap<String, Value> {
    static METHODS: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    METHODS.get_or_init(|| {
        fn walk(resources: &Value, out: &mut BTreeMap<String, Value>) {
            let Some(resources) = resources.as_object() else {
                return;
            };
            for resource in resources.values() {
                if let Some(methods) = resource["methods"].as_object() {
                    for method in methods.values() {
                        out.insert(
                            method["id"].as_str().expect("id").to_owned(),
                            method.clone(),
                        );
                    }
                }
                walk(&resource["resources"], out);
            }
        }
        let mut out = BTreeMap::new();
        for file in SNAPSHOTS {
            let path = format!("{}/spec/{file}", env!("CARGO_MANIFEST_DIR"));
            let raw = std::fs::read_to_string(path).expect("снимок читается");
            let doc: Value = serde_json::from_str(&raw).expect("снимок — JSON");
            walk(&doc["resources"], &mut out);
        }
        out
    })
}

fn schema(op: &OperationDef) -> Value {
    serde_json::from_str(op.input_schema)
        .unwrap_or_else(|err| panic!("{}: input_schema не JSON: {err}", op.tool_name))
}

fn op(name: &str) -> &'static OperationDef {
    find(name).unwrap_or_else(|| panic!("нет операции {name}"))
}

fn by_id(id: &str) -> &'static OperationDef {
    operations()
        .iter()
        .find(|op| op.operation_id == id)
        .unwrap_or_else(|| panic!("метод {id} не зарегистрирован"))
}

#[test]
fn apis_match_snapshots() {
    let slugs: Vec<&str> = apis().iter().map(|api| api.slug).collect();
    assert_eq!(
        slugs,
        [
            "androidpublisher",
            "playdeveloperreporting",
            "gamesConfiguration",
            "gamesManagement",
            "playcustomapp",
            "firebaseappdistribution",
            "androiddeveloperconsole"
        ]
    );
    let publisher = find_api("androidpublisher").expect("androidpublisher");
    assert_eq!(publisher.version, "v3");
    assert_eq!(
        publisher.root_url,
        "https://androidpublisher.googleapis.com/"
    );
    assert!(!publisher.revision.is_empty());
    assert_eq!(
        find_api("playdeveloperreporting").map(|api| api.root_url),
        Some("https://playdeveloperreporting.googleapis.com/")
    );
    assert_eq!(
        find_api("firebaseappdistribution").map(|api| api.root_url),
        Some("https://firebaseappdistribution.googleapis.com/")
    );
    // Ручной снимок: Google не отдаёт discovery-документ без ключа.
    assert_eq!(
        find_api("androiddeveloperconsole").map(|api| api.root_url),
        Some("https://androiddeveloperconsole.googleapis.com/")
    );
}

#[test]
fn every_spec_method_is_kept_or_excluded() {
    let methods = spec_methods();
    assert_eq!(
        methods.len(),
        145 + 25 + 10 + 18 + 1 + 26 + 11,
        "число методов снимков"
    );
    assert_eq!(
        operations().len() + excluded_operations().len(),
        methods.len()
    );
    let kept: BTreeSet<&str> = operations().iter().map(|op| op.operation_id).collect();
    let excluded: BTreeSet<&str> = excluded_operations()
        .iter()
        .map(|op| op.operation_id)
        .collect();
    assert!(kept.is_disjoint(&excluded));
    let all: BTreeSet<&str> = kept.union(&excluded).copied().collect();
    let in_spec: BTreeSet<&str> = methods.keys().map(String::as_str).collect();
    assert_eq!(all, in_spec);

    for op in operations() {
        let raw = &methods[op.operation_id];
        assert_eq!(op.method.as_str(), raw["httpMethod"], "{}", op.tool_name);
        assert_eq!(
            op.path,
            format!("/{}", raw["path"].as_str().expect("path")),
            "{}",
            op.tool_name
        );
        assert_ne!(raw["deprecated"], true, "{}: устаревший", op.tool_name);
        assert!(
            op.summary.ends_with('.'),
            "{}: {}",
            op.tool_name,
            op.summary
        );
        assert!(find_api(op.api).is_some(), "{}", op.tool_name);
        assert!(
            op.operation_id.starts_with(&format!("{}.", op.api)),
            "{}",
            op.tool_name
        );
        let toolset = find_toolset(op.toolset).expect("набор");
        let resource = op
            .operation_id
            .rsplit_once('.')
            .map(|(resource, _)| resource)
            .expect("ресурс");
        assert!(
            toolset.resources.contains(&resource),
            "{}: ресурс {resource} не в наборе {}",
            op.tool_name,
            op.toolset
        );
        assert!(
            !op.scopes.is_empty(),
            "{}: нет областей OAuth",
            op.tool_name
        );
    }
    for ex in excluded_operations() {
        assert!(methods.contains_key(ex.operation_id));
        assert!(find_toolset(ex.toolset).is_some(), "{}", ex.operation_id);
        assert!(!ex.summary.is_empty(), "{}", ex.operation_id);
        assert!(
            !ex.alternative.is_empty(),
            "{}: нет замены",
            ex.operation_id
        );
        assert_eq!(
            find_excluded(ex.operation_id).map(|e| e.operation_id),
            Some(ex.operation_id)
        );
    }
    assert!(find_excluded("androidpublisher.reviews.list").is_none());
}

#[test]
fn deprecated_methods_are_excluded_with_replacements() {
    for (id, replacement) in [
        (
            "androidpublisher.monetization.subscriptions.archive",
            "deactivate_base_plan",
        ),
        (
            "androidpublisher.purchases.subscriptions.cancel",
            "cancel_subscription_purchase_v2",
        ),
        (
            "androidpublisher.purchases.subscriptions.defer",
            "defer_subscription_purchase_v2",
        ),
    ] {
        let ex = find_excluded(id).unwrap_or_else(|| panic!("{id} не исключён"));
        assert_eq!(ex.reason, ExclusionReason::Deprecated, "{id}");
        assert!(
            ex.alternative.contains(&format!("`{replacement}`")),
            "{id}: {}",
            ex.alternative
        );
        assert!(find(replacement).is_some(), "{replacement}");
    }
    // Всё, что discovery помечает устаревшим, исключено.
    for (id, raw) in spec_methods() {
        if raw["deprecated"] == true {
            assert_eq!(
                find_excluded(id).map(|ex| ex.reason),
                Some(ExclusionReason::Deprecated),
                "{id}"
            );
        }
    }
    let reset = find_excluded("gamesManagement.achievements.reset").expect("reset");
    assert_eq!(reset.reason, ExclusionReason::Overlay);
}

#[test]
fn tool_names_are_unique_sorted_and_valid() {
    let names: Vec<&str> = operations().iter().map(|op| op.tool_name).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "OPERATIONS отсортированы по имени");
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "имена уникальны");
    for name in names {
        assert!(name.len() <= 40, "{name}: длиннее 40 символов");
        assert!(
            name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{name}"
        );
        assert_eq!(find(name).map(|op| op.tool_name), Some(name));
    }
    let ids: Vec<&str> = excluded_operations()
        .iter()
        .map(|op| op.operation_id)
        .collect();
    let mut sorted_ids = ids.clone();
    sorted_ids.sort_unstable();
    assert_eq!(ids, sorted_ids, "EXCLUDED отсортированы по id");

    for (id, name) in [
        ("androidpublisher.edits.tracks.list", "list_edit_tracks"),
        ("androidpublisher.edits.tracks.update", "update_edit_track"),
        ("androidpublisher.reviews.reply", "reply_review"),
        (
            "playdeveloperreporting.vitals.crashrate.query",
            "query_crash_rate",
        ),
        (
            "androidpublisher.edits.bundles.upload",
            "upload_edit_bundle",
        ),
        ("androidpublisher.edits.insert", "create_edit"),
        ("androidpublisher.edits.commit", "commit_edit"),
    ] {
        assert_eq!(by_id(id).tool_name, name, "{id}");
    }
}

#[test]
fn toolsets_match_overlay() {
    let slugs: Vec<&str> = toolsets().iter().map(|t| t.slug).collect();
    assert_eq!(slugs, TOOLSETS);
    let defaults: Vec<&str> = toolsets()
        .iter()
        .filter(|t| t.default_enabled)
        .map(|t| t.slug)
        .collect();
    assert_eq!(defaults, ["apps", "releases", "reviews", "vitals"]);
    for toolset in toolsets() {
        assert!(!toolset.description.is_empty(), "{}", toolset.slug);
        let count = operations()
            .iter()
            .filter(|op| op.toolset == toolset.slug)
            .count();
        if toolset.slug == "reports" {
            // Только составные инструменты: отчёты из облачного хранилища.
            assert_eq!(count, 0);
            assert!(toolset.resources.is_empty());
        } else {
            assert!(count > 0, "{}: нет операций", toolset.slug);
        }
    }
    let by_id_toolset = |id: &str| by_id(id).toolset;
    assert_eq!(by_id_toolset("playdeveloperreporting.apps.search"), "apps");
    assert_eq!(
        by_id_toolset("playdeveloperreporting.apps.fetchReleaseFilterOptions"),
        "apps"
    );
    assert_eq!(
        by_id_toolset("androidpublisher.appstoreappsreview.uploadapk"),
        "app-stores"
    );
    assert_eq!(
        by_id_toolset("androidpublisher.appstorecatalog.recentupdateevents.list"),
        "app-stores"
    );
    assert_eq!(
        by_id_toolset("androidpublisher.edits.listings.patch"),
        "listing"
    );
    assert_eq!(
        by_id_toolset("androidpublisher.monetization.subscriptions.basePlans.activate"),
        "subscriptions"
    );
    // Firebase App Distribution — отдельный набор, не по умолчанию, только свой сервис.
    let firebase = find_toolset("firebase-distribution").expect("набор Firebase");
    assert!(!firebase.default_enabled);
    for op in operations().iter().filter(|op| op.toolset == firebase.slug) {
        assert_eq!(op.api, "firebaseappdistribution", "{}", op.tool_name);
        assert!(op.tool_name.contains("firebase"), "{}", op.tool_name);
        assert_eq!(
            op.scopes,
            ["https://www.googleapis.com/auth/cloud-platform"],
            "{}",
            op.tool_name
        );
    }

    // Android Developer Console — отдельный набор, не по умолчанию, только свой сервис
    // и своя область OAuth.
    let verification = find_toolset("dev-verification").expect("набор dev-verification");
    assert!(!verification.default_enabled);
    assert_eq!(
        operations()
            .iter()
            .filter(|op| op.toolset == verification.slug)
            .count(),
        11
    );
    for op in operations()
        .iter()
        .filter(|op| op.toolset == verification.slug)
    {
        assert_eq!(op.api, "androiddeveloperconsole", "{}", op.tool_name);
        assert!(!op.in_edit, "{}", op.tool_name);
        assert_eq!(
            op.scopes,
            ["https://www.googleapis.com/auth/androiddeveloperconsole"],
            "{}",
            op.tool_name
        );
    }
    assert_eq!(
        by_id("androiddeveloperconsole.developerAccounts.androidPackages.keys.verify")
            .media_upload
            .map(|upload| upload.simple_path),
        Some(
            "/upload/v1/developerAccounts/{developerAccount}/androidPackages/{androidPackage}/\
             keys/{certificateFingerprintSha256}:verify"
        )
    );
}

#[test]
fn access_levels() {
    for (id, level) in [
        ("androidpublisher.edits.commit", AccessLevel::Destructive),
        ("androidpublisher.reviews.reply", AccessLevel::Destructive),
        ("androidpublisher.edits.tracks.update", AccessLevel::Write),
        ("androidpublisher.reviews.list", AccessLevel::Read),
        ("androidpublisher.edits.insert", AccessLevel::Write),
        ("androidpublisher.edits.validate", AccessLevel::Read),
        ("androidpublisher.edits.delete", AccessLevel::Write),
        (
            "androidpublisher.edits.images.deleteall",
            AccessLevel::Write,
        ),
        ("androidpublisher.edits.bundles.upload", AccessLevel::Write),
        ("androidpublisher.orders.refund", AccessLevel::Destructive),
        (
            "androidpublisher.purchases.subscriptionsv2.revoke",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.purchases.products.consume",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.monetization.subscriptions.basePlans.activate",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.monetization.subscriptions.basePlans.migratePrices",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.monetization.subscriptions.patch",
            AccessLevel::Destructive,
        ),
        ("androidpublisher.users.create", AccessLevel::Destructive),
        ("androidpublisher.grants.patch", AccessLevel::Destructive),
        // Android Developer Console: регистрации не удаляются через API и идут
        // на проверку Google — все изменения destructive, чтение read.
        (
            "androiddeveloperconsole.developerAccounts.get",
            AccessLevel::Read,
        ),
        (
            "androiddeveloperconsole.developerAccounts.list",
            AccessLevel::Read,
        ),
        (
            "androiddeveloperconsole.developerAccounts.androidPackages.getRegistrationPolicy",
            AccessLevel::Read,
        ),
        (
            "androiddeveloperconsole.developerAccounts.androidPackages.create",
            AccessLevel::Destructive,
        ),
        (
            "androiddeveloperconsole.developerAccounts.androidPackages.keys.create",
            AccessLevel::Destructive,
        ),
        (
            "androiddeveloperconsole.developerAccounts.androidPackages.keys.verify",
            AccessLevel::Destructive,
        ),
        (
            "androiddeveloperconsole.developerAccounts.androidPackages.keys.justifyRegistration",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.apprecovery.deploy",
            AccessLevel::Destructive,
        ),
        ("androidpublisher.apprecovery.create", AccessLevel::Write),
        (
            "androidpublisher.appsigning.rotateAppSigningKey",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.applications.dataSafety",
            AccessLevel::Destructive,
        ),
        (
            "androidpublisher.monetization.convertRegionPrices",
            AccessLevel::Read,
        ),
        (
            "playdeveloperreporting.vitals.crashrate.query",
            AccessLevel::Read,
        ),
        ("gamesManagement.players.unhide", AccessLevel::Write),
        (
            "gamesConfiguration.achievementConfigurations.delete",
            AccessLevel::Destructive,
        ),
        // Firebase App Distribution: письма тестировщикам и удаление — уровень удаления,
        // группы и заметки к релизу — запись, ожидание операции — чтение.
        (
            "firebaseappdistribution.projects.apps.releases.distribute",
            AccessLevel::Destructive,
        ),
        (
            "firebaseappdistribution.projects.testers.batchRemove",
            AccessLevel::Destructive,
        ),
        (
            "firebaseappdistribution.projects.apps.releases.batchDelete",
            AccessLevel::Destructive,
        ),
        (
            "firebaseappdistribution.projects.groups.delete",
            AccessLevel::Destructive,
        ),
        (
            "firebaseappdistribution.projects.apps.releases.patch",
            AccessLevel::Write,
        ),
        (
            "firebaseappdistribution.projects.groups.batchJoin",
            AccessLevel::Write,
        ),
        (
            "firebaseappdistribution.projects.testers.batchAdd",
            AccessLevel::Write,
        ),
        (
            "firebaseappdistribution.projects.apps.releases.operations.wait",
            AccessLevel::Read,
        ),
        (
            "firebaseappdistribution.projects.apps.releases.list",
            AccessLevel::Read,
        ),
    ] {
        assert_eq!(by_id(id).access, level, "{id}");
    }
    // Исключения из правила по HTTP-методу объясняются агенту в описании.
    for op in operations() {
        let default = match op.method.as_str() {
            "GET" => AccessLevel::Read,
            "DELETE" => AccessLevel::Destructive,
            _ => AccessLevel::Write,
        };
        if op.access != default {
            let marker = match op.access {
                AccessLevel::Read => "Read-only: ",
                AccessLevel::Write => "Write: ",
                AccessLevel::Destructive => "Destructive: ",
            };
            assert!(
                op.description.contains(marker),
                "{}: нет причины уровня",
                op.tool_name
            );
        }
    }
    // Все GET — чтение, все DELETE вне edit — удаление.
    for op in operations() {
        if op.method.as_str() == "GET" {
            assert_eq!(op.access, AccessLevel::Read, "{}", op.tool_name);
        }
        if op.method.as_str() == "DELETE" && !op.in_edit && op.api != "gamesManagement" {
            assert_eq!(op.access, AccessLevel::Destructive, "{}", op.tool_name);
        }
    }
}

#[test]
fn input_schemas_are_strict_objects_with_all_params() {
    for op in operations() {
        let schema = schema(op);
        assert_eq!(schema["type"], "object", "{}", op.tool_name);
        assert_eq!(schema["additionalProperties"], false, "{}", op.tool_name);
        let properties = schema["properties"].as_object().expect("properties");
        let names: BTreeSet<&str> = properties.keys().map(String::as_str).collect();
        let params: BTreeSet<&str> = op.params.iter().map(|p| p.name).collect();
        assert_eq!(names, params, "{}", op.tool_name);
        let required: BTreeSet<&str> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for param in op.params {
            assert_eq!(
                required.contains(param.name),
                param.required,
                "{}.{}",
                op.tool_name,
                param.name
            );
            if param.location == ParamLocation::Path {
                assert!(param.required, "{}.{}", op.tool_name, param.name);
                assert!(
                    op.path.contains(&format!("{{{}}}", param.api_name))
                        || op.path.contains(&format!("{{+{}}}", param.api_name)),
                    "{}.{}",
                    op.tool_name,
                    param.name
                );
                assert_eq!(
                    param.reserved_expansion,
                    op.path.contains(&format!("{{+{}}}", param.api_name)),
                    "{}.{}",
                    op.tool_name,
                    param.name
                );
            }
            assert_eq!(
                param.repeated,
                param.value_type == ParamType::Array,
                "{}.{}",
                op.tool_name,
                param.name
            );
            let property = &properties[param.name];
            assert!(
                property["description"]
                    .as_str()
                    .is_some_and(|d| !d.is_empty()),
                "{}.{}",
                op.tool_name,
                param.name
            );
            assert!(!json_contains_key(property, "$ref"), "{}", op.tool_name);
        }
        let body: Vec<_> = op.params_in(ParamLocation::Body).collect();
        assert_eq!(
            body.len(),
            usize::from(op.body.is_some()),
            "{}",
            op.tool_name
        );
        if let Some(body) = body.first() {
            assert_eq!(body.name, "body");
            assert_eq!(body.value_type, ParamType::Object);
            assert_eq!(op.body, Some(BodyKind::Json));
        }
        assert_eq!(op.in_edit, op.path.contains("{editId}"), "{}", op.tool_name);
        assert_eq!(op.paginated, op.pagination.is_some(), "{}", op.tool_name);
    }
}

fn json_contains_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(key) || map.values().any(|v| json_contains_key(v, key))
        }
        Value::Array(items) => items.iter().any(|v| json_contains_key(v, key)),
        _ => false,
    }
}

#[test]
fn media_and_pagination() {
    let methods = spec_methods();
    for op in operations() {
        let raw = &methods[op.operation_id];
        assert_eq!(
            op.media_upload.is_some(),
            raw["supportsMediaUpload"] == true,
            "{}",
            op.tool_name
        );
        assert_eq!(
            op.media_download,
            raw["supportsMediaDownload"] == true,
            "{}",
            op.tool_name
        );
        assert_eq!(
            op.response == ResponseKind::Json,
            raw.get("response").is_some(),
            "{}",
            op.tool_name
        );
        if let Some(upload) = op.media_upload {
            assert!(
                upload.simple_path.starts_with("/upload/"),
                "{}",
                op.tool_name
            );
            assert!(upload.resumable_path.is_some(), "{}", op.tool_name);
            assert!(!upload.accept.is_empty(), "{}", op.tool_name);
        }
    }
    let downloads: BTreeSet<&str> = operations()
        .iter()
        .filter(|op| op.media_download)
        .map(|op| op.operation_id)
        .collect();
    assert_eq!(
        downloads,
        BTreeSet::from([
            "androidpublisher.generatedapks.download",
            "androidpublisher.systemapks.variants.download"
        ])
    );
    let bundle = op("upload_edit_bundle")
        .media_upload
        .expect("загрузка бандла");
    assert_eq!(bundle.max_size, Some(53_687_091_200));
    assert_eq!(
        bundle.resumable_path,
        Some(
            "/resumable/upload/androidpublisher/v3/applications/{packageName}/edits/{editId}/bundles"
        )
    );

    let page = |name: &str| {
        op(name)
            .pagination
            .map(|p| (p.request_param, p.response_field))
    };
    assert_eq!(page("list_users"), Some(("pageToken", "/nextPageToken")));
    assert_eq!(
        page("list_anomalies"),
        Some(("pageToken", "/nextPageToken"))
    );
    assert_eq!(
        page("list_reviews"),
        Some(("token", "/tokenPagination/nextPageToken"))
    );
    assert_eq!(page("get_review"), None);
    assert_eq!(
        page("list_firebase_releases"),
        Some(("pageToken", "/nextPageToken"))
    );

    // Загрузка релиза Firebase исключена из инструментов (её делает составной инструмент),
    // но описание загрузки остаётся в таблице исключённых.
    let upload = find_excluded("firebaseappdistribution.media.upload").expect("загрузка Firebase");
    let media = upload.media_upload.expect("описание загрузки");
    assert_eq!(media.simple_path, "/upload/v1/{+app}/releases:upload");
    assert_eq!(media.resumable_path, None);
    assert!(
        excluded_operations()
            .iter()
            .filter(|op| op.operation_id != upload.operation_id)
            .all(|op| op.media_upload.is_none())
    );
    assert_eq!(
        page("query_crash_rate"),
        None,
        "токен страницы — в теле запроса"
    );
}

/// Представление операции для снапшота: все поля плюс разобранная JSON Schema.
fn snapshot_view(op: &OperationDef) -> Value {
    let params: Vec<Value> = op
        .params
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "api_name": p.api_name,
                "location": format!("{:?}", p.location),
                "required": p.required,
                "value_type": format!("{:?}", p.value_type),
                "repeated": p.repeated,
                "reserved_expansion": p.reserved_expansion,
                "description": p.description,
            })
        })
        .collect();
    json!({
        "tool_name": op.tool_name,
        "operation_id": op.operation_id,
        "api": op.api,
        "toolset": op.toolset,
        "summary": op.summary,
        "description": op.description,
        "method": op.method.as_str(),
        "path": op.path,
        "access": op.access.as_str(),
        "params": params,
        "body": op.body.map(|kind| format!("{kind:?}")),
        "response": format!("{:?}", op.response),
        "media_upload": op.media_upload.map(|m| json!({
            "simple_path": m.simple_path,
            "resumable_path": m.resumable_path,
            "max_size": m.max_size,
            "accept": m.accept,
        })),
        "media_download": op.media_download,
        "paginated": op.paginated,
        "pagination": op.pagination.map(|p| json!({
            "request_param": p.request_param,
            "response_field": p.response_field,
        })),
        "in_edit": op.in_edit,
        "scopes": op.scopes,
        "input_schema": schema(op),
    })
}

macro_rules! snapshot {
    ($name:literal) => {
        insta::assert_json_snapshot!($name, snapshot_view(op($name)))
    };
}

#[test]
fn snapshot_upload_edit_bundle() {
    // Загрузка медиа (простая и resumable), работа внутри edit, устаревший параметр.
    snapshot!("upload_edit_bundle");
}

#[test]
fn snapshot_update_edit_track() {
    // Тело с вложенными релизами, PUT внутри edit.
    snapshot!("update_edit_track");
}

#[test]
fn snapshot_list_reviews() {
    // Старая выдача `token` → `tokenPagination.nextPageToken`.
    snapshot!("list_reviews");
}

#[test]
fn snapshot_query_crash_rate() {
    // Reporting API: путь `v1beta1/{+name}:query`, POST только на чтение.
    snapshot!("query_crash_rate");
}

#[test]
fn snapshot_patch_subscription() {
    // Большое тело с раскрытыми `$ref`, `updateMask`, `regionsVersion.version`.
    snapshot!("patch_subscription");
}
