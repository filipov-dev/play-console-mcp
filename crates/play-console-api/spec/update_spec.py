#!/usr/bin/env python3
"""Обновление снимков discovery-документов Google Play API.

Использование (из любого каталога; `-I` — изолированный режим интерпретатора):

    python3 -I crates/play-console-api/spec/update_spec.py            # скачать и записать
    python3 -I crates/play-console-api/spec/update_spec.py --check    # только отчёт
    python3 -I crates/play-console-api/spec/update_spec.py --from-dir DIR

Скрипт:
1. берёт список сервисов из `spec/overlay.toml` (секция `[[apis]]`: slug, версия, файл;
   `manual = true` — ручной снимок, он пропускается без сети);
2. скачивает документы `https://<service>.googleapis.com/$discovery/rest?version=<v>`
   (с повторами и таймаутом; или читает `DIR/<файл снимка>` с `--from-dir`) и проверяет
   `name` и `version`;
3. сравнивает их со снимками без учёта полей, которые меняются без изменения API:
   ревизия (`revision`, `etag`) не в счёт совсем, тексты (`description`,
   `enumDescriptions`, заголовки и ссылки на документацию) — отдельный раздел отчёта
   «изменились только описания». Изменения API: добавленные, удалённые и ставшие
   устаревшими методы, смена HTTP-метода или пути, добавленные, пропавшие и изменённые
   параметры, схемы и их поля, прочие поля методов и документа, ресурсы без набора и
   ресурсы набора, которых больше нет;
4. записывает снимки байт в байт и SHA-256 рядом (`<файл>.sha256`), если изменилось
   что-то кроме ревизии;
5. собирает крейт с переменной `PLAY_CONSOLE_SPEC_REPORT` до и после замены и сравнивает
   имена инструментов: пропавшие и сменившиеся имена ломают клиентов (`--no-build` — без этого).

С `--check` снимки не меняются (для сравнения имён они подменяются на время сборки и
возвращаются на место). Коды выхода: 0 — API не изменились (в том числе изменились только
ревизии и описания) или снимки записаны; 3 — `--check` нашёл изменения API; 4 — документ не
удалось скачать (сеть, HTTP-ошибка после повторов); 1 — другая ошибка (неверный документ,
ошибки генератора).

Только стандартная библиотека Python 3.10+.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

SPEC_DIR = Path(__file__).resolve().parent
CRATE_DIR = SPEC_DIR.parent
OVERLAY = SPEC_DIR / "overlay.toml"
REPORT_ENV = "PLAY_CONSOLE_SPEC_REPORT"
DISCOVERY_URL = "https://{host}.googleapis.com/$discovery/rest?version={version}"
TIMEOUT = 60
ATTEMPTS = 3
RETRY_DELAY = 5
EXIT_ERROR = 1
EXIT_DIFF = 3
EXIT_FETCH = 4

# Поля документа, которые Google меняет без изменения API: ревизия почти каждый день.
VOLATILE_KEYS = frozenset({"revision", "etag"})
# Тексты для людей на любой глубине документа.
DOC_KEYS = frozenset({"description", "enumDescriptions"})
# Тексты и оформление верхнего уровня документа.
TOP_DOC_KEYS = frozenset(
    {"title", "canonicalName", "documentationLink", "icons", "ownerName", "ownerDomain"}
)
# Ключи, значение которых — словарь «имя → объект»: имена в нём (свойство схемы
# `description`, параметр `title`) — часть API, а не тексты.
NAME_MAPS = frozenset({"resources", "methods", "schemas", "properties", "parameters", "scopes"})
# Сколько путей изменённых описаний показывать в отчёте по одному документу.
DOC_PATHS_SHOWN = 20


class FetchError(Exception):
    """Документ не удалось скачать: сеть, таймаут, HTTP-ошибка после повторов."""


def load_overlay() -> tuple[list[dict], dict[str, str]]:
    """Сервисы (`[[apis]]`) и ресурсы наборов: ресурс → slug набора (`[[toolsets]]`)."""
    raw = OVERLAY.read_text(encoding="utf-8")
    try:
        import tomllib  # Python 3.11+
    except ModuleNotFoundError:
        return parse_overlay_subset(raw)
    data = tomllib.loads(raw)
    resources = {
        r: t.get("slug", "") for t in data.get("toolsets", []) for r in t.get("resources", [])
    }
    return data["apis"], resources


def parse_overlay_subset(raw: str) -> tuple[list[dict], dict[str, str]]:
    """Разбор нужной скрипту части дополнения без `tomllib` (Python 3.10).

    Понимает только то, что в дополнении есть: таблицы `[[apis]]` с ключами-строками,
    `slug` и массивы строк `resources = [...]` в `[[toolsets]]`.
    """
    apis: list[dict] = []
    resources: dict[str, str] = {}
    section = None
    slug = ""
    in_resources = False

    def add(line: str) -> None:
        for resource in re.findall(r'"([^"]+)"', line):
            resources[resource] = slug

    for line in raw.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if in_resources:
            add(line)
            if "]" in line:
                in_resources = False
            continue
        header = re.fullmatch(r"\[\[?([^\]]+)\]\]?", line)
        if header:
            section = header.group(1).strip()
            if line.startswith("[[") and section == "apis":
                apis.append({})
            if section == "toolsets":
                slug = ""
            continue
        key_value = re.fullmatch(r'([A-Za-z_]+)\s*=\s*(.+)', line)
        if not key_value:
            continue
        key, value = key_value.groups()
        if section == "apis" and apis and value.startswith('"'):
            apis[-1][key] = json.loads(value)
        elif section == "apis" and apis and value in ("true", "false"):
            apis[-1][key] = value == "true"
        elif section == "toolsets" and key == "slug" and value.startswith('"'):
            slug = json.loads(value)
        elif section == "toolsets" and key == "resources":
            add(value)
            in_resources = "]" not in value
    return apis, resources


def download(url: str, attempts: int = ATTEMPTS, delay: float = RETRY_DELAY) -> bytes:
    """GET с таймаутом; сеть, таймаут, `429` и `5xx` повторяются с растущей паузой."""
    request = urllib.request.Request(url, headers={"User-Agent": "play-console-mcp update_spec"})
    last = ""
    for attempt in range(1, attempts + 1):
        try:
            with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
                return response.read()
        except urllib.error.HTTPError as err:
            last = f"HTTP {err.code} {err.reason}"
            err.close()
            if err.code != 429 and err.code < 500:
                break
        except (urllib.error.URLError, http.client.HTTPException, OSError) as err:
            last = str(getattr(err, "reason", err)) or type(err).__name__
        if attempt < attempts:
            print(f"{url}: {last}, повтор через {delay:g} с", file=sys.stderr)
            time.sleep(delay)
            delay *= 3
    raise FetchError(f"{url}: {last}")


def fetch(api: dict, from_dir: Path | None) -> bytes:
    if from_dir is not None:
        return (from_dir / api["file"]).read_bytes()
    return download(DISCOVERY_URL.format(host=api["slug"].lower(), version=api["version"]))


def walk(resources: dict, prefix: str, out: dict, owners: dict[str, str]) -> None:
    for name, resource in resources.items():
        path = f"{prefix}.{name}"
        for method in resource.get("methods", {}).values():
            out[method["id"]] = method
            owners[method["id"]] = path
        walk(resource.get("resources", {}), path, out, owners)


def methods_of(doc: dict) -> tuple[dict[str, dict], dict[str, str]]:
    """`id` метода → метод; `id` метода → ресурс (`androidpublisher.edits.tracks`).

    Ресурс — путь по ключам `resources` от имени сервиса, как в генераторе (`build.rs`):
    по нему метод попадает в набор инструментов.
    """
    out: dict[str, dict] = {}
    owners: dict[str, str] = {}
    walk(doc.get("resources", {}), doc.get("name", ""), out, owners)
    return out, owners


def route(method: dict) -> str:
    return f"{method.get('httpMethod')} /{method.get('path')}"


def strip(value, drop: frozenset[str]):
    """Копия значения без ключей `drop` вне словарей имён (`NAME_MAPS`)."""
    if isinstance(value, list):
        return [strip(item, drop) for item in value]
    if not isinstance(value, dict):
        return value
    out = {}
    for key, item in value.items():
        if key in drop:
            continue
        if key in NAME_MAPS and isinstance(item, dict):
            out[key] = {name: strip(obj, drop) for name, obj in item.items()}
        else:
            out[key] = strip(item, drop)
    return out


def normalize(doc: dict, texts: bool = True) -> dict:
    """Документ без ревизии и (с `texts`) без описаний: равенство значит «API то же»."""
    top = {k: v for k, v in doc.items() if k not in VOLATILE_KEYS}
    if not texts:
        return top
    top = {k: v for k, v in top.items() if k not in TOP_DOC_KEYS}
    return strip(top, DOC_KEYS)


def text_paths(old, new, path: str = "", top: bool = True, names: bool = False) -> list[str]:
    """Пути изменённых текстов (`DOC_KEYS`, `TOP_DOC_KEYS`) между двумя документами."""
    if not (isinstance(old, dict) and isinstance(new, dict)):
        if isinstance(old, list) and isinstance(new, list) and len(old) == len(new):
            out = []
            for i, (a, b) in enumerate(zip(old, new)):
                out += text_paths(a, b, f"{path}[{i}]", False)
            return out
        return []
    out = []
    for key in sorted(old.keys() | new.keys()):
        here = f"{path}.{key}" if path else key
        if key not in old or key not in new:
            if not names and (key in DOC_KEYS or (top and key in TOP_DOC_KEYS)):
                out.append(here)
            continue
        a, b = old[key], new[key]
        if names:
            out += text_paths(a, b, here, False)
        elif key in DOC_KEYS or (top and key in TOP_DOC_KEYS):
            if a != b:
                out.append(here)
        else:
            out += text_paths(a, b, here, False, key in NAME_MAPS)
    return out


def changed_fields(old: dict, new: dict, skip: frozenset[str] = frozenset()) -> list[str]:
    return sorted(k for k in old.keys() | new.keys() if k not in skip and old.get(k) != new.get(k))


def map_changes(old: dict, new: dict) -> str:
    """`+добавленные -удалённые ~изменённые` ключи двух словарей имён."""
    parts = [f"+{k}" for k in sorted(new.keys() - old.keys())]
    parts += [f"-{k}" for k in sorted(old.keys() - new.keys())]
    parts += [f"~{k}" for k in sorted(old.keys() & new.keys()) if old[k] != new[k]]
    return " ".join(parts)


def compare(old: dict, new: dict, toolsets: dict[str, str]) -> list[tuple[str, list[str]]]:
    """Разделы отчёта об изменениях API (тексты и ревизия не учитываются).

    `toolsets` — ресурс → набор из дополнения: у нового метода видно, в какой набор он
    попадёт, или что набора у его ресурса нет.
    """
    raw_new_methods, _ = methods_of(new)
    raw_old_methods, _ = methods_of(old)
    old, new = normalize(old), normalize(new)
    old_methods, _ = methods_of(old)
    new_methods, new_owners = methods_of(new)
    common = sorted(old_methods.keys() & new_methods.keys())

    def placed(method_id: str) -> str:
        resource = new_owners[method_id]
        toolset = toolsets.get(resource)
        return f"набор {toolset}" if toolset else f"ресурс {resource} без набора"

    params_added, params_removed, params_changed, methods_changed = [], [], [], []
    for method_id in common:
        before = old_methods[method_id].get("parameters", {})
        after = new_methods[method_id].get("parameters", {})
        params_added += [
            f"{method_id}: {p} ({after[p].get('location')}, {after[p].get('type')}"
            f"{', required' if after[p].get('required') else ''})"
            for p in sorted(after.keys() - before.keys())
        ]
        params_removed += [f"{method_id}: {p}" for p in sorted(before.keys() - after.keys())]
        params_changed += [
            f"{method_id}: {p} ({', '.join(changed_fields(before[p], after[p]))})"
            for p in sorted(before.keys() & after.keys())
            if before[p] != after[p]
        ]
        fields = changed_fields(
            old_methods[method_id],
            new_methods[method_id],
            frozenset({"parameters", "httpMethod", "path", "deprecated"}),
        )
        if fields:
            methods_changed.append(f"{method_id}: {', '.join(fields)}")

    old_schemas, new_schemas = old.get("schemas", {}), new.get("schemas", {})
    schemas_changed = []
    for name in sorted(old_schemas.keys() & new_schemas.keys()):
        before, after = old_schemas[name], new_schemas[name]
        if before == after:
            continue
        parts = []
        props = map_changes(before.get("properties", {}), after.get("properties", {}))
        if props:
            parts.append(f"поля {props}")
        other = changed_fields(before, after, frozenset({"properties"}))
        if other:
            parts.append(", ".join(other))
        schemas_changed.append(f"{name}: {'; '.join(parts)}")

    document = []
    for key in changed_fields(old, new, frozenset({"resources", "schemas"})):
        if key == "parameters":
            document.append(f"общие параметры: {map_changes(old.get(key, {}), new.get(key, {}))}")
        else:
            document.append(key)

    return [
        (
            "методы добавлены",
            [
                f"{i} {route(new_methods[i])} ({placed(i)})"
                for i in sorted(new_methods.keys() - old_methods.keys())
            ],
        ),
        (
            "методы удалены",
            [f"{i} {route(old_methods[i])}" for i in sorted(old_methods.keys() - new_methods.keys())],
        ),
        (
            "методы стали устаревшими",
            [
                i
                for i in common
                if raw_new_methods[i].get("deprecated") and not raw_old_methods[i].get("deprecated")
            ],
        ),
        (
            "методы перестали быть устаревшими",
            [
                i
                for i in common
                if raw_old_methods[i].get("deprecated") and not raw_new_methods[i].get("deprecated")
            ],
        ),
        (
            "методы сменили HTTP-метод или путь",
            [
                f"{i}: {route(old_methods[i])} -> {route(new_methods[i])}"
                for i in common
                if route(old_methods[i]) != route(new_methods[i])
            ],
        ),
        ("методы изменились (поля)", methods_changed),
        ("параметры добавлены", params_added),
        ("параметры удалены", params_removed),
        ("параметры изменились (поля)", params_changed),
        ("схемы добавлены", sorted(new_schemas.keys() - old_schemas.keys())),
        ("схемы удалены", sorted(old_schemas.keys() - new_schemas.keys())),
        ("схемы изменились", schemas_changed),
        ("изменились поля документа", document),
    ]


@dataclass
class Diff:
    """Результат сравнения снимка со свежим документом.

    `kind`: `same` — содержимое то же; `revision` — изменилась только ревизия;
    `texts` — изменились только описания (и, возможно, ревизия); `api` — изменился API.
    """

    kind: str
    texts: list[str] = field(default_factory=list)
    sections: list[tuple[str, list[str]]] = field(default_factory=list)


def classify(old: dict, new: dict, toolsets: dict[str, str]) -> Diff:
    if old == new:
        return Diff("same")
    bare_old, bare_new = normalize(old, texts=False), normalize(new, texts=False)
    if bare_old == bare_new:
        return Diff("revision")
    texts = text_paths(bare_old, bare_new)
    if normalize(old) == normalize(new):
        return Diff("texts", texts)
    sections = compare(old, new, toolsets)
    if not any(items for _, items in sections):
        # Изменение, которое разделы не разбирают (например, ресурс без методов):
        # показываем пути, чтобы тревога не была пустой.
        sections.append(("прочие изменения", diff_paths(normalize(old), normalize(new))))
    return Diff("api", texts, sections)


def diff_paths(old, new, path: str = "") -> list[str]:
    """Пути всех различий двух JSON-значений."""
    if isinstance(old, dict) and isinstance(new, dict):
        out = []
        for key in sorted(old.keys() | new.keys()):
            here = f"{path}.{key}" if path else key
            if key not in old or key not in new:
                out.append(here)
            else:
                out += diff_paths(old[key], new[key], here)
        return out
    if isinstance(old, list) and isinstance(new, list) and len(old) == len(new):
        out = []
        for i, (a, b) in enumerate(zip(old, new)):
            out += diff_paths(a, b, f"{path}[{i}]")
        return out
    return [] if old == new else [path]


def print_section(title: str, items: list[str], limit: int | None = None) -> None:
    if not items:
        return
    print(f"  {title}: {len(items)}")
    shown = items if limit is None else items[:limit]
    for item in shown:
        print(f"    {item}")
    if len(shown) < len(items):
        print(f"    ... и ещё {len(items) - len(shown)}")


def print_diff(diff: Diff) -> None:
    if diff.kind == "same":
        print("  снимок не изменился")
    elif diff.kind == "revision":
        print("  изменилась только ревизия")
    elif diff.kind == "texts":
        print_section("изменились только описания", diff.texts, DOC_PATHS_SHOWN)
    else:
        print("  изменения API:")
        for title, items in diff.sections:
            print_section(title, items)
        print_section("изменились описания", diff.texts, DOC_PATHS_SHOWN)


def build_report(label: str) -> dict | None:
    """Собирает крейт и возвращает отчёт генератора (он пишется и при ошибках)."""
    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp) / "report.json"
        env = dict(os.environ, **{REPORT_ENV: str(report)})
        proc = subprocess.run(
            ["cargo", "build", "-p", "play-console-api", "--quiet"],
            cwd=CRATE_DIR,
            env=env,
            capture_output=True,
            text=True,
        )
        if not report.exists():
            print(f"[{label}] сборка не дала отчёта:\n{proc.stderr}", file=sys.stderr)
            return None
        data = json.loads(report.read_text(encoding="utf-8"))
        if proc.returncode != 0 and not data.get("errors"):
            print(f"[{label}] сборка упала:\n{proc.stderr}", file=sys.stderr)
        return data


def write_snapshot(path: Path, raw: bytes) -> str:
    digest = hashlib.sha256(raw).hexdigest()
    path.write_bytes(raw)
    path.with_name(path.name + ".sha256").write_text(f"{digest}  {path.name}\n", encoding="utf-8")
    return digest


def compare_tools(before: dict, after: dict) -> None:
    old_tools = {t["operation_id"]: t["tool"] for t in before["tools"]}
    new_tools = {t["operation_id"]: t["tool"] for t in after["tools"]}
    print("\nинструменты:")
    print_section(
        "имена сменились (ломает клиентов)",
        [
            f"{old_tools[i]} -> {new_tools[i]} ({i})"
            for i in sorted(old_tools.keys() & new_tools.keys())
            if old_tools[i] != new_tools[i]
        ],
    )
    print_section(
        "инструменты пропали (ломает клиентов)",
        sorted(f"{old_tools[i]} ({i})" for i in old_tools.keys() - new_tools.keys()),
    )
    print_section(
        "новые инструменты",
        sorted(f"{new_tools[i]} ({i})" for i in new_tools.keys() - old_tools.keys()),
    )
    print(
        f"  всего: было {before['tools_total']}, стало {after['tools_total']}; "
        f"исключено: было {before['excluded_total']}, стало {after['excluded_total']}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--check", action="store_true", help="только отчёт, снимки не менять")
    parser.add_argument(
        "--from-dir", type=Path, help="читать документы из каталога вместо сети"
    )
    parser.add_argument(
        "--no-build", action="store_true", help="не собирать крейт (без сравнения имён)"
    )
    args = parser.parse_args()

    apis, toolsets = load_overlay()
    fresh: dict[Path, bytes] = {}
    all_owners: set[str] = set()
    api_changed: list[str] = []
    for api in apis:
        snapshot = SPEC_DIR / api["file"]
        # Ручной снимок (`manual = true` в [[apis]]): Google не отдаёт discovery-документ,
        # файл составлен по справочнику API и меняется только руками.
        if api.get("manual"):
            print(
                f"{api['slug']} {api['version']}: ручной снимок, пропущен "
                "(не скачивается и не перезаписывается)"
            )
            continue
        try:
            raw = fetch(api, args.from_dir)
        except FetchError as err:
            print(f"{api['slug']} {api['version']}: документ не скачан: {err}", file=sys.stderr)
            return EXIT_FETCH
        except OSError as err:
            print(f"{api['slug']} {api['version']}: {err}", file=sys.stderr)
            return EXIT_ERROR
        try:
            new = json.loads(raw)
        except (json.JSONDecodeError, UnicodeDecodeError) as err:
            print(f"{api['slug']} {api['version']}: не JSON: {err}", file=sys.stderr)
            return EXIT_ERROR
        if (
            not isinstance(new, dict)
            or new.get("name") != api["slug"]
            or new.get("version") != api["version"]
        ):
            got = (new.get("name"), new.get("version")) if isinstance(new, dict) else type(new)
            print(f"{api['slug']}: получен документ {got}", file=sys.stderr)
            return EXIT_ERROR
        methods, owners = methods_of(new)
        all_owners |= set(owners.values())
        old_raw = snapshot.read_bytes() if snapshot.exists() else b""
        old = json.loads(old_raw) if old_raw else {"name": api["slug"]}
        print(
            f"{api['slug']} {api['version']}: ревизия {old.get('revision')} -> "
            f"{new.get('revision')}, методов {len(methods)}"
        )
        # Google отдаёт ключи JSON в произвольном порядке: байты двух загрузок одной
        # ревизии различаются. Сравнивается содержимое; снимок, у которого изменилась
        # только ревизия, не перезаписывается.
        diff = classify(old, new, toolsets)
        print_diff(diff)
        if diff.kind in ("texts", "api"):
            fresh[snapshot] = raw
        if diff.kind == "api":
            api_changed.append(api["slug"])

    mapped = set(toolsets)
    print_section(
        "ресурсы без набора (добавьте в resources [[toolsets]] spec/overlay.toml)",
        sorted(all_owners - mapped),
    )
    print_section("ресурсы наборов, которых нет в документах", sorted(mapped - all_owners))

    if args.check and not api_changed:
        print(
            "\nитог: API не изменились"
            + (" (изменились только ревизии и описания)" if fresh else "")
        )
        return 0
    if not fresh:
        print("\nитог: снимки актуальны")
        return 0

    build = not args.no_build and (api_changed or not args.check)
    before = build_report("до") if build else None
    originals = {path: path.read_bytes() if path.exists() else None for path in fresh}
    checksums = {
        path: (path.with_name(path.name + ".sha256").read_bytes()
               if path.with_name(path.name + ".sha256").exists() else None)
        for path in fresh
    }
    if build or not args.check:
        for path, raw in fresh.items():
            digest = write_snapshot(path, raw)
            if not args.check:
                print(f"записан {path.relative_to(CRATE_DIR)} (sha256 {digest})")
    try:
        after = build_report("после") if build else None
    finally:
        if args.check:
            for path, raw in originals.items():
                checksum = path.with_name(path.name + ".sha256")
                if raw is None:
                    path.unlink(missing_ok=True)
                else:
                    path.write_bytes(raw)
                if checksums[path] is None:
                    checksum.unlink(missing_ok=True)
                else:
                    checksum.write_bytes(checksums[path])

    if before and after:
        compare_tools(before, after)
    status = EXIT_DIFF if args.check else 0
    if after and after.get("errors"):
        print_section("ошибки генератора (поправьте spec/overlay.toml)", after["errors"])
        status = EXIT_ERROR
    if args.check:
        print(
            f"\nитог: изменились API: {', '.join(api_changed)}; снимки устарели, файлы не "
            "изменены. Обновление: python3 -I crates/play-console-api/spec/update_spec.py"
        )
    else:
        print(
            "\nдальше: cargo test -p play-console-api; изменения снапшотов — "
            "INSTA_UPDATE=always cargo test -p play-console-api"
        )
    return status


if __name__ == "__main__":
    sys.exit(main())
