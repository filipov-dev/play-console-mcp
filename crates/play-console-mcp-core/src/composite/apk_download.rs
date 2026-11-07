//! Составной инструмент `apk_download`: APK, которые Google Play собрал и подписал из
//! загруженного app bundle (AAB), и системные APK.
//!
//! - Сгенерированные APK: `generatedapks.list` по `packageName` и `versionCode` даёт
//!   `downloadId` универсального APK, standalone-APK (по вариантам для старых устройств) и
//!   split-APK (по вариантам и модулям); `generatedapks.download` (`alt=media`) отдаёт файл.
//!   Вариант выбирается по `variant_id` или по описанию устройства (`device`).
//! - Системные APK (для образа системы): `systemapks.variants.list` и
//!   `systemapks.variants.download`. Создание варианта (`systemapks.variants.create`) —
//!   операция записи: инструмент её не выполняет (он уровня чтения), агент вызывает
//!   отдельный сгенерированный инструмент, который регистрируется только с `--allow-write`.
//!
//! Файлы скачиваются через [`play_console_api::ApiClient::download_to_file`]: потоково, с
//! лимитом, во временный файл и затем под итоговым именем без перезаписи. В ответе — пути,
//! размеры, SHA-256 и таргетинг; ссылок на скачивание в API нет, содержимое не отдаётся.

use std::path::PathBuf;

use play_console_api::executor::{
    ApiError, DEFAULT_MAX_DOWNLOAD_BYTES, DownloadedFile, ResponseBody,
};
use play_console_api::{AccessLevel, spec};
use serde_json::{Map, Value, json};

use super::common::{new_dir, new_file, optional_str, package_name, required_str};
use super::{CompositeTool, Context, ToolError, ToolFuture, ToolResult, endpoint};

#[cfg(test)]
mod tests;

/// Имя инструмента.
pub const NAME: &str = "apk_download";

const GENERATED_LIST: &str = "androidpublisher.generatedapks.list";
const GENERATED_DOWNLOAD: &str = "androidpublisher.generatedapks.download";
const SYSTEM_LIST: &str = "androidpublisher.systemapks.variants.list";
const SYSTEM_DOWNLOAD: &str = "androidpublisher.systemapks.variants.download";
const SYSTEM_CREATE: &str = "androidpublisher.systemapks.variants.create";

const KINDS: &[&str] = &["universal", "standalone", "split", "system"];

const DESCRIPTION: &str = "List or download the APKs that Google Play generated and signed \
from an uploaded Android App Bundle (AAB), for testing on a device or distribution outside \
Google Play. Needs package_name and version_code of a bundle uploaded to Play with Play App \
Signing. mode=list (default without save_to) shows what exists: per signing key the universal \
APK, standalone APKs (one per device variant, for devices without split support) and split \
APKs by variant and module, with targeting (minimum SDK, ABIs, screen densities); with \
kind=system it lists system APK variants. mode=download saves files and returns their paths, \
sizes and SHA-256: kind=universal (default) one APK that installs on every supported device; \
kind=standalone one standalone APK; kind=split all split APKs of one variant into the \
directory save_to (install them together, for example adb install-multiple; modules limits \
the modules); kind=system one system APK variant (variant_id, or the only one). Choose the \
standalone or split variant by variant_id from mode=list, or describe the device with device \
{sdk_version, abis, screen_density} and the best matching variant is used. save_to is a new \
file (a directory for kind=split, created if missing); existing files are not overwritten. This tool \
only reads: to create a system APK variant use the generated tool for systemapks variants \
create (write access, ask the user first), then download it here. APKs and download links are \
never returned in the response.";

/// Описание инструмента для реестра составных инструментов.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: NAME,
        toolset: "distribution",
        access: AccessLevel::Read,
        description: DESCRIPTION,
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["package_name", "version_code"],
        "properties": {
            "package_name": {
                "type": "string",
                "description": "Application id, for example com.example.app."
            },
            "version_code": {
                "type": ["integer", "string"],
                "description": "versionCode of the uploaded app bundle."
            },
            "mode": {
                "type": "string",
                "enum": ["list", "download"],
                "description": "list: show the generated APKs (or system variants with kind=system). download: save APK files to save_to. Default: download if save_to is given, otherwise list."
            },
            "kind": {
                "type": "string",
                "enum": KINDS,
                "description": "universal (default), standalone, split (all splits of one variant into a directory) or system (system APK variant)."
            },
            "variant_id": {
                "type": "integer",
                "description": "Variant to download (standalone, split, system), from mode=list. Default: chosen by device; for system the only variant."
            },
            "device": {
                "type": "object",
                "additionalProperties": false,
                "description": "standalone, split: device to choose the variant for.",
                "properties": {
                    "sdk_version": {"type": "integer", "description": "Android API level, for example 34."},
                    "abis": {"type": "array", "items": {"type": "string"}, "description": "Supported ABIs in order of preference, for example [\"arm64-v8a\", \"armeabi-v7a\"]."},
                    "screen_density": {"type": ["integer", "string"], "description": "Screen density in dpi (420) or an alias (XXHDPI)."}
                }
            },
            "modules": {
                "type": "array",
                "items": {"type": "string"},
                "description": "kind=split: modules to download (for example [\"base\"]). Default: all modules of the variant."
            },
            "certificate_sha256": {
                "type": "string",
                "description": "SHA-256 of the signing certificate, if the app has several signing keys (see mode=list). Default: the first one."
            },
            "save_to": {
                "type": "string",
                "description": "download: path of the new APK file (for example build/app-universal.apk), or for kind=split a directory (created if missing)."
            }
        }
    })
}

fn run<'a>(ctx: &'a Context, args: Value) -> ToolFuture<'a> {
    Box::pin(execute(ctx, args))
}

// ---------------------------------------------------------------------------------------
// Аргументы
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Universal,
    Standalone,
    Split,
    System,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Universal => "universal",
            Self::Standalone => "standalone",
            Self::Split => "split",
            Self::System => "system",
        }
    }
}

/// Устройство для выбора варианта.
#[derive(Debug, Default, Clone)]
struct Device {
    sdk: Option<u32>,
    /// Алиасы ABI в форме API (`ARM64_V8A`) по предпочтению.
    abis: Vec<String>,
    dpi: Option<u32>,
}

impl Device {
    fn parse(value: &Value) -> Result<Option<Self>, ToolError> {
        let object = match value {
            Value::Null => return Ok(None),
            Value::Object(object) => object,
            _ => return Err(ToolError::new("`device` must be an object")),
        };
        let mut device = Self::default();
        for (key, value) in object {
            match key.as_str() {
                "sdk_version" => {
                    device.sdk = Some(
                        value
                            .as_u64()
                            .filter(|v| (1..=1000).contains(v))
                            .ok_or_else(|| {
                                ToolError::new("device.sdk_version must be an API level like 34")
                            })? as u32,
                    );
                }
                "abis" => {
                    let items = value
                        .as_array()
                        .ok_or_else(|| ToolError::new("device.abis must be an array of strings"))?;
                    for item in items {
                        let abi = item.as_str().ok_or_else(|| {
                            ToolError::new("device.abis must be an array of strings")
                        })?;
                        device
                            .abis
                            .push(abi.trim().to_ascii_uppercase().replace('-', "_"));
                    }
                }
                "screen_density" => {
                    device.dpi = Some(
                        match value {
                            Value::Number(n) => n
                                .as_u64()
                                .filter(|v| (1..=2000).contains(v))
                                .map(|v| v as u32),
                            Value::String(s) => density_dpi(&s.trim().to_ascii_uppercase())
                                .or_else(|| s.trim().parse().ok()),
                            _ => None,
                        }
                        .ok_or_else(|| {
                            ToolError::new(
                                "device.screen_density must be dpi (420) or an alias like XXHDPI",
                            )
                        })?,
                    );
                }
                other => {
                    return Err(ToolError::new(format!(
                        "unknown device field `{other}`: use sdk_version, abis, screen_density"
                    )));
                }
            }
        }
        Ok(Some(device))
    }
}

/// dpi алиаса плотности экрана из API.
fn density_dpi(alias: &str) -> Option<u32> {
    Some(match alias {
        "LDPI" => 120,
        "MDPI" => 160,
        "TVDPI" => 213,
        "HDPI" => 240,
        "XHDPI" => 320,
        "XXHDPI" => 480,
        "XXXHDPI" => 640,
        _ => return None,
    })
}

struct Args {
    package: String,
    version_code: String,
    kind: Kind,
    variant_id: Option<i64>,
    device: Option<Device>,
    modules: Vec<String>,
    certificate: Option<String>,
    /// Задан только в режиме download (проверено в разборе аргументов).
    save_to: Option<String>,
}

fn parse_args(args: &Value) -> Result<Args, ToolError> {
    let Some(object) = args.as_object() else {
        return Err(ToolError::new("arguments must be a JSON object"));
    };
    let package = package_name(required_str(args, "package_name")?)?.to_string();
    let version_code = match object.get("version_code") {
        Some(Value::Number(n)) if n.as_u64().is_some() => n.to_string(),
        Some(Value::String(s))
            if !s.trim().is_empty() && s.trim().bytes().all(|b| b.is_ascii_digit()) =>
        {
            s.trim().to_string()
        }
        _ => {
            return Err(ToolError::new(
                "version_code must be the positive integer versionCode of the bundle",
            ));
        }
    };
    let kind = match optional_str(args, "kind")? {
        None | Some("universal") => Kind::Universal,
        Some("standalone") => Kind::Standalone,
        Some("split") => Kind::Split,
        Some("system") => Kind::System,
        Some(other) => {
            return Err(ToolError::new(format!(
                "unknown kind `{other}`: use one of {}",
                KINDS.join(", ")
            )));
        }
    };
    let save_to = optional_str(args, "save_to")?.map(str::to_string);
    let download = match optional_str(args, "mode")? {
        Some("list") => false,
        Some("download") => true,
        Some(other) => {
            return Err(ToolError::new(format!(
                "unknown mode `{other}`: use list or download"
            )));
        }
        None => save_to.is_some(),
    };
    if download && save_to.is_none() {
        return Err(ToolError::new(
            "mode=download needs save_to: a new file, or a directory for kind=split",
        ));
    }
    if !download && save_to.is_some() {
        return Err(ToolError::new("save_to applies only to mode=download"));
    }
    let variant_id = match object.get("variant_id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|v| *v >= 0)
                .ok_or_else(|| ToolError::new("variant_id must be a non-negative integer"))?,
        ),
    };
    let device = Device::parse(object.get("device").unwrap_or(&Value::Null))?;
    let modules = match object.get("modules") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ToolError::new("modules must be an array of module names"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(ToolError::new("modules must be an array of module names")),
    };
    let certificate =
        optional_str(args, "certificate_sha256")?.map(|c| c.replace(':', "").to_ascii_lowercase());
    match kind {
        Kind::Universal if variant_id.is_some() || device.is_some() => {
            return Err(ToolError::new(
                "the universal APK has no variants: omit variant_id and device, or use \
                 kind=standalone or kind=split",
            ));
        }
        Kind::System if device.is_some() => {
            return Err(ToolError::new(
                "kind=system takes variant_id (from mode=list with kind=system), not device",
            ));
        }
        _ => {}
    }
    if !modules.is_empty() && kind != Kind::Split {
        return Err(ToolError::new("modules applies only to kind=split"));
    }
    if variant_id.is_some() && device.is_some() {
        return Err(ToolError::new("pass either variant_id or device, not both"));
    }
    Ok(Args {
        package,
        version_code,
        kind,
        variant_id,
        device,
        modules,
        certificate,
        save_to,
    })
}

// ---------------------------------------------------------------------------------------
// Ответ generatedapks.list
// ---------------------------------------------------------------------------------------

/// Таргетинг варианта.
#[derive(Debug, Clone, Default)]
struct Targeting {
    sdk_min: Option<u32>,
    abis: Vec<String>,
    densities: Vec<(String, Option<u32>)>,
}

impl Targeting {
    fn from_json(targeting: &Value) -> Self {
        let values = |pointer: &str| -> Vec<Value> {
            targeting
                .pointer(pointer)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let sdk_min = values("/sdkVersionTargeting/value")
            .iter()
            .filter_map(|v| v.get("min").and_then(Value::as_u64))
            .min()
            .map(|v| v as u32);
        let mut abis: Vec<String> = values("/abiTargeting/value")
            .iter()
            .filter_map(|v| v.get("alias").and_then(Value::as_str).map(str::to_string))
            .collect();
        for multi in values("/multiAbiTargeting/value") {
            for abi in multi
                .get("abi")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(alias) = abi.get("alias").and_then(Value::as_str)
                    && !abis.iter().any(|a| a == alias)
                {
                    abis.push(alias.to_string());
                }
            }
        }
        let densities = values("/screenDensityTargeting/value")
            .iter()
            .filter_map(|v| {
                if let Some(alias) = v.get("densityAlias").and_then(Value::as_str) {
                    Some((alias.to_string(), density_dpi(alias)))
                } else {
                    v.get("densityDpi")
                        .and_then(Value::as_u64)
                        .map(|dpi| (format!("{dpi}dpi"), Some(dpi as u32)))
                }
            })
            .collect();
        Self {
            sdk_min,
            abis,
            densities,
        }
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        if let Some(sdk) = self.sdk_min {
            out.insert("min_sdk".into(), json!(sdk));
        }
        if !self.abis.is_empty() {
            out.insert("abis".into(), json!(self.abis));
        }
        if !self.densities.is_empty() {
            let names: Vec<&str> = self.densities.iter().map(|(n, _)| n.as_str()).collect();
            out.insert("screen_densities".into(), json!(names));
        }
        Value::Object(out)
    }

    /// Насколько вариант подходит устройству; `None` — не подходит. Меньше — лучше.
    fn score(&self, device: &Device) -> Option<(usize, i64, u32)> {
        if let (Some(min), Some(sdk)) = (self.sdk_min, device.sdk)
            && min > sdk
        {
            return None;
        }
        let abi_rank = if self.abis.is_empty() || device.abis.is_empty() {
            device.abis.len()
        } else {
            device.abis.iter().position(|abi| self.abis.contains(abi))?
        };
        let density = match device.dpi {
            Some(dpi) if !self.densities.is_empty() => self
                .densities
                .iter()
                .filter_map(|(_, d)| *d)
                .map(|d| d.abs_diff(dpi))
                .min()
                .unwrap_or(u32::MAX),
            _ => 0,
        };
        // Чем выше minSdk подходящего варианта, тем он точнее под устройство.
        Some((abi_rank, -i64::from(self.sdk_min.unwrap_or(0)), density))
    }
}

/// Один APK для скачивания.
#[derive(Debug, Clone)]
struct Apk {
    download_id: String,
    variant_id: Option<i64>,
    module: Option<String>,
    split_id: Option<String>,
}

/// Сгенерированные APK одного ключа подписи.
#[derive(Debug, Clone, Default)]
struct SigningSet {
    certificate: Option<String>,
    universal: Option<Apk>,
    standalone: Vec<Apk>,
    splits: Vec<Apk>,
    asset_pack_slices: usize,
    /// Таргетинг вариантов по `variantNumber`.
    variants: Vec<(i64, Targeting)>,
}

impl SigningSet {
    fn from_json(value: &Value) -> Self {
        let text =
            |item: &Value, key: &str| item.get(key).and_then(Value::as_str).map(str::to_string);
        let array = |key: &str| -> Vec<Value> {
            value
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let apk = |item: &Value| -> Option<Apk> {
            Some(Apk {
                download_id: text(item, "downloadId")?,
                variant_id: item.get("variantId").and_then(Value::as_i64),
                module: text(item, "moduleName"),
                split_id: text(item, "splitId"),
            })
        };
        Self {
            certificate: text(value, "certificateSha256Hash"),
            universal: value.get("generatedUniversalApk").and_then(apk),
            standalone: array("generatedStandaloneApks")
                .iter()
                .filter_map(apk)
                .collect(),
            splits: array("generatedSplitApks").iter().filter_map(apk).collect(),
            asset_pack_slices: array("generatedAssetPackSlices").len(),
            variants: value
                .pointer("/targetingInfo/variant")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| {
                    Some((
                        v.get("variantNumber").and_then(Value::as_i64)?,
                        Targeting::from_json(v.get("targeting").unwrap_or(&Value::Null)),
                    ))
                })
                .collect(),
        }
    }

    fn targeting(&self, variant: i64) -> Targeting {
        self.variants
            .iter()
            .find(|(id, _)| *id == variant)
            .map(|(_, t)| t.clone())
            .unwrap_or_default()
    }

    /// Варианты split-APK по возрастанию.
    fn split_variants(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.splits.iter().filter_map(|a| a.variant_id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        if let Some(certificate) = &self.certificate {
            out.insert("certificate_sha256".into(), json!(certificate));
        }
        out.insert("universal".into(), json!(self.universal.is_some()));
        let standalone: Vec<Value> = self
            .standalone
            .iter()
            .filter_map(|apk| apk.variant_id)
            .map(|id| json!({"variant_id": id, "targeting": self.targeting(id).to_json()}))
            .collect();
        out.insert("standalone".into(), Value::Array(standalone));
        let splits: Vec<Value> = self
            .split_variants()
            .into_iter()
            .map(|id| {
                let mut modules: Vec<(String, Vec<String>)> = Vec::new();
                for apk in self.splits.iter().filter(|a| a.variant_id == Some(id)) {
                    let module = apk.module.clone().unwrap_or_else(|| "base".into());
                    let split = split_label(apk);
                    match modules.iter_mut().find(|(m, _)| *m == module) {
                        Some((_, splits)) => splits.push(split),
                        None => modules.push((module, vec![split])),
                    }
                }
                let modules: Vec<Value> = modules
                    .into_iter()
                    .map(|(module, splits)| json!({"module": module, "splits": splits}))
                    .collect();
                json!({"variant_id": id, "targeting": self.targeting(id).to_json(), "modules": modules})
            })
            .collect();
        out.insert("split_variants".into(), Value::Array(splits));
        if self.asset_pack_slices > 0 {
            out.insert("asset_pack_slices".into(), json!(self.asset_pack_slices));
        }
        Value::Object(out)
    }
}

/// Имя split-APK для ответа: `master` у основного split модуля.
fn split_label(apk: &Apk) -> String {
    match apk.split_id.as_deref() {
        None | Some("") => "master".to_string(),
        Some(id) => id.to_string(),
    }
}

// ---------------------------------------------------------------------------------------
// Выполнение
// ---------------------------------------------------------------------------------------

async fn execute(ctx: &Context, args: Value) -> ToolResult {
    let args = parse_args(&args)?;
    if args.kind == Kind::System {
        return system(ctx, &args).await;
    }
    // Путь проверяется до запросов: ошибка в нём не должна стоить запроса к API.
    let target = match (&args.save_to, args.kind) {
        (Some(save_to), Kind::Split) => Some(new_dir(ctx, save_to)?),
        (Some(save_to), _) => Some(new_file(ctx, save_to)?),
        (None, _) => None,
    };

    let request = endpoint(GENERATED_LIST)?.request(&[
        ("packageName", args.package.as_str()),
        ("versionCode", args.version_code.as_str()),
    ])?;
    let response = ctx
        .api
        .execute(request)
        .await
        .map_err(|err| api_error(err, &args))?;
    let ResponseBody::Json(body) = response.body else {
        return Err(no_generated_apks(&args));
    };
    let sets: Vec<SigningSet> = body
        .get("generatedApks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(SigningSet::from_json)
        .collect();
    if sets.is_empty() {
        return Err(no_generated_apks(&args));
    }

    let mut out = Map::new();
    out.insert("package_name".into(), json!(args.package));
    out.insert("version_code".into(), json!(args.version_code));
    let Some(target) = target else {
        let keys: Vec<Value> = sets.iter().map(SigningSet::to_json).collect();
        out.insert("signing_keys".into(), Value::Array(keys));
        out.insert(
            "message".into(),
            json!(
                "Generated APKs of this version. Download with mode=download, kind \
                 (universal, standalone, split) and save_to; choose a variant by variant_id or \
                 device."
            ),
        );
        return Ok(Value::Object(out));
    };

    let set = match &args.certificate {
        Some(certificate) => sets
            .iter()
            .find(|s| {
                s.certificate
                    .as_deref()
                    .is_some_and(|c| c.replace(':', "").eq_ignore_ascii_case(certificate))
            })
            .ok_or_else(|| {
                let known: Vec<&str> = sets
                    .iter()
                    .filter_map(|s| s.certificate.as_deref())
                    .collect();
                ToolError::new(format!(
                    "no generated APKs for the signing certificate {certificate}; known: {}",
                    known.join(", ")
                ))
            })?,
        None => &sets[0],
    };
    if let Some(certificate) = &set.certificate {
        out.insert("certificate_sha256".into(), json!(certificate));
    }
    if sets.len() > 1 && args.certificate.is_none() {
        out.insert(
            "note".into(),
            json!(format!(
                "the app has {} signing keys; the APKs of the first one were used, pass \
                 certificate_sha256 to choose another",
                sets.len()
            )),
        );
    }
    out.insert("kind".into(), json!(args.kind.name()));

    let (variant, files) = match args.kind {
        Kind::Universal => {
            let apk = set.universal.clone().ok_or_else(|| {
                ToolError::new(
                    "this version has no universal APK; use kind=standalone or kind=split \
                     (see mode=list)",
                )
            })?;
            (None, vec![(apk, target)])
        }
        Kind::Standalone => {
            let candidates: Vec<i64> = set.standalone.iter().filter_map(|a| a.variant_id).collect();
            let variant = choose_variant(set, &candidates, &args, "standalone")?;
            let apk = set
                .standalone
                .iter()
                .find(|a| a.variant_id == Some(variant))
                .cloned()
                .ok_or_else(|| {
                    ToolError::new(format!("no standalone APK for variant {variant}"))
                })?;
            (Some(variant), vec![(apk, target)])
        }
        Kind::Split => {
            let variant = choose_variant(set, &set.split_variants(), &args, "split")?;
            let files = split_files(set, variant, &args.modules, &target)?;
            (Some(variant), files)
        }
        Kind::System => return Err(ToolError::new("internal error: unexpected APK kind")),
    };
    if let Some(variant) = variant {
        out.insert("variant_id".into(), json!(variant));
        out.insert("targeting".into(), set.targeting(variant).to_json());
    }

    let download = endpoint(GENERATED_DOWNLOAD)?;
    let mut saved: Vec<(Apk, DownloadedFile)> = Vec::new();
    for (apk, path) in files {
        let request = download.request(&[
            ("packageName", args.package.as_str()),
            ("versionCode", args.version_code.as_str()),
            ("downloadId", apk.download_id.as_str()),
        ])?;
        match ctx
            .api
            .download_to_file(request, &path, DEFAULT_MAX_DOWNLOAD_BYTES)
            .await
        {
            Ok(file) => saved.push((apk, file)),
            Err(err) => {
                // Неполный набор split-APK не установится: убираем скачанное в этом вызове.
                for (_, file) in &saved {
                    let _ = std::fs::remove_file(&file.path);
                }
                return Err(api_error(err, &args));
            }
        }
    }
    let total: u64 = saved.iter().map(|(_, f)| f.bytes).sum();
    let files: Vec<Value> = saved
        .iter()
        .map(|(apk, file)| {
            let mut entry = file_json(file);
            if args.kind == Kind::Split {
                entry.insert(
                    "module".into(),
                    json!(apk.module.clone().unwrap_or_else(|| "base".into())),
                );
                entry.insert("split".into(), json!(split_label(apk)));
            }
            Value::Object(entry)
        })
        .collect();
    let message = match args.kind {
        Kind::Split => format!(
            "Saved {} split APK(s), {total} bytes; install them together, for example: adb \
             install-multiple <all files>.",
            files.len()
        ),
        kind => format!("Saved the {} APK, {total} bytes.", kind.name()),
    };
    out.insert("files".into(), Value::Array(files));
    out.insert("message".into(), json!(message));
    Ok(Value::Object(out))
}

fn file_json(file: &DownloadedFile) -> Map<String, Value> {
    let mut entry = Map::new();
    entry.insert("path".into(), json!(file.path.display().to_string()));
    entry.insert("bytes".into(), json!(file.bytes));
    entry.insert("sha256".into(), json!(file.sha256));
    entry
}

/// Вариант по `variant_id` или устройству; без них — единственный.
fn choose_variant(
    set: &SigningSet,
    candidates: &[i64],
    args: &Args,
    what: &str,
) -> Result<i64, ToolError> {
    if candidates.is_empty() {
        return Err(ToolError::new(format!(
            "this version has no {what} APKs; see mode=list for what was generated"
        )));
    }
    let listed = || {
        candidates
            .iter()
            .map(|id| format!("{id} {}", set.targeting(*id).to_json()))
            .collect::<Vec<_>>()
            .join("; ")
    };
    if let Some(variant) = args.variant_id {
        return if candidates.contains(&variant) {
            Ok(variant)
        } else {
            Err(ToolError::new(format!(
                "there is no {what} variant {variant}; variants: {}",
                listed()
            )))
        };
    }
    match &args.device {
        Some(device) => candidates
            .iter()
            .filter_map(|id| set.targeting(*id).score(device).map(|s| (s, *id)))
            .min()
            .map(|(_, id)| id)
            .ok_or_else(|| {
                ToolError::new(format!(
                    "no {what} variant matches the device; variants: {}",
                    listed()
                ))
            }),
        None if candidates.len() == 1 => Ok(candidates[0]),
        None => Err(ToolError::new(format!(
            "this version has {} {what} variants: pass variant_id or device; variants: {}",
            candidates.len(),
            listed()
        ))),
    }
}

/// Файлы split-APK варианта в каталоге `dir`: `<module>-<split>.apk`.
fn split_files(
    set: &SigningSet,
    variant: i64,
    modules: &[String],
    dir: &std::path::Path,
) -> Result<Vec<(Apk, PathBuf)>, ToolError> {
    let apks: Vec<&Apk> = set
        .splits
        .iter()
        .filter(|a| a.variant_id == Some(variant))
        .filter(|a| {
            modules.is_empty()
                || modules.contains(&a.module.clone().unwrap_or_else(|| "base".into()))
        })
        .collect();
    if apks.is_empty() {
        let known: Vec<String> = set
            .splits
            .iter()
            .filter(|a| a.variant_id == Some(variant))
            .filter_map(|a| a.module.clone())
            .collect();
        return Err(ToolError::new(format!(
            "variant {variant} has no split APKs of the modules {}; modules: {}",
            modules.join(", "),
            known.join(", ")
        )));
    }
    let mut files = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    for apk in apks {
        let module = apk.module.clone().unwrap_or_else(|| "base".into());
        let stem = sanitize(&format!("{module}-{}", split_label(apk)));
        let mut name = format!("{stem}.apk");
        let mut index = 2;
        while !used.insert(name.clone()) {
            name = format!("{stem}-{index}.apk");
            index += 1;
        }
        let path = dir.join(&name);
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(ToolError::new(format!(
                "{} already exists and is not overwritten; choose another directory",
                path.display()
            )));
        }
        files.push((apk.clone(), path));
    }
    Ok(files)
}

/// Имя файла из имени модуля и split: только `A-Z a-z 0-9 . _ -`.
fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    cleaned.trim_start_matches('.').chars().take(120).collect()
}

/// Системные APK: список вариантов или скачивание одного.
async fn system(ctx: &Context, args: &Args) -> ToolResult {
    let target = match &args.save_to {
        Some(save_to) => Some(new_file(ctx, save_to)?),
        None => None,
    };
    let request = endpoint(SYSTEM_LIST)?.request(&[
        ("packageName", args.package.as_str()),
        ("versionCode", args.version_code.as_str()),
    ])?;
    let response = ctx
        .api
        .execute(request)
        .await
        .map_err(|err| api_error(err, args))?;
    let variants: Vec<Value> = match &response.body {
        ResponseBody::Json(body) => body
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let ids: Vec<i64> = variants
        .iter()
        .filter_map(|v| v.get("variantId").and_then(Value::as_i64))
        .collect();
    let mut out = Map::new();
    out.insert("package_name".into(), json!(args.package));
    out.insert("version_code".into(), json!(args.version_code));
    out.insert("kind".into(), json!("system"));
    let create_hint = || {
        let tool = spec::operations()
            .iter()
            .find(|op| op.operation_id == SYSTEM_CREATE)
            .map(|op| op.tool_name)
            .unwrap_or("the systemapks variants create tool");
        format!(
            "Create a variant with {tool} (write access: the server must run with --allow-write; \
             ask the user first) with body {{\"deviceSpec\": {{\"supportedAbis\": [...], \
             \"supportedLocales\": [...], \"screenDensity\": ...}}}}, then download it here."
        )
    };
    let Some(target) = target else {
        let listed: Vec<Value> = variants
            .iter()
            .map(|v| {
                let mut entry = Map::new();
                for (api, ours) in [
                    ("variantId", "variant_id"),
                    ("deviceSpec", "device_spec"),
                    ("options", "options"),
                ] {
                    if let Some(value) = v.get(api) {
                        entry.insert(ours.into(), value.clone());
                    }
                }
                Value::Object(entry)
            })
            .collect();
        let message = if listed.is_empty() {
            format!("This version has no system APK variants. {}", create_hint())
        } else {
            "System APK variants of this version. Download one with mode=download, kind=system, \
             variant_id and save_to."
                .to_string()
        };
        out.insert("variants".into(), Value::Array(listed));
        out.insert("message".into(), json!(message));
        return Ok(Value::Object(out));
    };
    let variant = match (args.variant_id, ids.as_slice()) {
        (_, []) => {
            return Err(ToolError::new(format!(
                "this version has no system APK variants. {}",
                create_hint()
            )));
        }
        (Some(id), _) if ids.contains(&id) => id,
        (Some(id), _) => {
            return Err(ToolError::new(format!(
                "there is no system APK variant {id}; variants: {}",
                ids.iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        (None, [only]) => *only,
        (None, _) => {
            return Err(ToolError::new(format!(
                "this version has {} system APK variants: pass variant_id ({})",
                ids.len(),
                ids.iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    };
    let variant_text = variant.to_string();
    let request = endpoint(SYSTEM_DOWNLOAD)?.request(&[
        ("packageName", args.package.as_str()),
        ("versionCode", args.version_code.as_str()),
        ("variantId", variant_text.as_str()),
    ])?;
    let file = ctx
        .api
        .download_to_file(request, &target, DEFAULT_MAX_DOWNLOAD_BYTES)
        .await
        .map_err(|err| api_error(err, args))?;
    out.insert("variant_id".into(), json!(variant));
    if let Some(spec) = variants
        .iter()
        .find(|v| v.get("variantId").and_then(Value::as_i64) == Some(variant))
        .and_then(|v| v.get("deviceSpec"))
    {
        out.insert("device_spec".into(), spec.clone());
    }
    out.insert(
        "message".into(),
        json!(format!("Saved the system APK, {} bytes.", file.bytes)),
    );
    out.insert("files".into(), json!([Value::Object(file_json(&file))]));
    Ok(Value::Object(out))
}

fn no_generated_apks(args: &Args) -> ToolError {
    ToolError::new(format!(
        "Google Play has no generated APKs for {} versionCode {}: the version was uploaded as an \
         APK rather than an app bundle (AAB), or Google has not finished processing the bundle \
         yet, or the app does not use Play App Signing (generated APKs need it).",
        args.package, args.version_code
    ))
}

/// Ошибка API — с подсказкой для частых случаев.
fn api_error(err: ApiError, args: &Args) -> ToolError {
    let Some(http) = err.http() else {
        return err.into();
    };
    let text = format!("{} {}", http.message.as_deref().unwrap_or(""), http.body).to_lowercase();
    let status = http.status;
    let base = ToolError::from(err).message;
    let hint = if text.contains("signing") {
        Some(
            "Generated and system APKs need Play App Signing: enroll the app in Play Console > \
             Test and release > App integrity > App signing."
                .to_string(),
        )
    } else if status == 404 {
        Some(format!(
            "versionCode {} of {} was not found, or it was uploaded as an APK rather than an app \
             bundle (only bundles get generated APKs). Check the version codes with the bundle \
             and track tools.",
            args.version_code, args.package
        ))
    } else if status == 403 {
        Some(
            "The service account needs access to this app in Play Console (Users and \
             permissions) with the permission to view app information; downloading generated \
             APKs may also need release permissions."
                .to_string(),
        )
    } else {
        None
    };
    match hint {
        Some(hint) => ToolError::new(format!("{base}\n\n{hint}")),
        None => ToolError::new(base),
    }
}
