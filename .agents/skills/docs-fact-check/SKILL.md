---
name: docs-fact-check
description: >-
  Fact-check the SlimEmu website (`website/`), documentation (`docs/`), and
  `README.md` against the actual codebase (`crates/`, `macos/`, `aosp/`, `ci/`,
  `Cargo.toml`). Use when the user asks to fact-check, audit, or verify claims,
  CLI commands/flags, MCP tools, defaults, env vars, file paths, or links across
  the website and docs.
---

# Website & Docs Fact-Checker

Verify every technical claim in `website/`, `docs/`, and `README.md` against the live source code in this repository before publishing or merging documentation changes.

## Workflow

### 1. Run the Automated Drift Audit

Execute the zero-dependency audit script from the repository root:

```bash
python3 .agents/skills/docs-fact-check/scripts/audit_docs.py
```

The script automatically extracts ground truth from the codebase and cross-checks:
- Top-level `slim-emu` subcommands in `crates/slim-cli/src/main.rs` vs `slim-emu <cmd>` mentions in docs.
- MCP tool names and tool count in `crates/slim-mcp/src/tools.rs` vs `website/` and `README.md`.
- `SLIM_EMU_*` environment variables defined in `crates/` and `macos/` vs docs.
- Referenced repository paths (`crates/...`, `aosp/...`, `macos/...`, `scripts/...`, `ci/...`) vs files on disk.
- Built website internal routes and `#anchor` links under `website/dist/` (when present).
- Accidental local paths or PII leaks.

### 2. Verify Website Build & Shell Scripts

Run the production build and installer syntax check:

```bash
ASTRO_TELEMETRY_DISABLED=1 npm --prefix website run build
sh -n website/public/install.sh
```

Then re-run `audit_docs.py` so it validates all generated HTML routes and `#anchor` targets in `website/dist/`.

### 3. Manual Source-of-Truth Spot Checks

Automated scanning catches structural drift; manually verify nuanced claims against these authoritative files:

| Claim Category | Source of Truth |
|---|---|
| CLI flags & defaults | `crates/slim-cli/src/main.rs` (`Commands`, `RunArgs`, subcommand enums) |
| MCP tool names, params & defaults | `crates/slim-mcp/src/tools.rs` (`tool_definitions()`) |
| Daemon defaults (RAM, `max_instances`, TTL, socket path) | `crates/slim-daemon/src/config.rs` |
| Vsock ports & default RAM/CPUs/display | `crates/slim-proto/src/lib.rs`, `crates/slim-proto/src/types.rs` |
| Image registry URL & pull behavior | `crates/slim-storage/src/registry.rs` |
| Snapshot keys, CoW strategies, log archiving | `crates/slim-storage/src/store.rs`, `cow.rs`, `logs.rs` |
| VMM backends, `--offline`, CID range, usernet | `crates/slim-vmm/src/crosvm.rs`, `vz.rs`, `cid.rs`, `usernet/` |
| macOS `Virtualization.framework` helper | `macos/slim-emu-vz/Sources/SlimEmuVz/VmRunner.swift` |
| CI templates | `ci/templates/*.yml` |
| AOSP image build & strip scripts | `aosp/scripts/*.sh` |
| Published image tags & asset sizes | `gh release list` / `gh release view <tag>` (if network available) |

### 4. Editorial & Positioning Checks

Flag any of the following in your report:
- **Unqualified performance numbers**: Verify timing/size numbers specify the image/hardware context (e.g., `~844 MB` is for the `android-36` `arm64` image, not every future Android version).
- **Pre-launch placeholders**: Note URLs or distribution channels referenced in docs that are not live yet (e.g. Homebrew tap, `slimemu.dev/install.sh`, custom image registry) so the maintainer tracks them before going public.
- **Branch vs `main` mismatch**: Note when docs describe features that live on an unmerged PR branch rather than `main` (e.g. `SLIM_EMU_VZ_NET` or `usernet` if PR #16 has not been merged into the current branch yet).
- **Hardcoded Android version**: Ensure general product claims don't falsely imply SlimEmu is limited to a single Android API level.

### 5. Report Format

Present findings grouped by severity with exact `file:line` citations for both the doc location and the source-of-truth file:

- **CRITICAL** — Demonstrably false claim, non-existent CLI command/flag/MCP tool/env var, missing referenced file, or broken link/anchor.
- **DRIFT** — Outdated default value, branch-only feature documented on `main`, stale count/version, or misleading wording.
- **PRE-LAUNCH / NOTE** — Intentional pre-launch URLs/channels (Homebrew tap, domain) or minor clarity improvements.

If no issues are found in a category, state explicitly what was verified so the user knows the scope of the check.
