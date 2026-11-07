#!/usr/bin/env python3
"""Обновление снимков discovery-документов Google Play API.

Использование (из любого каталога; `-I` — изолированный режим интерпретатора):

    python3 -I crates/play-console-api/spec/update_spec.py            # скачать и записать
    python3 -I crates/play-console-api/spec/update_spec.py --check    # только отчёт
    python3 -I crates/play-console-api/spec/update_spec.py --from-dir DIR

Скрипт:
1. берёт список сервисов из `spec/overlay.toml` (секция `[[apis]]`: slug, версия, файл);
2. скачивает документы `https://<service>.googleapis.com/$discovery/rest?version=<v>`
   (или читает `DIR/<файл снимка>` с `--from-dir`) и проверяет `name` и `version`;
3. сравнивает их со снимками: добавленные, удалённые и ставшие устаревшими методы,
   методы со сменой HTTP-метода или пути, добавленные и пропавшие параметры, ресурсы
   без набора и ресурсы набора, которых больше нет;
4. записывает снимки байт в байт и SHA-256 рядом (`<файл>.sha256`);
5. собирает крейт с переменной `PLAY_CONSOLE_SPEC_REPORT` до и после замены и сравнивает
   имена инструментов: пропавшие и сменившиеся имена ломают клиентов (`--no-build` — без этого).

С `--check` снимки не меняются (для сравнения имён они подменяются на время сборки и
возвращаются на место). Коды выхода: 0 — снимки совпадают (или записаны), 3 — `--check`
нашёл расхождения, 1 — ошибка (сеть, неверный документ, ошибки генератора).

Только стандартная библиотека Python 3.10+.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path

SPEC_DIR = Path(__file__).resolve().parent
CRATE_DIR = SPEC_DIR.parent
OVERLAY = SPEC_DIR / "overlay.toml"
REPORT_ENV = "PLAY_CONSOLE_SPEC_REPORT"
DISCOVERY_URL = "https://{host}.googleapis.com/$discovery/rest?version={version}"
TIMEOUT = 60
EXIT_DIFF = 3


def load_overlay() -> tuple[list[dict], set[str]]:
    """Сервисы (`[[apis]]`) и ресурсы наборов (`resources` в `[[toolsets]]`)."""
    raw = OVERLAY.read_text(encoding="utf-8")
    try:
        import tomllib  # Python 3.11+
    except ModuleNotFoundError:
        return parse_overlay_subset(raw)
    data = tomllib.loads(raw)
    resources = {r for t in data.get("toolsets", []) for r in t.get("resources", [])}
    return data["apis"], resources


def parse_overlay_subset(raw: str) -> tuple[list[dict], set[str]]:
    """Разбор нужной скрипту части дополнения без `tomllib` (Python 3.10).

    Понимает только то, что в дополнении есть: таблицы `[[apis]]` с ключами-строками
    и массивы строк `resources = [...]` в `[[toolsets]]`.
    """
    apis: list[dict] = []
    resources: set[str] = set()
    section = None
    in_resources = False
    for line in raw.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if in_resources:
            resources.update(re.findall(r'"([^"]+)"', line))
            if "]" in line:
                in_resources = False
            continue
        header = re.fullmatch(r"\[\[?([^\]]+)\]\]?", line)
        if header:
            section = header.group(1).strip()
            if line.startswith("[[") and section == "apis":
                apis.append({})
            continue
        key_value = re.fullmatch(r'([A-Za-z_]+)\s*=\s*(.+)', line)
        if not key_value:
            continue
        key, value = key_value.groups()
        if section == "apis" and apis and value.startswith('"'):
            apis[-1][key] = json.loads(value)
        elif section == "toolsets" and key == "resources":
            resources.update(re.findall(r'"([^"]+)"', value))
            in_resources = "]" not in value
    return apis, resources


def fetch(api: dict, from_dir: Path | None) -> bytes:
    if from_dir is not None:
        return (from_dir / api["file"]).read_bytes()
    url = DISCOVERY_URL.format(host=api["slug"].lower(), version=api["version"])
    request = urllib.request.Request(url, headers={"User-Agent": "play-console-mcp update_spec"})
    with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
        if response.status != 200:
            raise RuntimeError(f"{url}: HTTP {response.status}")
        return response.read()


def walk(resources: dict, prefix: str, out: dict, owners: set[str]) -> None:
    for name, resource in resources.items():
        path = f"{prefix}.{name}"
        methods = resource.get("methods", {})
        if methods:
            owners.add(path)
        for method in methods.values():
            out[method["id"]] = method
        walk(resource.get("resources", {}), path, out, owners)


def methods_of(doc: dict) -> tuple[dict[str, dict], set[str]]:
    """`id` метода → метод; ресурсы с методами (`androidpublisher.edits.tracks`)."""
    out: dict[str, dict] = {}
    owners: set[str] = set()
    walk(doc.get("resources", {}), doc["name"], out, owners)
    return out, owners


def route(method: dict) -> str:
    return f"{method['httpMethod']} /{method['path']}"


def compare(old: dict, new: dict) -> list[tuple[str, list[str]]]:
    """Разделы отчёта о различиях двух версий документа."""
    old_methods, _ = methods_of(old)
    new_methods, _ = methods_of(new)
    common = sorted(old_methods.keys() & new_methods.keys())
    params_added, params_removed = [], []
    for method_id in common:
        before = old_methods[method_id].get("parameters", {})
        after = new_methods[method_id].get("parameters", {})
        params_added += [f"{method_id}: {p}" for p in sorted(after.keys() - before.keys())]
        params_removed += [f"{method_id}: {p}" for p in sorted(before.keys() - after.keys())]
    return [
        (
            "методы добавлены",
            [f"{i} {route(new_methods[i])}" for i in sorted(new_methods.keys() - old_methods.keys())],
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
                if new_methods[i].get("deprecated") and not old_methods[i].get("deprecated")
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
        ("параметры добавлены", params_added),
        ("параметры удалены", params_removed),
        (
            "схемы добавлены",
            sorted(new.get("schemas", {}).keys() - old.get("schemas", {}).keys()),
        ),
        (
            "схемы удалены",
            sorted(old.get("schemas", {}).keys() - new.get("schemas", {}).keys()),
        ),
    ]


def print_section(title: str, items: list[str]) -> None:
    if not items:
        return
    print(f"  {title}: {len(items)}")
    for item in items:
        print(f"    {item}")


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

    apis, mapped = load_overlay()
    fresh: dict[Path, bytes] = {}
    all_owners: set[str] = set()
    changed = False
    for api in apis:
        snapshot = SPEC_DIR / api["file"]
        try:
            raw = fetch(api, args.from_dir)
            new = json.loads(raw)
        except (OSError, RuntimeError, json.JSONDecodeError) as err:
            print(f"{api['slug']} {api['version']}: {err}", file=sys.stderr)
            return 1
        if new.get("name") != api["slug"] or new.get("version") != api["version"]:
            print(
                f"{api['slug']}: получен документ {new.get('name')} {new.get('version')}",
                file=sys.stderr,
            )
            return 1
        _, owners = methods_of(new)
        all_owners |= owners
        old_raw = snapshot.read_bytes() if snapshot.exists() else b""
        old = json.loads(old_raw) if old_raw else {"name": api["slug"]}
        methods, _ = methods_of(new)
        print(
            f"{api['slug']} {api['version']}: ревизия {old.get('revision')} -> "
            f"{new.get('revision')}, методов {len(methods)}"
        )
        # Google отдаёт ключи JSON в произвольном порядке: байты двух загрузок одной
        # ревизии различаются. Сравнивается содержимое, снимок с тем же содержимым
        # не перезаписывается.
        if new == old:
            print("  снимок не изменился")
            continue
        changed = True
        fresh[snapshot] = raw
        for title, items in compare(old, new):
            print_section(title, items)

    print_section("ресурсы без набора (добавьте в resources [[toolsets]] spec/overlay.toml)",
                  sorted(all_owners - mapped))
    print_section("ресурсы наборов, которых нет в документах", sorted(mapped - all_owners))

    if not changed:
        return 0

    before = None if args.no_build else build_report("до")
    originals = {path: path.read_bytes() if path.exists() else None for path in fresh}
    checksums = {
        path: (path.with_name(path.name + ".sha256").read_bytes()
               if path.with_name(path.name + ".sha256").exists() else None)
        for path in fresh
    }
    for path, raw in fresh.items():
        digest = write_snapshot(path, raw)
        if not args.check:
            print(f"записан {path.relative_to(CRATE_DIR)} (sha256 {digest})")
    try:
        after = None if args.no_build else build_report("после")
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
        status = 1
    if args.check:
        print("\n--check: снимки устарели, файлы не изменены")
    else:
        print(
            "\nдальше: cargo test -p play-console-api; изменения снапшотов — "
            "INSTA_UPDATE=always cargo test -p play-console-api"
        )
    return status


if __name__ == "__main__":
    sys.exit(main())
