"""Офлайн-тесты сравнения снимков в update_spec.py (без сети и сборки).

    python3 -I -B -m unittest discover -s crates/play-console-api/spec -p 'test_*.py'

Документы — маленькие синтетические discovery-документы в коде теста.
"""

from __future__ import annotations

import contextlib
import copy
import io
import json
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

import update_spec as us

TOOLSETS = {"demo.items": "apps", "demo.items.notes": "apps"}


def document() -> dict:
    return {
        "kind": "discovery#restDescription",
        "discoveryVersion": "v1",
        "name": "demo",
        "version": "v1",
        "revision": "20260101",
        "etag": '"abc"',
        "title": "Demo API",
        "description": "Demo service.",
        "documentationLink": "https://example.com/docs",
        "rootUrl": "https://demo.example.com/",
        "servicePath": "",
        "parameters": {"alt": {"type": "string", "location": "query", "description": "Format."}},
        "resources": {
            "items": {
                "methods": {
                    "get": {
                        "id": "demo.items.get",
                        "httpMethod": "GET",
                        "path": "v1/items/{name}",
                        "description": "Gets an item.",
                        "parameters": {
                            "name": {
                                "type": "string",
                                "location": "path",
                                "required": True,
                                "description": "Item name.",
                            },
                            # Параметр с именем текстового поля — часть API.
                            "description": {"type": "string", "location": "query"},
                        },
                        "response": {"$ref": "Item"},
                    },
                    "list": {
                        "id": "demo.items.list",
                        "httpMethod": "GET",
                        "path": "v1/items",
                        "parameters": {},
                    },
                },
                "resources": {
                    "notes": {
                        "methods": {
                            "delete": {
                                "id": "demo.items.notes.delete",
                                "httpMethod": "DELETE",
                                "path": "v1/{+name}",
                            }
                        }
                    }
                },
            }
        },
        "schemas": {
            "Item": {
                "id": "Item",
                "type": "object",
                "description": "An item.",
                "properties": {
                    "name": {"type": "string", "description": "Name."},
                    # Поле схемы с именем `description` — часть API, не текст.
                    "description": {"type": "string", "description": "Item text."},
                    "state": {
                        "type": "string",
                        "enum": ["ON", "OFF"],
                        "enumDescriptions": ["On.", "Off."],
                    },
                },
            }
        },
    }


def section(diff: us.Diff, title: str) -> list[str]:
    return dict(diff.sections).get(title, [])


class ClassifyTest(unittest.TestCase):
    def setUp(self) -> None:
        self.old = document()
        self.new = copy.deepcopy(self.old)

    def classify(self) -> us.Diff:
        return us.classify(self.old, self.new, TOOLSETS)

    def test_same_content(self) -> None:
        # Порядок ключей JSON не важен: Google отдаёт их в произвольном порядке.
        self.new = json.loads(json.dumps(self.old, sort_keys=True))
        self.assertEqual(self.classify().kind, "same")

    def test_revision_only(self) -> None:
        self.new["revision"] = "20260202"
        self.new["etag"] = '"def"'
        diff = self.classify()
        self.assertEqual(diff.kind, "revision")
        self.assertEqual(diff.texts, [])

    def test_descriptions_only(self) -> None:
        self.new["revision"] = "20260202"
        self.new["title"] = "Demo API v2"
        self.new["documentationLink"] = "https://example.com/new-docs"
        self.new["parameters"]["alt"]["description"] = "Response format."
        items = self.new["resources"]["items"]["methods"]
        items["get"]["description"] = "Gets one item."
        items["get"]["parameters"]["name"]["description"] = "The item name."
        props = self.new["schemas"]["Item"]["properties"]
        props["state"]["enumDescriptions"] = ["Enabled.", "Disabled."]
        props["description"]["description"] = "Free text."
        del props["name"]["description"]
        diff = self.classify()
        self.assertEqual(diff.kind, "texts")
        self.assertEqual(
            diff.texts,
            [
                "documentationLink",
                "parameters.alt.description",
                "resources.items.methods.get.description",
                "resources.items.methods.get.parameters.name.description",
                "schemas.Item.properties.description.description",
                "schemas.Item.properties.name.description",
                "schemas.Item.properties.state.enumDescriptions",
                "title",
            ],
        )

    def test_property_named_description_is_api(self) -> None:
        del self.new["schemas"]["Item"]["properties"]["description"]
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(section(diff, "схемы изменились"), ["Item: поля -description"])

    def test_parameter_named_description_is_api(self) -> None:
        del self.new["resources"]["items"]["methods"]["get"]["parameters"]["description"]
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(section(diff, "параметры удалены"), ["demo.items.get: description"])

    def test_methods_added_and_removed(self) -> None:
        items = self.new["resources"]["items"]
        del items["methods"]["list"]
        items["methods"]["create"] = {
            "id": "demo.items.create",
            "httpMethod": "POST",
            "path": "v1/items",
            "description": "Creates an item.",
        }
        self.new["resources"]["labels"] = {
            "methods": {
                "list": {"id": "demo.labels.list", "httpMethod": "GET", "path": "v1/labels"}
            }
        }
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(
            section(diff, "методы добавлены"),
            [
                "demo.items.create POST /v1/items (набор apps)",
                "demo.labels.list GET /v1/labels (ресурс demo.labels без набора)",
            ],
        )
        self.assertEqual(section(diff, "методы удалены"), ["demo.items.list GET /v1/items"])
        # Описание нового метода не попадает в «изменились описания».
        self.assertEqual(diff.texts, [])

    def test_route_deprecation_and_method_fields(self) -> None:
        get = self.new["resources"]["items"]["methods"]["get"]
        get["path"] = "v1/{+name}"
        get["deprecated"] = True
        get["response"] = {"$ref": "ItemV2"}
        get["description"] = "Deprecated: use v2."
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(
            section(diff, "методы сменили HTTP-метод или путь"),
            ["demo.items.get: GET /v1/items/{name} -> GET /v1/{+name}"],
        )
        self.assertEqual(section(diff, "методы стали устаревшими"), ["demo.items.get"])
        self.assertEqual(section(diff, "методы изменились (поля)"), ["demo.items.get: response"])
        self.assertEqual(diff.texts, ["resources.items.methods.get.description"])

    def test_undeprecation(self) -> None:
        self.old["resources"]["items"]["methods"]["list"]["deprecated"] = True
        diff = self.classify()
        self.assertEqual(section(diff, "методы перестали быть устаревшими"), ["demo.items.list"])

    def test_parameters_and_schemas(self) -> None:
        params = self.new["resources"]["items"]["methods"]["get"]["parameters"]
        params["name"]["required"] = False
        params["view"] = {"type": "string", "location": "query", "description": "View."}
        self.new["schemas"]["Item"]["properties"]["state"]["enum"].append("UNKNOWN")
        self.new["schemas"]["Item"]["properties"]["size"] = {"type": "integer"}
        self.new["schemas"]["Item"]["type"] = "any"
        self.new["schemas"]["ItemV2"] = {"id": "ItemV2", "type": "object"}
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(
            section(diff, "параметры добавлены"), ["demo.items.get: view (query, string)"]
        )
        self.assertEqual(
            section(diff, "параметры изменились (поля)"), ["demo.items.get: name (required)"]
        )
        self.assertEqual(section(diff, "схемы добавлены"), ["ItemV2"])
        self.assertEqual(
            section(diff, "схемы изменились"), ["Item: поля +size ~state; type"]
        )

    def test_document_fields(self) -> None:
        self.new["rootUrl"] = "https://demo2.example.com/"
        self.new["parameters"]["fields"] = {"type": "string", "location": "query"}
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(
            section(diff, "изменились поля документа"), ["общие параметры: +fields", "rootUrl"]
        )

    def test_unexplained_change_is_listed(self) -> None:
        # Ресурс без методов разделы не разбирают, но тревога не должна быть пустой.
        self.new["resources"]["items"]["resources"]["empty"] = {}
        diff = self.classify()
        self.assertEqual(diff.kind, "api")
        self.assertEqual(
            section(diff, "прочие изменения"), ["resources.items.resources.empty"]
        )

    def test_new_api_without_snapshot(self) -> None:
        diff = us.classify({"name": "demo"}, self.new, {})
        self.assertEqual(diff.kind, "api")
        self.assertEqual(len(section(diff, "методы добавлены")), 3)


class OverlayTest(unittest.TestCase):
    def test_fallback_parser_matches_tomllib(self) -> None:
        try:
            import tomllib  # noqa: F401
        except ModuleNotFoundError:
            self.skipTest("нужен Python 3.11+")
        raw = us.OVERLAY.read_text(encoding="utf-8")
        self.assertEqual(us.parse_overlay_subset(raw), us.load_overlay())

    def test_services_are_data(self) -> None:
        apis, toolsets = us.load_overlay()
        self.assertTrue(apis)
        for api in apis:
            self.assertLessEqual(set(api), {"slug", "version", "file", "manual"})
            self.assertTrue({"slug", "version", "file"} <= set(api), api)
            self.assertIsInstance(api.get("manual", False), bool, api)
            self.assertTrue((us.SPEC_DIR / api["file"]).exists(), api["file"])
        self.assertIn("apps", toolsets.values())


class FetchTest(unittest.TestCase):
    def test_retries_then_reports(self) -> None:
        error = urllib.error.HTTPError("https://x", 503, "Service Unavailable", None, None)
        with mock.patch("urllib.request.urlopen", side_effect=error) as urlopen, mock.patch(
            "time.sleep"
        ) as sleep, contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(us.FetchError, "HTTP 503"):
                us.download("https://x", attempts=3, delay=1)
        self.assertEqual(urlopen.call_count, 3)
        self.assertEqual([c.args[0] for c in sleep.call_args_list], [1, 3])

    def test_client_error_is_not_retried(self) -> None:
        error = urllib.error.HTTPError("https://x", 404, "Not Found", None, None)
        with mock.patch("urllib.request.urlopen", side_effect=error) as urlopen:
            with self.assertRaisesRegex(us.FetchError, "HTTP 404"):
                us.download("https://x", attempts=3, delay=1)
        self.assertEqual(urlopen.call_count, 1)

    def test_network_error(self) -> None:
        error = urllib.error.URLError("timed out")
        with mock.patch("urllib.request.urlopen", side_effect=error), mock.patch(
            "time.sleep"
        ), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(us.FetchError, "timed out"):
                us.download("https://x", attempts=2, delay=1)


class MainTest(unittest.TestCase):
    """`main` на копии снимков из `--from-dir`, без сети и без сборки."""

    def run_main(self, change) -> tuple[int, str]:
        apis, _ = us.load_overlay()
        with tempfile.TemporaryDirectory() as tmp:
            for api in apis:
                doc = json.loads((us.SPEC_DIR / api["file"]).read_text(encoding="utf-8"))
                change(api["slug"], doc)
                (Path(tmp) / api["file"]).write_text(json.dumps(doc), encoding="utf-8")
            out = io.StringIO()
            argv = ["update_spec.py", "--check", "--no-build", "--from-dir", tmp]
            with mock.patch("sys.argv", argv), contextlib.redirect_stdout(out):
                code = us.main()
        return code, out.getvalue()

    def test_revision_does_not_alarm(self) -> None:
        def change(_slug: str, doc: dict) -> None:
            doc["revision"] = "29991231"
            doc["description"] = doc.get("description", "") + " Updated."

        code, out = self.run_main(change)
        self.assertEqual(code, 0, out)
        self.assertIn("API не изменились", out)

    def test_api_change_alarms(self) -> None:
        def change(slug: str, doc: dict) -> None:
            if slug == "playcustomapp":
                doc["resources"]["accounts"]["resources"]["customApps"]["methods"]["list"] = {
                    "id": "playcustomapp.accounts.customApps.list",
                    "httpMethod": "GET",
                    "path": "playcustomapp/v1/accounts/{account}/customApps",
                }

        snapshots = {p: p.read_bytes() for p in us.SPEC_DIR.glob("*.json*")}
        code, out = self.run_main(change)
        self.assertEqual(code, us.EXIT_DIFF, out)
        self.assertIn("playcustomapp.accounts.customApps.list GET", out)
        self.assertIn("изменились API: playcustomapp", out)
        # --check ничего не пишет.
        self.assertEqual(snapshots, {p: p.read_bytes() for p in us.SPEC_DIR.glob("*.json*")})


if __name__ == "__main__":
    unittest.main()
