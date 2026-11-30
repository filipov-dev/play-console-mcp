//! MCP-промпты: готовые сценарии для частых задач Google Play (подготовка релиза, поэтапная
//! раскатка, разбор отзывов, регрессия vitals, подписки, обновление листинга, месячный отчёт,
//! внутреннее тестирование).
//!
//! Контракт с сервером: [`all`] возвращает список промптов, сервер отдаёт его в
//! `prompts/list` ([`info`]) и рендерит текст в `prompts/get` ([`get`]: неизвестные и
//! недостающие обязательные аргументы отклоняются до рендера). Промпты только описывают шаги
//! для агента и ссылаются на инструменты по имени; сами они запросов не делают.
//!
//! Тексты — для агента, на английском. Имена инструментов в тексте пишутся в обратных
//! кавычках: тесты проверяют, что каждое такое имя существует (операции, составные
//! инструменты или служебные инструменты сервера), входит в набор из строки
//! «Toolsets used here», а пометки `(write…)` и `(destructive…)` после имени совпадают с
//! уровнем доступа инструмента.

use std::collections::BTreeMap;

use rmcp::ErrorData;
use rmcp::model::{
    GetPromptRequestParams, GetPromptResult, JsonObject, Prompt, PromptArgument, PromptMessage,
    Role,
};
use serde_json::Value;

/// Аргумент промпта.
#[derive(Debug, Clone, Copy)]
pub struct PromptArg {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
}

/// Описание промпта.
#[derive(Clone, Copy)]
pub struct PromptDef {
    /// Имя промпта (snake_case).
    pub name: &'static str,
    /// Заголовок для клиента.
    pub title: &'static str,
    /// Описание для клиента и агента (английский).
    pub description: &'static str,
    pub arguments: &'static [PromptArg],
    /// Текст сообщения пользователя по аргументам. Обязательные аргументы проверяет
    /// [`get`] до вызова.
    pub render: fn(&BTreeMap<String, String>) -> String,
}

impl std::fmt::Debug for PromptDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptDef")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Все промпты сервера.
pub fn all() -> Vec<PromptDef> {
    vec![
        PREPARE_RELEASE,
        STAGED_ROLLOUT,
        TRIAGE_REVIEWS,
        VITALS_REGRESSION,
        SUBSCRIPTION_SETUP,
        LISTING_UPDATE,
        MONTHLY_REPORT,
        INTERNAL_TESTING,
    ]
}

/// Описание промпта для `prompts/list`.
pub fn info(prompt: &PromptDef) -> Prompt {
    let arguments = prompt
        .arguments
        .iter()
        .map(|arg| {
            PromptArgument::new(arg.name)
                .with_description(arg.description)
                .with_required(arg.required)
        })
        .collect();
    let mut info = Prompt::new(prompt.name, Some(prompt.description), Some(arguments));
    if !prompt.title.is_empty() {
        info = info.with_title(prompt.title);
    }
    info
}

/// `prompts/get`: находит промпт по имени, проверяет аргументы и рендерит текст.
pub fn get(
    prompts: &[PromptDef],
    request: GetPromptRequestParams,
) -> Result<GetPromptResult, ErrorData> {
    let Some(prompt) = prompts.iter().find(|p| p.name == request.name) else {
        let known: Vec<String> = prompts.iter().map(|p| format!("`{}`", p.name)).collect();
        return Err(ErrorData::invalid_params(
            format!(
                "unknown prompt `{}`; known prompts: {}",
                request.name,
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            ),
            None,
        ));
    };
    let values = arguments(prompt, request.arguments)?;
    let text = (prompt.render)(&values);
    let mut result = GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)]);
    result.description = Some(prompt.description.to_owned());
    Ok(result)
}

/// Аргументы промпта строками: неизвестные и недостающие обязательные отклоняются, пустые
/// значения считаются отсутствующими.
fn arguments(
    prompt: &PromptDef,
    args: Option<JsonObject>,
) -> Result<BTreeMap<String, String>, ErrorData> {
    let mut values = BTreeMap::new();
    for (name, value) in args.unwrap_or_default() {
        if !prompt.arguments.iter().any(|arg| arg.name == name) {
            let allowed: Vec<String> = prompt
                .arguments
                .iter()
                .map(|arg| format!("`{}`", arg.name))
                .collect();
            return Err(ErrorData::invalid_params(
                format!(
                    "prompt `{}` has no argument `{name}`; its arguments: {}",
                    prompt.name,
                    if allowed.is_empty() {
                        "none".to_owned()
                    } else {
                        allowed.join(", ")
                    }
                ),
                None,
            ));
        }
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text,
            other => other.to_string(),
        };
        if !text.trim().is_empty() {
            values.insert(name, text);
        }
    }
    let missing: Vec<String> = prompt
        .arguments
        .iter()
        .filter(|arg| arg.required && !values.contains_key(arg.name))
        .map(|arg| format!("`{}`", arg.name))
        .collect();
    if !missing.is_empty() {
        return Err(ErrorData::invalid_params(
            format!(
                "prompt `{}` needs argument(s): {}",
                prompt.name,
                missing.join(", ")
            ),
            None,
        ));
    }
    Ok(values)
}

/// Значение аргумента без пробелов по краям; пустая строка — аргумента нет.
fn arg<'a>(args: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    args.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// Обязательный аргумент. Сервер проверяет его до рендера; если его всё же нет, в тексте
/// остаётся просьба уточнить значение у пользователя.
fn required<'a>(args: &'a BTreeMap<String, String>, name: &str) -> &'a str {
    arg(args, name).unwrap_or("<ask the user>")
}

const PACKAGE_NAME: PromptArg = PromptArg {
    name: "package_name",
    description: "Package name (application id) of the app, for example com.example.app.",
    required: true,
};

const ACCESS_NOTE: &str = "If a tool below is not available, the server may run with dynamic \
toolsets: call `list_toolsets` and turn on the needed toolsets with `enable_toolset`. A tool \
above the server's access level is not registered: tell the user which access it needs (write \
or destructive, which the user can allow for the server's profile in `play-console-mcp ui`, or \
in HTTP mode in the HTTP config file of the server) instead of working around it with \
`api_request`.";

const EDIT_NOTE: &str = "Google Play keeps one active edit per app: opening an edit discards \
an uncommitted edit that another tool or a person in Play Console is working on, so do not run \
edit tools for the same app in parallel and warn the user if someone may be editing the app in \
Play Console.";

const FILES_NOTE: &str = "Tools that read or write local files work only inside the \
directories the server allows (extra directories are a setting of its profile or, in HTTP mode, of its HTTP config file); existing files are never \
overwritten.";

// ---------------------------------------------------------------------------------------
// prepare_release
// ---------------------------------------------------------------------------------------

const PREPARE_RELEASE: PromptDef = PromptDef {
    name: "prepare_release",
    title: "Prepare a Google Play release",
    description: "Check the current release state, upload an app bundle with release notes in \
                  every language to a track, validate the edit and publish it only after the \
                  user's explicit confirmation.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "file",
            description: "Path to the .aab (or .apk) to upload; default — ask the user.",
            required: false,
        },
        PromptArg {
            name: "track",
            description: "Track for the release: internal (default), alpha, beta, production \
                          or a closed testing track.",
            required: false,
        },
    ],
    render: render_prepare_release,
};

fn render_prepare_release(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let track = arg(args, "track").unwrap_or("internal");
    let file = match arg(args, "file") {
        Some(f) => format!("the file {f}"),
        None => "the app bundle the user names (ask for the path to the .aab)".to_string(),
    };
    format!(
        "Prepare a release of app {package} on the {track} track from {file}. Report every \
step as done / missing / needs the user.

{ACCESS_NOTE} Toolsets used here: releases, listing, vitals.

{EDIT_NOTE} {FILES_NOTE}

1. Current state: call `release_status` (packageName {package}). Note what is on each track, \
what is rolling out or halted, the drafts, the highest version code and the vitals against \
Google's thresholds. If the production release is halted or vitals are above the thresholds, \
tell the user before going on.
2. Version: the new build must have a versionCode higher than every version code on Google \
Play. Ask the user for the release name if they want one (default — the version name).
3. Release notes: ask the user for the notes or take them from the changelog they point to. \
Find the store languages with `list_edit_listings` (in an edit) or from `release_status` (the \
release notes languages of the latest release) and prepare notes for each language, at most \
500 characters per language. Show all texts to the user and get them approved.
4. Upload: call `bundle_upload` (write) with the file, the mapping file and the native debug \
symbols if the user has them, track {track}, release_status draft (or completed for an \
internal track, or inProgress with user_fraction for a staged release if the user wants it), \
the release name and release_notes, without commit. The tool uploads the file, assigns the \
release to the track, validates the edit and returns its id; nothing is live yet.
5. Check: read the result (versionCode, SHA-256 match, warnings). Read the track in the edit \
with `get_edit_track` and make sure the other releases of the track are still there; check \
the edit again with `validate_edit` if anything was changed by hand.
6. Summary: show the user what will be published (app, track, versionCode, status and \
rollout fraction, release notes languages) and ask for an explicit confirmation. Do not commit \
without a clear yes, and never commit to production without it.
7. Publish (only after the confirmation): `commit_edit` (destructive) with the edit id. It \
needs a server with destructive access; otherwise tell the user to commit the edit in Play \
Console or to allow destructive access for the server's profile. Then call `release_status` again and \
report the state.
8. Afterwards: for a staged production rollout suggest the staged_rollout prompt; check \
stability with `vitals_summary` a day or two after the release."
    )
}

// ---------------------------------------------------------------------------------------
// staged_rollout
// ---------------------------------------------------------------------------------------

const STAGED_ROLLOUT: PromptDef = PromptDef {
    name: "staged_rollout",
    title: "Staged rollout to production",
    description: "Promote a tested release to production with a small user fraction, check \
                  Android vitals between the steps and widen the rollout step by step; halts \
                  when crashes or ANRs grow. Every change of what users get is confirmed with \
                  the user.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "version_code",
            description: "Version code of the release to roll out; default — the latest \
                          release on the source track.",
            required: false,
        },
        PromptArg {
            name: "from_track",
            description: "Track the release is tested on: beta (default), alpha, internal or \
                          a closed testing track. Use production to continue a rollout that is \
                          already there.",
            required: false,
        },
        PromptArg {
            name: "steps",
            description: "Rollout fractions in percent, comma-separated (default 1, 5, 10, \
                          20, 50, 100).",
            required: false,
        },
    ],
    render: render_staged_rollout,
};

fn render_staged_rollout(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let from = arg(args, "from_track").unwrap_or("beta");
    let steps = arg(args, "steps").unwrap_or("1, 5, 10, 20, 50, 100");
    let release = match arg(args, "version_code") {
        Some(v) => format!("the release with version code {v}"),
        None => format!("the latest release on the {from} track"),
    };
    format!(
        "Roll out {release} of app {package} to production in stages: {steps} percent of \
users.

{ACCESS_NOTE} Toolsets used here: releases, vitals.

{EDIT_NOTE}

Access levels: `release_manage` (write) validates every change in Google Play; it commits the \
change, so that users get it, only on a server with destructive access; otherwise it \
leaves the validated edit open and returns its id (it can be published with `commit_edit` \
(destructive)). Before every real run tell the user what will change and get an explicit yes.

1. State: call `release_status` (packageName {package}). Find {release} and check the \
production track: a rollout that is already in progress or halted, the countries, the release \
notes. A production release in progress must be completed or halted first: ask the user.
2. Baseline: call `vitals_summary` (packageName {package}, byVersion true, byDevice true). \
Note the user-perceived crash and ANR rates of the current production version, the alerts and \
the top clusters. If the new version already has data from testing, compare it.
3. First step: `release_manage` with action promote, fromTrack {from}, track production, the \
versionCodes of the release and userFraction of the first step (as a fraction, 1 percent is \
0.01). Run it with dryRun true first and show the user the track before and after; after the \
user's yes run it with dryRun false.
4. Between steps: wait until vitals have at least one complete day of data for the new version \
(usually 24-48 hours; `vitals_summary` uses only complete days). Then call `vitals_summary` \
again and compare the new version with the previous one: user-perceived crash rate (bad \
behavior threshold 1.09%), ANR rate (0.47%), per-device rates (8%) and new top clusters. For \
the stack traces of a new cluster use `search_error_reports` with its issue id; for a breakdown \
by version use `query_crash_rate` and `query_anr_rate` with the versionCode dimension.
5. Stop rule: if the new version is above a threshold, clearly worse than the previous version, \
or has a new top crash cluster, recommend halting: `release_manage` with action halt (after the \
user's yes). A halted rollout can be continued with action resume once the cause is understood.
6. Next step: if the vitals are fine, propose the next fraction from the list and run \
`release_manage` with action rollout and the new userFraction (dryRun first, then for real after \
the user's yes). The fraction can only grow.
7. Last step: action complete releases the version to everyone (after the user's yes).
8. After every step report the fraction, the vitals compared with the previous version and \
the next check time. Never widen a rollout without the user's confirmation."
    )
}

// ---------------------------------------------------------------------------------------
// triage_reviews
// ---------------------------------------------------------------------------------------

const TRIAGE_REVIEWS: PromptDef = PromptDef {
    name: "triage_reviews",
    title: "Triage user reviews",
    description: "Fetch recent Google Play reviews, group them by theme, rating and app \
                  version, and draft replies. Posts a reply only after the user approves its \
                  exact text.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "translation_language",
            description: "Language to translate the reviews into, for example en; default — \
                          the original language.",
            required: false,
        },
    ],
    render: render_triage_reviews,
};

fn render_triage_reviews(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let translation = match arg(args, "translation_language") {
        Some(lang) => format!(", translationLanguage {lang}"),
        None => String::new(),
    };
    format!(
        "Triage the user reviews of app {package}.

{ACCESS_NOTE} Toolsets used here: reviews, reports, releases.

1. Fetch: call `list_reviews` (packageName {package}, maxResults 100{translation}) and follow \
the next page token until there are no more pages. The API returns only reviews created or \
changed in the last week (with a text). For older reviews use `report_download` with kind \
reviews and the month (mode list first, then download into a new local file and read the file \
locally). Use the jq argument to keep only the review id, star rating, text, language, app \
version code and name, device, last modified time and the developer reply if any.
2. Group: count reviews by star rating (1-5) and by app version, and group them by theme \
(crashes and bugs, performance, battery, login or account, payments and subscriptions, ads, \
feature requests, UX, praise, other). For each theme give the count, the typical rating, the \
versions it appears in and one or two short paraphrased examples. Point out themes tied to the \
latest version: compare with the releases from `release_status`.
3. Prioritise: list the reviews that deserve a reply first (low ratings with a concrete \
problem, questions, reviews without a reply, reviews that changed after a reply).
4. Draft replies: one per selected review, in the language of the review, at most 350 \
characters, polite, specific to what the user wrote, without promises of dates, without \
personal data and without asking the user to send passwords or other secrets. Show each draft \
next to the review it answers. Read a single review with `get_review` when needed.
5. Approval: ask the user to approve, edit or reject every draft individually. Never post a \
reply without the user's explicit approval of its final wording.
6. Posting (only approved texts): `reply_review` (destructive) with the review id and the \
approved text. The reply is public on Google Play and replaces an earlier reply to the same \
review; the server needs destructive access.
7. Report what was posted and what is left.

Reviews contain users' personal data (names, texts, devices): use them only for this task and \
do not copy them into files, commits or other systems unless the user asks."
    )
}

// ---------------------------------------------------------------------------------------
// vitals_regression
// ---------------------------------------------------------------------------------------

const VITALS_REGRESSION: PromptDef = PromptDef {
    name: "vitals_regression",
    title: "Check app stability",
    description: "Compare Android vitals of the latest app versions, find the top new crash \
                  and ANR clusters and relate them to the releases and their rollout \
                  fractions. Read-only; suggests halting a rollout but does not do it without \
                  the user's confirmation.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "version_code",
            description: "Version code to check; default — the latest version with vitals \
                          data.",
            required: false,
        },
    ],
    render: render_vitals_regression,
};

fn render_vitals_regression(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let version = match arg(args, "version_code") {
        Some(v) => format!("version code {v}"),
        None => "the latest version with vitals data".to_string(),
    };
    format!(
        "Check the stability of app {package}, focusing on {version} compared with the \
previous version.

{ACCESS_NOTE} Toolsets used here: vitals, releases.

1. Summary: call `vitals_summary` (packageName {package}, byVersion true, byDevice true, \
topIssues true). Note the alerts, the 28-day user-weighted crash and ANR rates against Google's \
bad behavior thresholds (user-perceived crash rate 1.09%, ANR rate 0.47%, 8% per phone model), \
the versions compared and the anomalies. Only complete days are counted: a day still being \
processed is not a drop.
2. Versions: for a breakdown by version over time call `query_crash_rate` and \
`query_anr_rate` with the versionCode dimension and a daily timeline (read the freshness first \
with `get_crash_rate_metric_set` and `get_anr_rate_metric_set`; do not ask for days after the \
latest end time). Compare {version} with the previous version at similar user counts.
3. Errors: list the top crash and ANR clusters with `search_error_issues` (filter by the \
version code, ordered by distinct users) and mark the ones that are new in {version}. For each \
new cluster read a few reports with `search_error_reports` and summarize the exception, the top \
frames and the affected devices and Android versions. Counts per day are in \
`query_error_count`; detected anomalies are in `list_anomalies`.
3a. Other metrics: if the summary shows a problem with startup, rendering, wakeups, wake locks \
or memory, check `query_slow_start_rate`, `query_slow_rendering_rate`, \
`query_excessive_wakeup_rate`, `query_stuck_wakelock_rate` or `query_lmk_rate`.
4. Releases: call `release_status` (packageName {package}) and relate the versions to the \
tracks: which track serves {version}, its rollout fraction (a regression in a 5% rollout reaches \
fewer users than in production), when it started, and whether the version is halted.
5. Report: a short table per version (users, crash rate, ANR rate, change against the previous \
version), the new clusters with a one-line diagnosis each, and a recommendation: keep rolling \
out, pause, or halt.
6. Action (only after the user's explicit confirmation): halting a rollout is \
`release_manage` (write; it commits only with destructive access) with action halt; run it \
with dryRun true first. Do nothing that changes the release without a clear yes.

Error reports may contain user data from logs and device details: quote only what is needed to \
explain the cause."
    )
}

// ---------------------------------------------------------------------------------------
// subscription_setup
// ---------------------------------------------------------------------------------------

const SUBSCRIPTION_SETUP: PromptDef = PromptDef {
    name: "subscription_setup",
    title: "Set up a subscription",
    description: "Create a subscription with base plans, regional prices converted with \
                  convert_region_prices, and offers. Activation, which makes the plans \
                  purchasable, happens only after the user's explicit confirmation.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "product_id",
            description: "Subscription product id, for example premium; default — ask the \
                          user.",
            required: false,
        },
        PromptArg {
            name: "price",
            description: "Base price with currency, for example 4.99 USD; default — ask the \
                          user.",
            required: false,
        },
    ],
    render: render_subscription_setup,
};

fn render_subscription_setup(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let product = match arg(args, "product_id") {
        Some(p) => format!("the subscription {p}"),
        None => "a subscription (ask the user for the product id)".to_string(),
    };
    let price = match arg(args, "price") {
        Some(p) => format!("a base price of {p}"),
        None => "the base price the user gives (amount and currency)".to_string(),
    };
    format!(
        "Set up {product} of app {package} with {price}.

{ACCESS_NOTE} Toolsets used here: subscriptions, products.

Access levels: creating a subscription or an offer is write-level and stays inactive; changing \
an existing subscription (`patch_subscription` (destructive)), activating or deactivating base \
plans and offers changes what users can buy and pay, so it is destructive-level. Before every \
write or destructive step tell the user what will change and get a yes.

1. Existing products: call `list_subscriptions` (packageName {package}) and, for the product, \
`get_subscription`. If it already exists, show its base plans, their states and prices, and \
its offers (`list_subscription_offers`); change only what the user asks.
2. Plan the base plans with the user: auto-renewing (billing period such as P1M or P1Y, grace \
period, account hold, resubscribe) or prepaid; one base plan per billing period. Ask for the \
listing title and the benefits per language.
3. Regional prices: call `convert_region_prices` (packageName {package}) with the base price; \
it returns the price in every region and currency Google Play supports. Show the result to the \
user and adjust prices the user wants to round or change. New regions can be added later.
4. Create: `create_subscription` (write) with the product id, the listings, and the base plans \
with the regional configs (prices per region) and the new-region setting. The base plans are \
created as drafts; nothing is sold yet. Read the result back with `get_subscription`.
5. Offers (optional): free trials or introductory prices with \
`create_subscription_offer` (write): eligibility (new customers, upgrades, developer \
determined), phases (duration and price or a free period) and regional configs. Offers are \
also created inactive.
6. Summary: show the user the product, the base plans with billing periods and prices in the \
main regions, and the offers. Ask for an explicit confirmation to activate them.
7. Activation (only after the confirmation): `activate_base_plan` (destructive) for each base \
plan, then `activate_subscription_offer` (destructive) for each offer. The server needs \
destructive access. Deactivation later (`deactivate_base_plan` (destructive)) stops new \
purchases but keeps existing subscribers.
8. Price changes for existing subscribers (`migrate_base_plan_prices` (destructive)) are out of \
scope: discuss them separately with the user.
9. Report the product, the active base plans and offers and what is left."
    )
}

// ---------------------------------------------------------------------------------------
// listing_update
// ---------------------------------------------------------------------------------------

const LISTING_UPDATE: PromptDef = PromptDef {
    name: "listing_update",
    title: "Update the store listing from fastlane files",
    description: "Back up the current store listing, apply texts and images from a directory \
                  in the fastlane supply format, show the differences first and publish only \
                  after the user's explicit confirmation.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "dir",
            description: "Local directory in the fastlane supply format (metadata/android), \
                          with <locale>/title.txt and the other files.",
            required: true,
        },
    ],
    render: render_listing_update,
};

fn render_listing_update(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let dir = required(args, "dir");
    format!(
        "Update the Google Play store listing of app {package} from the directory {dir} \
(fastlane supply format).

{ACCESS_NOTE} Toolsets used here: listing, releases.

{EDIT_NOTE} {FILES_NOTE}

1. Backup: export the current listing with `listing_export` (packageName {package}) into a \
new directory next to {dir} (for example with the date in its name), including images if the \
user wants a full backup. Tell the user where it is.
2. Texts: call `listing_apply` with dir {dir} and dry_run true. Show the user the differences \
per language: title (30 characters), short description (80), full description (4000), video, \
release notes from changelogs (500) and the app details if apply_details is on. Point out \
languages that are missing in the directory: they are kept unless delete_missing_languages is \
true, which deletes them on Google Play (ask the user first).
3. Images: call `image_sync` with dir {dir} and dry_run true. Show which screenshots and \
graphics will be uploaded and, with delete_extra, which will be deleted.
4. Confirm: ask the user to approve the text and image changes. Fix rejected texts in the \
files, not in the requests.
5. Apply (after the user's yes): `listing_apply` (write) with dry_run false, then \
`image_sync` (write) with dry_run false. Without commit they leave a validated edit open and \
return its id; run the edit tools one after another, never in parallel.
6. Publish (only after an explicit confirmation): pass commit true to the last tool on a \
server with destructive access, or commit the open edit with `commit_edit` (destructive). \
Listing changes may go to Google's review before they are live. Without that access tell the \
user to commit in Play Console or to allow destructive access for the server's profile.
7. Report the applied changes per language and the edit state."
    )
}

// ---------------------------------------------------------------------------------------
// monthly_report
// ---------------------------------------------------------------------------------------

const MONTHLY_REPORT: PromptDef = PromptDef {
    name: "monthly_report",
    title: "Monthly earnings and installs report",
    description: "Download the monthly Play Console reports (earnings, estimated sales, \
                  installs, subscriptions) from the developer account's Cloud Storage bucket \
                  and summarize revenue and installs for one month. Read-only.",
    arguments: &[
        PromptArg {
            name: "month",
            description: "Month as YYYY-MM; default — the previous month.",
            required: false,
        },
        PromptArg {
            name: "package_name",
            description: "Package name for per-app statistics; default — all apps (earnings \
                          and sales cover the whole account anyway).",
            required: false,
        },
        PromptArg {
            name: "save_dir",
            description: "Local directory for the downloaded reports; default — ask the user.",
            required: false,
        },
    ],
    render: render_monthly_report,
};

fn render_monthly_report(args: &BTreeMap<String, String>) -> String {
    let month = match arg(args, "month") {
        Some(m) => format!("the month {m}"),
        None => "the previous month (work out YYYY-MM from today's date)".to_string(),
    };
    let package = match arg(args, "package_name") {
        Some(p) => format!("app {p}"),
        None => "every app of the account (find them with `app_overview` without packageName)"
            .to_string(),
    };
    let dir = match arg(args, "save_dir") {
        Some(d) => format!("the directory {d}"),
        None => "a directory the user chooses".to_string(),
    };
    format!(
        "Prepare a report of revenue and installs for {month}: earnings and sales for the \
account, installs and subscriptions for {package}. Save the files into {dir}.

{ACCESS_NOTE} Toolsets used here: reports, apps.

{FILES_NOTE} The reports come from the Play Console bucket of the profile; if \
`report_download` says there is no bucket, ask the user for the pubsite_prod_... bucket name \
(Play Console > Download reports > Copy Cloud Storage URI) or to save it in the profile.

1. What exists: call `report_download` with mode list and the month (and kind earnings, \
sales, installs, subscriptions in turn). Earnings appear about the 5th of the next month; if \
they are missing, use the estimated sales report and say so.
2. Download: for each kind call `report_download` with mode download, the kind, the month, \
the package name for per-app kinds (installs: dimension overview, and country if the user wants \
a country split; subscriptions: per product_id) and a new file in {dir} as save_to. The tool \
returns rows, columns and a summary (totals by currency, countries, products), not the \
content: read the saved CSV locally for details.
3. Revenue: from earnings (or sales) give the totals per currency and, if the file has it, the \
converted total in the payout currency; split by app, product type (app, in-app, subscription) \
and the top countries; separate refunds, Google fees and taxes when the columns exist.
4. Installs: from the installs statistics give new user installs, uninstalls, active devices \
at month end and the change against the previous month (download the previous month too if the \
user wants the comparison).
5. Subscriptions: new subscriptions, cancellations and active subscribers per product, if \
the report exists.
6. Report a short summary with the numbers, the files used (paths) and caveats (estimated vs. \
final data, currencies not converted, data still being updated for the current month).

Financial reports are confidential: keep the numbers in this conversation and the saved files \
unless the user asks to share them."
    )
}

// ---------------------------------------------------------------------------------------
// internal_testing
// ---------------------------------------------------------------------------------------

const INTERNAL_TESTING: PromptDef = PromptDef {
    name: "internal_testing",
    title: "Hand a build to internal testers",
    description: "Share a test build quickly through internal app sharing, or release it on \
                  the internal testing track, and get APKs for devices. Explains which steps \
                  write or publish and confirms them with the user.",
    arguments: &[
        PACKAGE_NAME,
        PromptArg {
            name: "file",
            description: "Path to the .aab or .apk; default — ask the user.",
            required: false,
        },
    ],
    render: render_internal_testing,
};

fn render_internal_testing(args: &BTreeMap<String, String>) -> String {
    let package = required(args, "package_name");
    let file = match arg(args, "file") {
        Some(f) => format!("the file {f}"),
        None => "the build the user names (ask for the path to the .aab or .apk)".to_string(),
    };
    format!(
        "Give internal testers access to {file} of app {package}.

{ACCESS_NOTE} Toolsets used here: distribution, releases.

{FILES_NOTE}

Choose the way with the user:
- internal app sharing: a download link for one build, no release, no review, any version \
code (even one already used); testers must be allowed in Play Console (Internal app sharing \
settings) and turn on internal app sharing in the Play Store app;
- internal testing track: a real release for up to 100 testers from the track's tester list, \
updates through Google Play, the version code must be new.

A. Internal app sharing:
1. Call `internal_share` (write) with packageName {package} and the file. It uploads the build \
(resumable for large files) and returns downloadUrl, the certificate fingerprint and the \
SHA-256 values; check that the SHA-256 Google computed matches the local one.
2. Give the user the download link and remind them that it opens only for allowed testers.

B. Internal testing track:
1. Call `release_status` (packageName {package}) to see the internal track and the highest \
version code.
2. Testers: read the tester list of the track in an edit with `get_edit_testers` (track \
internal); changing it is `update_edit_testers` (write) and needs a commit.
3. Upload with `bundle_upload` (write) with track internal and release_status completed and \
release notes if the user has them. Without commit the validated edit stays open.
4. After the user's explicit confirmation publish it: commit true on a server with \
destructive access or `commit_edit` (destructive) with the edit id. Internal releases are \
available to testers within minutes.

C. APKs for devices without Google Play (optional): after the bundle is on Google Play call \
`apk_download` with the version code and mode list, then mode download with kind universal \
into a new file (or split APKs for a device). The tool reads only.

{EDIT_NOTE}

Report the link or the release, the version code and what testers have to do."
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use play_console_api::spec::{self, AccessLevel};

    use super::*;
    use crate::composite;

    /// Служебные инструменты сервера (не операции и не составные).
    const SERVER_TOOLS: [&str; 5] = [
        "api_search",
        "api_request",
        "list_toolsets",
        "enable_toolset",
        "disable_toolset",
    ];

    fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Только обязательные аргументы и все аргументы сразу.
    fn renders(prompt: &PromptDef) -> Vec<String> {
        let mut all_args = BTreeMap::new();
        let mut required = BTreeMap::new();
        for arg in prompt.arguments {
            all_args.insert(arg.name.to_string(), "42".to_string());
            if arg.required {
                required.insert(arg.name.to_string(), "42".to_string());
            }
        }
        vec![
            (prompt.render)(&required),
            (prompt.render)(&all_args),
            prompt.description.to_string(),
        ]
    }

    /// Слова в обратных кавычках, похожие на имена инструментов (параметры `--...` не берутся).
    fn backticked(text: &str) -> Vec<(String, String)> {
        let parts: Vec<&str> = text.split('`').collect();
        parts
            .iter()
            .enumerate()
            .skip(1)
            .step_by(2)
            .filter(|(_, w)| {
                !w.is_empty()
                    && w.starts_with(|c: char| c.is_ascii_lowercase())
                    && w.chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
            .map(|(i, w)| {
                let after = parts.get(i + 1).copied().unwrap_or_default();
                (w.to_string(), after.to_string())
            })
            .collect()
    }

    /// Уровень доступа и набор инструмента: операция или составной инструмент.
    fn tool(name: &str) -> Option<(AccessLevel, &'static str)> {
        spec::find(name)
            .map(|op| (op.access, op.toolset))
            .or_else(|| {
                composite::all()
                    .into_iter()
                    .find(|t| t.name == name)
                    .map(|t| (t.access, t.toolset))
            })
    }

    #[test]
    fn prompts_have_unique_names_and_arguments() {
        let prompts = all();
        let names: BTreeSet<_> = prompts.iter().map(|p| p.name).collect();
        assert_eq!(names.len(), prompts.len());
        for prompt in &prompts {
            assert!(!prompt.title.is_empty() && !prompt.description.is_empty());
            let args: BTreeSet<_> = prompt.arguments.iter().map(|a| a.name).collect();
            assert_eq!(args.len(), prompt.arguments.len(), "{}", prompt.name);
            if prompt.name != "monthly_report" {
                assert!(
                    prompt
                        .arguments
                        .iter()
                        .any(|a| a.name == "package_name" && a.required),
                    "{}",
                    prompt.name
                );
            }
        }
    }

    #[test]
    fn prompt_tool_names_exist() {
        let known: BTreeSet<String> = spec::operations()
            .iter()
            .map(|op| op.tool_name.to_string())
            .chain(composite::all().iter().map(|t| t.name.to_string()))
            .chain(SERVER_TOOLS.iter().map(|s| s.to_string()))
            .collect();
        for prompt in all() {
            let mut found = BTreeSet::new();
            for text in renders(&prompt) {
                assert!(!text.contains("<ask the user>"), "{}", prompt.name);
                for (name, _) in backticked(&text) {
                    assert!(
                        known.contains(&name),
                        "prompt {} mentions unknown tool `{name}`",
                        prompt.name
                    );
                    found.insert(name);
                }
            }
            assert!(
                found.len() > 4,
                "prompt {} mentions too few tools",
                prompt.name
            );
        }
    }

    /// Инструменты из промпта входят в наборы, которые промпт просит включить.
    #[test]
    fn prompt_tools_belong_to_listed_toolsets() {
        let slugs: BTreeSet<&str> = spec::toolsets().iter().map(|t| t.slug).collect();
        for prompt in all() {
            for text in renders(&prompt).into_iter().take(2) {
                let line = text
                    .split("Toolsets used here:")
                    .nth(1)
                    .and_then(|rest| rest.split('.').next())
                    .unwrap_or_else(|| panic!("prompt {} lists no toolsets", prompt.name));
                let listed: BTreeSet<&str> = line.split(',').map(str::trim).collect();
                for slug in &listed {
                    assert!(
                        slugs.contains(slug),
                        "{}: unknown toolset {slug}",
                        prompt.name
                    );
                }
                for (name, _) in backticked(&text) {
                    if let Some((_, toolset)) = tool(&name) {
                        assert!(
                            listed.contains(toolset),
                            "prompt {}: `{name}` is in toolset {toolset}, not in: {line}",
                            prompt.name
                        );
                    }
                }
            }
        }
    }

    /// Пометки `(write…)` и `(destructive…)` после имени совпадают с уровнем доступа, а
    /// промпты с инструментами destructive-уровня требуют явного подтверждения.
    #[test]
    fn access_marks_match_access_levels() {
        let mut marked = 0;
        for prompt in all() {
            for text in renders(&prompt).into_iter().take(2) {
                let mut destructive = false;
                for (name, after) in backticked(&text) {
                    let Some((access, _)) = tool(&name) else {
                        continue;
                    };
                    destructive |= access == AccessLevel::Destructive;
                    let after = after.trim_start();
                    let expected = if after.starts_with("(destructive") {
                        Some(AccessLevel::Destructive)
                    } else if after.starts_with("(write") {
                        Some(AccessLevel::Write)
                    } else {
                        None
                    };
                    if let Some(expected) = expected {
                        assert_eq!(access, expected, "prompt {}: `{name}`", prompt.name);
                        marked += 1;
                    } else {
                        // Без пометки упоминаются только инструменты чтения или уже
                        // помеченные в этом же тексте.
                        assert!(
                            access == AccessLevel::Read || text.contains(&format!("`{name}` (")),
                            "prompt {}: `{name}` needs an access mark",
                            prompt.name
                        );
                    }
                }
                if destructive {
                    assert!(
                        text.contains("explicit") && text.contains("destructive access"),
                        "prompt {} must ask for an explicit confirmation",
                        prompt.name
                    );
                }
            }
        }
        assert!(marked > 10);
    }

    #[test]
    fn render_uses_arguments_and_defaults() {
        let release = render_prepare_release(&args(&[("package_name", "com.example.app")]));
        assert!(release.contains("com.example.app"));
        assert!(release.contains("internal track"));
        assert!(release.contains("enable_toolset"));
        let release = render_prepare_release(&args(&[
            ("package_name", "com.example.app"),
            ("track", "beta"),
            ("file", "app/build/app.aab"),
        ]));
        assert!(release.contains("beta track from the file app/build/app.aab"));

        let rollout = render_staged_rollout(&args(&[("package_name", "a")]));
        assert!(rollout.contains("1, 5, 10, 20, 50, 100"));
        assert!(rollout.contains("fromTrack beta"));
        let rollout = render_staged_rollout(&args(&[
            ("package_name", "a"),
            ("version_code", "120"),
            ("steps", "10, 100"),
        ]));
        assert!(rollout.contains("version code 120"));
        assert!(rollout.contains("10, 100 percent"));

        let reviews = render_triage_reviews(&args(&[("package_name", "a")]));
        assert!(!reviews.contains("translationLanguage"));
        let reviews = render_triage_reviews(&args(&[
            ("package_name", "a"),
            ("translation_language", "en"),
        ]));
        assert!(reviews.contains("translationLanguage en"));

        let report = render_monthly_report(&BTreeMap::new());
        assert!(report.contains("previous month"));
        assert!(report.contains("`app_overview`"));
        let report = render_monthly_report(&args(&[("month", "2026-10"), ("package_name", "a")]));
        assert!(report.contains("the month 2026-10"));
        assert!(report.contains("app a"));
    }

    #[test]
    fn missing_required_arg_is_visible() {
        // `get` отклоняет вызов без обязательного аргумента; если рендер всё же вызван,
        // текст не должен молча подставить пустое значение.
        let text = render_triage_reviews(&BTreeMap::new());
        assert!(text.contains("<ask the user>"));
        let blank = render_listing_update(&args(&[("package_name", "a"), ("dir", "  ")]));
        assert!(blank.contains("<ask the user>"));
    }

    fn request(name: &str, value: Value) -> GetPromptRequestParams {
        let mut request = GetPromptRequestParams::new(name);
        if let Value::Object(map) = value {
            request = request.with_arguments(map);
        }
        request
    }

    #[test]
    fn get_checks_arguments() {
        let prompts = all();
        let ok = get(
            &prompts,
            request(
                "listing_update",
                serde_json::json!({"package_name": "a", "dir": "m"}),
            ),
        )
        .unwrap();
        assert_eq!(ok.messages.len(), 1);

        let err = get(
            &prompts,
            request("listing_update", serde_json::json!({"package_name": "a"})),
        )
        .unwrap_err();
        assert!(err.message.contains("`dir`"), "{}", err.message);
        let err = get(
            &prompts,
            request(
                "listing_update",
                serde_json::json!({"package_name": "a", "dir": " "}),
            ),
        )
        .unwrap_err();
        assert!(err.message.contains("`dir`"), "{}", err.message);
        let err = get(
            &prompts,
            request(
                "triage_reviews",
                serde_json::json!({"package_name": "a", "x": "1"}),
            ),
        )
        .unwrap_err();
        assert!(err.message.contains("no argument `x`"), "{}", err.message);
        let err = get(&prompts, request("nope", Value::Null)).unwrap_err();
        assert!(err.message.contains("unknown prompt"), "{}", err.message);
    }
}
