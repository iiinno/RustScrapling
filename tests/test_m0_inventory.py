"""Standard-library M0 tests: do not need Scrapling/Pydantic/Rust to run."""

from __future__ import annotations

import ast
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "oracle"))

from audit_parity import (  # noqa: E402
    action_schema,
    annotated_field_constraints,
    audit,
    backend_sources,
    canonical_backend_hash,
    canonical_catalog_hash,
    compare_args,
    compare_actions,
    executor_action_branches,
    markdown,
    observed_constraint,
)
from inventory_upstream import (  # noqa: E402
    UPSTREAM_SHA,
    action_variants,
    cli_commands,
    extract_literal_values,
    parameters,
    typed_dict_classes,
    verify_source_tree,
)
from rust_api_index import PUBLIC_FUNCTION, candidate_label, index_rust_functions, same_name_candidates  # noqa: E402


class InventoryAstTests(unittest.TestCase):
    def test_pinned_checkout_rejects_modified_or_untracked_python_sources(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pkg = root / "scrapling"
            pkg.mkdir()
            script = pkg / "__init__.py"
            script.write_text("VALUE = 1\n", encoding="utf-8")

            def git(*arguments: str) -> str:
                return subprocess.check_output(["git", "-C", str(root), *arguments], text=True).strip()

            git("init", "-q")
            git("config", "user.email", "tests@example.invalid")
            git("config", "user.name", "Inventory Test")
            git("add", "--", "scrapling/__init__.py")
            git("commit", "-qm", "fixture")
            sha = git("rev-parse", "HEAD")
            self.assertEqual(verify_source_tree(root, sha), {"scrapling/__init__.py"})
            with self.assertRaisesRegex(ValueError, "Source SHA mismatch"):
                verify_source_tree(root, "0" * 40)
            script.write_text("VALUE = 2\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "working-tree changes"):
                verify_source_tree(root, sha)
            script.write_text("VALUE = 1\n", encoding="utf-8")
            (pkg / "extra.py").write_text("NEW = True\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "working-tree changes"):
                verify_source_tree(root, sha)
            (pkg / "extra.py").unlink()
            (pkg / "__pycache__").mkdir()
            (pkg / "__pycache__" / "test.pyc").write_bytes(b"ignored")
            self.assertEqual(verify_source_tree(root, sha), {"scrapling/__init__.py"})

    def test_pydantic_annotations_map_to_list_and_optional_bounds(self) -> None:
        actions = 'Annotated[List[BrowserAction], Field(min_length=1, description="actions")]'
        expected = annotated_field_constraints(actions)
        self.assertEqual(expected["min_length"], 1)
        self.assertEqual(observed_constraint({"type": "array", "minItems": 1}, "min_length", actions), 1)
        quality = 'Annotated[Optional[Annotated[int, Field(ge=0, le=100)]], Field(description="JPEG quality")]'
        self.assertEqual(annotated_field_constraints(quality)["minimum"], 0)
        schema = {"anyOf": [{"type": "integer", "minimum": 0, "maximum": 100}, {"type": "null"}]}
        self.assertEqual(observed_constraint(schema, "minimum", quality), 0)
        self.assertEqual(observed_constraint(schema, "maximum", quality), 100)
        schema["anyOf"][0]["maximum"] = 99
        got = compare_args([{"name": "quality", "annotation": quality, "has_default": True, "default": "None"}], {"properties": {"quality": {**schema, "description": "JPEG quality", "default": None}}})
        self.assertEqual([(d["parameter"], d["constraint"]) for d in got["constraint_diffs"]], [("quality", "maximum")])

    def test_rust_function_scan_is_only_an_unverified_candidate(self) -> None:
        example = 'pub fn css(input: &str) -> String { todo!() }\n pub(crate) async fn get() {}\nfn hidden() {}\npub async fn fetch<T>(x: T) {}'
        self.assertEqual(PUBLIC_FUNCTION.findall(example), ["css", "get", "fetch"])
        symbols = {"css": [{"crate": "rustscrapling-select", "source": "src/x.rs", "symbol": "css", "occurrence": 1}]}
        self.assertEqual(len(same_name_candidates({"id": "Selector.css"}, symbols, "rustscrapling-select")), 1)
        self.assertEqual(same_name_candidates({"id": "Selector.other"}, symbols, None), [])

    def test_rust_candidates_ignore_line_shifts(self) -> None:
        # #186: an unrelated line added above a function must not change the
        # generated audit, or every pull request conflicts on it.
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "crates" / "rustscrapling-x" / "src"
            src.mkdir(parents=True)
            body = "pub fn css() {}\nimpl A {\n    pub fn css(&self) {}\n}\n"
            (src / "lib.rs").write_text(body, encoding="utf-8")
            before = index_rust_functions(Path(tmp))
            (src / "lib.rs").write_text("// added\n\n" + body, encoding="utf-8")
            self.assertEqual(index_rust_functions(Path(tmp)), before)
            self.assertEqual([candidate_label(r) for r in before["css"]],
                             ["crates/rustscrapling-x/src/lib.rs::css", "crates/rustscrapling-x/src/lib.rs::css#2"])

    def test_preserves_argument_kinds_defaults_and_unpack(self) -> None:
        fn = ast.parse("def f(a, /, b: int = 2, *args, flag=False, **kw: Unpack[Opts]): pass").body[0]
        items = parameters(fn)
        self.assertEqual([i["name"] for i in items], ["a", "b", "args", "flag", "kw"])
        self.assertEqual([i["kind"] for i in items], ["positional_only", "positional_or_keyword", "var_positional", "keyword_only", "var_keyword"])
        self.assertEqual(items[1]["default"], "2")
        self.assertEqual(items[3]["default"], "False")
        self.assertEqual(items[4]["annotation"], "Unpack[Opts]")

    def test_inherited_typed_dict_optional_and_required_fields(self) -> None:
        tree = ast.parse("""
class Base(TypedDict, total=False):
    a: int
    x: Required[str]
class Child(Base):
    b: int
    c: NotRequired[Annotated[int, Field(default=3)]]
""")
        parsed = typed_dict_classes(tree, "synthetic.py")
        fields = {f["name"]: f for f in parsed["Child"]["fields_resolved"]}
        self.assertFalse(fields["a"]["required"])
        self.assertTrue(fields["x"]["required"])
        self.assertTrue(fields["b"]["required"])
        self.assertFalse(fields["c"]["required"])
        self.assertEqual(fields["c"]["default"], "3")

    def test_action_union_and_literal_identification(self) -> None:
        tree = ast.parse('BrowserAction = Annotated[Union[_A, _B], Field(discriminator="type")]')
        self.assertEqual(action_variants(tree), ["_A", "_B"])
        annotation = ast.parse('x: Annotated[Literal["click"], Field(description="target")]').body[0].annotation
        self.assertEqual(extract_literal_values(annotation), ["click"])

    def test_click_options_from_shared_decorator_are_expanded(self) -> None:
        tree = ast.parse('''
def _shared_options(f):
    decorators = [option("--timeout", default=30), option("--proxy")]
    for decorator in decorators:
        f = decorator(f)
    return f

@command()
@argument("url", required=True)
@_shared_options
def get(url, timeout, proxy):
    pass
''')
        (get,) = cli_commands(tree)
        self.assertEqual(get["expanded_decorator_factories"], ["_shared_options"])
        self.assertEqual(len(get["decorator_options"]), 3)
        self.assertEqual(get["inherited_or_unknown_decorators"], [])
        self.assertTrue(get["requires_click_runtime_check"])

    def test_detects_missing_extra_and_wrong_defaults(self) -> None:
        upstream = [
            {"name": "self", "has_default": False, "default": None},
            {"name": "url", "has_default": False, "default": None},
            {"name": "timeout", "has_default": True, "default": "30"},
        ]
        got = compare_args(upstream, {"properties": {"timeout": {"default": 40}, "unwanted": {}}})
        self.assertEqual(got["missing_rust"], ["url"])
        self.assertEqual(got["extra_rust"], ["unwanted"])
        self.assertEqual(got["default_diffs"][0]["parameter"], "timeout")

    def test_action_schema_and_required_diffs(self) -> None:
        browser = {"properties": {"actions": {"items": {"oneOf": [
            {"properties": {"type": {"enum": ["checkbox"]}, "value": {}}, "required": ["type"]}
        ]}}}}
        got = action_schema(browser)
        self.assertEqual(list(got), ["checkbox"])
        rows = compare_actions([{"type": "checkbox", "source": "x", "line": 1, "fields": [
            {"name": "type", "required": True, "default": None},
            {"name": "value", "required": True, "default": None},
            {"name": "target", "required": False, "default": None},
        ]}], got)
        self.assertEqual(rows[0]["missing_fields"], ["target"])
        self.assertEqual(rows[0]["missing_required"], ["value"])

    def test_executor_scan_does_not_call_schema_support_verified(self) -> None:
        source = '''fn parse_action(index: usize, raw: &Value) -> Result<BrowserAction, BackendError> {
            Ok(match kind {
                "wait_time" => BrowserAction::WaitTime { milliseconds: 1.0 },
                "click" => BrowserAction::Click {
                    button: match state("button") {
                        "left" => MouseButton::Left,
                        other => return Err(invalid(format!("unknown button '{other}'."))),
                    },
                },
                other => return Err(invalid(format!("Action {index} has unknown type '{other}'."))),
            })
        }'''
        # Nested arms inside a variant (e.g. "left") are not action types.
        self.assertEqual(executor_action_branches(source), {"click", "wait_time"})
        with self.assertRaises(ValueError):
            executor_action_branches("fn other() {}")


class PinnedSnapshotTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.root = ROOT / "docs" / "compat"
        cls.api = json.loads((cls.root / "UPSTREAM_API_V05.json").read_text(encoding="utf-8"))
        cls.mcp = json.loads((cls.root / "MCP_ACTIONS_V05.json").read_text(encoding="utf-8"))
        cls.report = json.loads((cls.root / "PARITY_AUDIT.json").read_text(encoding="utf-8"))

    def test_pinned_sha_and_public_names(self) -> None:
        self.assertEqual(self.api["upstream_sha"], UPSTREAM_SHA)
        self.assertEqual(self.mcp["upstream_sha"], UPSTREAM_SHA)
        self.assertEqual(self.mcp["tool_count"], 16)
        self.assertEqual(self.mcp["action_count"], 12)
        self.assertEqual(len(self.api["api_methods"]), len({m["id"] for m in self.api["api_methods"]}))
        self.assertEqual(len(self.api["api_methods"]), 196)
        self.assertEqual(len(self.api["inherited_methods"]), 130)
        self.assertTrue(any(m["id"] == "Selector.generate_css_selector" for m in self.api["inherited_methods"]))
        self.assertTrue(any(m["id"] == "Response.css" for m in self.api["inherited_methods"]))
        self.assertTrue(any(a["alias"] == "SiteToMarkdownSpider" and a["target"] == "ContentSpider" for a in self.api["exported_aliases"]))
        self.assertEqual(len(self.api["cli_commands"]), 10)
        self.assertTrue(any(c["expanded_decorator_factories"] for c in self.api["cli_commands"]))
        self.assertEqual(len(self.report["methods"]), len(self.api["api_methods"]))
        self.assertEqual(len(self.report["inherited_methods"]), len(self.api["inherited_methods"]))
        self.assertEqual(len(self.report["module_functions"]), len(self.api["module_functions"]))
        self.assertFalse(any(item["id"] == "scrapling.parser._escape_css_string" for item in self.api["module_functions"]))
        self.assertTrue(any(item["source"] == "scrapling/cli.py" and item["id"] == "scrapling.cli.install" for item in self.api["module_functions"]))
        self.assertTrue(all(not item["id"].rsplit(".", 1)[-1].startswith("_") for item in self.api["module_functions"]))

    def test_rust_catalog_and_rust_backend_unchanged(self) -> None:
        tool_bytes = (ROOT / "crates" / "rustscrapling-mcp" / "src" / "tools.json").read_bytes()
        sources = backend_sources(ROOT / "crates" / "rustscrapling-mcp" / "src" / "backend.rs")
        current = audit(
            self.api, self.mcp, json.loads(tool_bytes), tool_bytes,
            sources[0].read_bytes(), index_rust_functions(ROOT),
            tuple(path.read_bytes() for path in sources[1:]),
        )
        self.assertEqual(current, self.report)
        self.assertEqual((self.root / "PARITY_MATRIX.md").read_text(encoding="utf-8"), markdown(current))

    def test_statuses_not_marked_verified_by_schema_presence(self) -> None:
        self.assertTrue(all(t["runtime_status"] == "unverified" for t in self.report["mcp"]))
        present = {a["name"] for a in self.report["actions"] if a["executor_branch_present"]}
        # All 12 variants have converter arms; arm presence alone is still
        # recorded as partial_unverified, never verified.
        self.assertEqual(present, {a["type"] for a in self.mcp["actions"]})
        self.assertTrue(all(a["runtime_status"] != "verified" for a in self.report["actions"]))
        self.assertTrue(all(x["status"] != "verified" for x in self.report["methods"]))

    def test_crlf_vs_lf_checkouts_share_audit_fingerprints(self) -> None:
        backend = b"async fn browser_actions() {\n match action_type {\n \"click\" => { Ok(()) }\n _ => Err(BackendError::new(\"x\", \"y\"))\n }}"
        self.assertEqual(canonical_backend_hash(backend), canonical_backend_hash(backend.replace(b"\n", b"\r\n")))
        self.assertEqual(canonical_catalog_hash(b'{"a":1,"b":2}\n'), canonical_catalog_hash(b'{\r\n "b": 2, "a": 1\r\n}'))


if __name__ == "__main__":
    unittest.main()
