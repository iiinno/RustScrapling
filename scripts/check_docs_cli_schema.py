#!/usr/bin/env python3
"""Check that README, CLI help and MCP schema descriptions match the code.

Plan G-13 requires the documentation to describe the implemented interface.  The
checks here are mechanical and use only the standard library:

1. every `rustscrapling ...` example in README.md names a subcommand that exists
   in `rustscrapling --help`, and every long option in the example exists in that
   subcommand's `--help` (global options come from the top-level help);
2. every `RUSTSCRAPLING_*` environment variable named in README.md is a literal
   in the sources;
3. the MCP tool count claimed in README.md matches
   `crates/rustscrapling-mcp/src/tools.json`, and the tool names there match the
   pinned upstream catalog in `docs/compat/MCP_ACTIONS_V05.json`;
4. every `docs/schema/*.json` is valid JSON and its `$id` is the file name;
5. `rustscrapling --version` reports the version in
   `crates/rustscrapling-cli/Cargo.toml`.

Usage:
    python3 -B scripts/check_docs_cli_schema.py --binary target/release/rustscrapling
"""

import argparse
import json
import pathlib
import re
import shlex
import subprocess
import sys

CLI_TOKEN = re.compile(r"^rustscrapling\b")
LONG_OPTION = re.compile(r"^--[A-Za-z0-9][A-Za-z0-9-]*$")
FENCE = re.compile(r"^[ \t]*(```+|~~~+)[ \t]*([A-Za-z0-9_+.-]*)[ \t]*$")
ENV_NAME = re.compile(r"\bRUSTSCRAPLING_[A-Z0-9_]+\b")
SPLIT_COMMANDS = re.compile(r"&&|\|\||;|\|")


class Checker:
    def __init__(self, repo, binary):
        self.repo = pathlib.Path(repo)
        self.binary = str(binary)
        self.failures = []
        self.checks = 0

    def fail(self, message):
        self.failures.append(message)
        print(f"::error::{message}")
        print(f"FAIL {message}")

    def ok(self, message):
        self.checks += 1
        print(f"OK   {message}")

    # -- CLI ---------------------------------------------------------------
    def run_help(self, args):
        result = subprocess.run(
            [self.binary, *args, "--help"],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            raise SystemExit(
                f"`{' '.join([self.binary, *args, '--help'])}` exited "
                f"{result.returncode}: {result.stderr.strip()}"
            )
        return result.stdout

    @staticmethod
    def commands(help_text):
        names = set()
        inside = False
        ignored_headers = {
            "Usage:",
            "Start here:",
            "Options:",
            "Arguments:",
            "AI agent defaults:",
        }
        for line in help_text.splitlines():
            stripped = line.strip()
            if not line.startswith(" ") and stripped.endswith(":"):
                inside = stripped not in ignored_headers
                continue
            if inside:
                if not line.startswith(" ") or not stripped:
                    inside = False
                    continue
                names.add(stripped.split()[0])
        return names

    @staticmethod
    def options(help_text):
        names = set()
        inside = False
        for line in help_text.splitlines():
            stripped = line.strip()
            if not line.startswith(" ") and stripped.endswith(":"):
                inside = "Options" in stripped or stripped == "Options:"
                continue
            if inside:
                if not stripped:
                    continue
                if not line.startswith(" "):
                    inside = False
                    continue
                for token in stripped.split():
                    if token.startswith("--"):
                        names.add(token.split("=")[0].rstrip(","))
        return names

    def readme_commands(self):
        lines = (self.repo / "README.md").read_text(encoding="utf-8").splitlines()
        inside = False
        for number, line in enumerate(lines, 1):
            fence = FENCE.match(line)
            if fence:
                inside = not inside and fence.group(2).lower() in {
                    "sh",
                    "shell",
                    "bash",
                    "console",
                }
                continue
            if not inside:
                continue
            text = line.strip()
            if text.startswith("$ "):
                text = text[2:].strip()
            text = re.split(r"[ \t]#", text, maxsplit=1)[0]
            for command in SPLIT_COMMANDS.split(text):
                command = command.strip()
                if CLI_TOKEN.match(command):
                    yield number, command

    def check_cli_examples(self):
        top = self.run_help([])
        commands = self.commands(top)
        global_options = self.options(top)
        if "help" in commands:
            commands.discard("help")  # clap's generated help command
        help_cache = {}
        examples = 0
        for number, command in self.readme_commands():
            examples += 1
            try:
                tokens = shlex.split(command)
            except ValueError as error:
                self.fail(f"README.md:{number} cannot be parsed as a shell command: {error}")
                continue
            words = [token for token in tokens if not token.startswith("-")]
            if len(words) < 2:
                if all(token in {"--version", "--help", "-V", "-h"} for token in tokens[1:]):
                    continue  # `rustscrapling --version` is a valid example
                self.fail(f"README.md:{number} has no subcommand: {command}")
                continue
            name = words[1]
            if name not in commands:
                self.fail(
                    f"README.md:{number} uses unknown subcommand '{name}' "
                    f"(see `rustscrapling --help`)"
                )
                continue
            path = [name]
            if name not in help_cache:
                help_cache[name] = self.run_help([name])
            idx = 2
            while idx < len(words):
                cur_key = " ".join(path)
                subcommands = self.commands(help_cache[cur_key])
                if subcommands and words[idx] in subcommands:
                    path.append(words[idx])
                    next_key = " ".join(path)
                    if next_key not in help_cache:
                        help_cache[next_key] = self.run_help(path)
                    idx += 1
                else:
                    break
            options = global_options | self.options(help_cache[" ".join(path)])
            for token in tokens:
                token = token.split("=")[0]
                if not LONG_OPTION.match(token):
                    continue
                if token not in options:
                    self.fail(
                        f"README.md:{number} uses option '{token}' that "
                        f"`rustscrapling {' '.join(path)} --help` does not list"
                    )
        if not examples:
            self.fail("README.md contains no `rustscrapling` example command")
        else:
            self.ok(f"README.md: {examples} CLI examples match the built `--help` output")

    # -- environment variables --------------------------------------------
    def check_env_vars(self):
        text = (self.repo / "README.md").read_text(encoding="utf-8")
        names = sorted(set(ENV_NAME.findall(text)))
        sources = []
        for pattern in ("crates/**/*.rs", "crates/**/*.json", "scripts/*"):
            sources.extend(str(path) for path in self.repo.glob(pattern))
        blob = ""
        for path in sources:
            try:
                blob += pathlib.Path(path).read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
        for name in names:
            if name in blob:
                self.ok(f"README.md env var {name} is read by the sources")
            else:
                self.fail(f"README.md names {name} but no crate or script reads it")

    # -- MCP ---------------------------------------------------------------
    def check_mcp(self):
        tools = json.loads(
            (self.repo / "crates/rustscrapling-mcp/src/tools.json").read_text(encoding="utf-8")
        )
        rust_names = [tool["name"] for tool in tools]
        readme = (self.repo / "README.md").read_text(encoding="utf-8")
        claims = {
            int(value)
            for value in re.findall(r"MCP(?:\s+server)?[^.\n]*?\((\d+)\s+tools\b", readme)
        }
        claims |= {
            int(value)
            for value in re.findall(r"\b(\d+)\s+MCP\s+tools\b", readme)
        }
        if not claims:
            self.fail("README.md does not state the number of MCP tools")
        elif claims != {len(tools)}:
            self.fail(
                f"README.md claims {sorted(claims)} MCP tools, tools.json has {len(tools)}"
            )
        else:
            self.ok(f"README.md claims {len(tools)} MCP tools, tools.json has {len(tools)}")

        upstream = json.loads(
            (self.repo / "docs/compat/MCP_ACTIONS_V05.json").read_text(encoding="utf-8")
        )
        upstream_names = sorted(tool["name"] for tool in upstream["tools"])
        if sorted(rust_names) == upstream_names:
            self.ok(
                f"MCP tool names in tools.json match the pinned upstream catalog "
                f"({len(rust_names)} tools)"
            )
        else:
            missing = sorted(set(upstream_names) - set(rust_names))
            extra = sorted(set(rust_names) - set(upstream_names))
            self.fail(f"MCP tool names differ from the upstream catalog: missing={missing} extra={extra}")

    # -- JSON schema -------------------------------------------------------
    def check_schema_files(self):
        schema_dir = self.repo / "docs/schema"
        files = sorted(schema_dir.glob("*.json"))
        if not files:
            self.fail("docs/schema has no JSON schema")
        for path in files:
            try:
                document = json.loads(path.read_text(encoding="utf-8"))
            except json.JSONDecodeError as error:
                self.fail(f"{path.relative_to(self.repo)} is not valid JSON: {error}")
                continue
            schema_id = document.get("$id")
            if schema_id != path.name:
                self.fail(
                    f"{path.relative_to(self.repo)} has $id {schema_id!r}, "
                    f"expected {path.name!r}"
                )
            else:
                self.ok(f"{path.relative_to(self.repo)} is valid JSON with $id {schema_id}")

    # -- version -----------------------------------------------------------
    def check_version(self):
        result = subprocess.run(
            [self.binary, "--version"], capture_output=True, text=True, check=False
        )
        if result.returncode != 0:
            self.fail(f"`{self.binary} --version` exited {result.returncode}")
            return
        printed = result.stdout.strip()
        cargo = (self.repo / "crates/rustscrapling-cli/Cargo.toml").read_text(encoding="utf-8")
        match = re.search(r'^version = "([^"]+)"', cargo, re.MULTILINE)
        if not match and re.search(r'^version\.workspace\s*=\s*true\b', cargo, re.MULTILINE):
            root_cargo = (self.repo / "Cargo.toml").read_text(encoding="utf-8")
            ws_section = re.search(
                r'^\[workspace\.package\]\s*(.*?)(?=^\[|\Z)',
                root_cargo,
                re.MULTILINE | re.DOTALL,
            )
            if ws_section:
                match = re.search(r'^version = "([^"]+)"', ws_section.group(1), re.MULTILINE)
        if not match:
            self.fail("crates/rustscrapling-cli/Cargo.toml has no version")
            return
        expected = f"rustscrapling {match.group(1)}"
        if printed != expected:
            self.fail(f"`--version` printed {printed!r}, expected {expected!r}")
        else:
            self.ok(f"`--version` prints {printed!r}")

    def run(self):
        self.check_version()
        self.check_cli_examples()
        self.check_env_vars()
        self.check_mcp()
        self.check_schema_files()
        if self.failures:
            print(f"\n{len(self.failures)} documentation check(s) failed")
            return 1
        print(f"\nall {self.checks} documentation checks passed")
        return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True, help="built rustscrapling binary")
    parser.add_argument("--repo", default=".", help="repository root")
    args = parser.parse_args(argv)
    return Checker(args.repo, args.binary).run()


if __name__ == "__main__":
    sys.exit(main())
