#!/usr/bin/env python3
"""Automated fact-checker comparing SlimEmu website/docs against source code."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]

DOC_GLOBS = [
    "README.md",
    "docs/architecture.md",
    "website/src/pages/*.astro",
    "website/src/components/*.astro",
    "website/src/content/docs/**/*.md",
    "website/src/content/docs/**/*.mdx",
    "website/astro.config.mjs",
    "website/public/install.sh",
]

IGNORED_SUBCOMMANDS = {
    # Generic placeholder tokens & English prose words that can follow `slim-emu`
    "subcommand",
    "cmd",
    "command",
    "to",
    "is",
    "in",
    "on",
    "at",
    "for",
    "from",
    "with",
    "and",
    "or",
    "as",
    "by",
    "via",
    "binary",
    "tool",
    "cli",
    "version",
    "commands",
    "subcommands",
}


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8", errors="replace")


def collect_doc_files() -> list[Path]:
    files: list[Path] = []
    for pattern in DOC_GLOBS:
        files.extend(sorted(ROOT.glob(pattern)))
    # Deduplicate preserving order
    seen: set[Path] = set()
    unique: list[Path] = []
    for p in files:
        if p.is_file() and p not in seen:
            seen.add(p)
            unique.append(p)
    return unique


def camel_to_kebab(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower()


def extract_cli_subcommands() -> set[str]:
    main_rs = read_text(ROOT / "crates/slim-cli/src/main.rs")
    m = re.search(r"enum Commands \{(.*?)\n\}", main_rs, re.S)
    if not m:
        return set()
    body = m.group(1)
    variants = re.findall(r"^\s{4}([A-Z][A-Za-z0-9]*)\s*[\{\(\,]", body, re.M)
    return {camel_to_kebab(v) for v in variants}


def extract_mcp_tools() -> list[str]:
    tools_rs = read_text(ROOT / "crates/slim-mcp/src/tools.rs")
    return re.findall(r'tool\(\s*"([a-z0-9_]+)"', tools_rs)


def extract_code_env_vars() -> set[str]:
    found: set[str] = set()
    for base in ("crates", "macos", "scripts", "aosp/scripts", "ci/templates", "website/public"):
        base_dir = ROOT / base
        if not base_dir.exists():
            continue
        for p in base_dir.rglob("*"):
            if not p.is_file() or p.suffix not in {".rs", ".swift", ".sh", ".yml", ".yaml"}:
                continue
            if ".build" in p.parts or "target" in p.parts:
                continue
            text = read_text(p)
            for var in re.findall(r"\bSLIM_EMU_[A-Z0-9_]+\b", text):
                found.add(var)
    return found


def check_docs(doc_files: list[Path]) -> tuple[list[str], list[str]]:
    critical: list[str] = []
    notes: list[str] = []

    cli_subcommands = extract_cli_subcommands()
    mcp_tools = extract_mcp_tools()
    code_env_vars = extract_code_env_vars()

    print("=== Extracted Ground Truth ===")
    print(f"CLI subcommands ({len(cli_subcommands)}): {', '.join(sorted(cli_subcommands))}")
    print(f"MCP tools ({len(mcp_tools)}): {', '.join(mcp_tools)}")
    print(f"SLIM_EMU_* env vars in code ({len(code_env_vars)}): {', '.join(sorted(code_env_vars))}")
    print()

    # Track whether MCP tools doc mentions all tools
    mcp_doc = ROOT / "website/src/content/docs/docs/ai-agents-mcp.mdx"
    if mcp_doc.is_file():
        mcp_text = read_text(mcp_doc)
        missing_tools = [t for t in mcp_tools if f"`{t}`" not in mcp_text]
        if missing_tools:
            critical.append(
                f"{mcp_doc.relative_to(ROOT)}: missing MCP tools from catalog: {', '.join(missing_tools)}"
            )

    path_re = re.compile(
        r"(?<![A-Za-z0-9_./-])((?:crates|macos|aosp|ci|scripts)/[A-Za-z0-9_./-]+)"
    )
    cmd_re = re.compile(r"\bslim-emu\s+([a-z][a-z0-9-]*)\b")
    env_re = re.compile(r"\b(SLIM_EMU_[A-Z0-9_]+)\b")
    mcp_count_re = re.compile(r"\b(\d+)[\s-]+tool(?:s)?\s+(?:native\s+)?MCP\b", re.I)
    pii_re = re.compile(r"(/Users/|/home/|C:\\Users|@gmail\.com|ghp_|github_pat_|AKIA)")

    for doc in doc_files:
        rel = doc.relative_to(ROOT)
        lines = read_text(doc).splitlines()
        for lineno, line in enumerate(lines, 1):
            # 1. Check `slim-emu <subcommand>`
            for m in cmd_re.finditer(line):
                sub = m.group(1)
                if sub in IGNORED_SUBCOMMANDS or sub.startswith("-"):
                    continue
                if sub not in cli_subcommands:
                    critical.append(
                        f"{rel}:{lineno}: unknown `slim-emu {sub}` subcommand (not in crates/slim-cli/src/main.rs)"
                    )

            # 2. Check SLIM_EMU_* env vars
            for m in env_re.finditer(line):
                var = m.group(1)
                if var not in code_env_vars:
                    notes.append(
                        f"{rel}:{lineno}: env var `{var}` not found in current branch source (check if on an unmerged PR branch or typo)"
                    )

            # 3. Check MCP tool count claims
            for m in mcp_count_re.finditer(line):
                claimed = int(m.group(1))
                if claimed != len(mcp_tools):
                    critical.append(
                        f"{rel}:{lineno}: claims {claimed} MCP tools, but crates/slim-mcp/src/tools.rs defines {len(mcp_tools)}"
                    )

            # 4. Check referenced repo file/dir paths (skip wildcards & placeholders)
            for m in path_re.finditer(line):
                raw_path = m.group(1).rstrip(".,:;)")
                if "*" in raw_path or "<" in raw_path or raw_path.endswith("-"):
                    continue
                target = ROOT / raw_path
                if not target.exists():
                    critical.append(
                        f"{rel}:{lineno}: referenced path `{raw_path}` does not exist on disk"
                    )

            # 5. Privacy / local path leaks
            if pii_re.search(line):
                critical.append(f"{rel}:{lineno}: potential local path / PII / secret match")

    # 6. Check website/dist internal links & anchors if built
    dist = ROOT / "website/dist"
    if dist.is_dir():
        broken_links = 0
        broken_anchors = 0
        for html_file in sorted(dist.rglob("*.html")):
            html = read_text(html_file)
            ids = set(re.findall(r'id="([^"]+)"', html))
            rel_html = html_file.relative_to(ROOT)

            for href in re.findall(r'href="(/[^"#?]*)"', html):
                target = dist / href.lstrip("/")
                if not (target.is_file() or (target / "index.html").is_file()):
                    critical.append(f"{rel_html}: broken internal href `{href}`")
                    broken_links += 1

            for anchor in re.findall(r'href="#([^"]+)"', html):
                if anchor not in ids:
                    critical.append(f"{rel_html}: broken same-page anchor `#{anchor}`")
                    broken_anchors += 1

        if broken_links == 0 and broken_anchors == 0:
            print("Website dist/ link & anchor check: OK (0 broken links, 0 broken anchors)")
    else:
        notes.append(
            "website/dist not found; run `ASTRO_TELEMETRY_DISABLED=1 npm --prefix website run build` to verify built links & anchors"
        )

    return critical, notes


def main() -> int:
    doc_files = collect_doc_files()
    print(f"Auditing {len(doc_files)} documentation & website files...\n")
    critical, notes = check_docs(doc_files)

    print("\n=== Audit Results ===")
    if critical:
        print(f"CRITICAL ({len(critical)}):")
        for item in critical:
            print(f"  [CRITICAL] {item}")
    else:
        print("CRITICAL: 0")

    if notes:
        print(f"\nDRIFT / NOTES ({len(notes)}):")
        for item in notes:
            print(f"  [NOTE] {item}")
    else:
        print("DRIFT / NOTES: 0")

    return 1 if critical else 0


if __name__ == "__main__":
    sys.exit(main())
