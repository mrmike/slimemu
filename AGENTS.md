# AGENTS.md

Engineering rules and verification checklist for AI coding agents and contributors working in `slimemu`.

## Required Checks Before Every Commit & Push

Always run and pass these checks locally before committing or pushing any Rust changes (matching `.github/workflows/ci.yml`):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

If formatting fails, run `cargo fmt --all` before committing.

When modifying the macOS Swift helper (`macos/slim-emu-vz/`) on macOS, also run:

```bash
./macos/slim-emu-vz/build.sh
```

When modifying shell scripts (`scripts/`, `aosp/scripts/`, `.githooks/`), verify syntax with `bash -n <script>` and keep compatibility with macOS Bash 3.2 (avoid Bash 4+ features like `mapfile` or associative arrays).

## Git Hooks

Tracked hooks live in `.githooks/` (`pre-commit` enforces `cargo fmt --all -- --check`; `pre-push` enforces `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings`).

Activate them once per clone:

```bash
./scripts/install-hooks.sh
# equivalent to: git config core.hooksPath .githooks
```

## Architecture & PR Conventions

- Follow the engineering blueprint in `docs/architecture.md`.
- Keep changes modular across crates (`slim-proto`, `slim-storage`, `slim-vmm`, `slim-agentd`, `slim-daemon`, `slim-mcp`, `slim-cli`) and guard platform-specific code (`#[cfg(target_os = "linux")]`, `#[cfg(target_os = "macos")]`, `#[cfg(any(target_os = "linux", target_os = "android"))]`) so both Linux and macOS CI jobs pass with `-D warnings`.
- When updating a lower branch in a stacked PR chain, rebase dependent branches cleanly and re-verify `cargo fmt --all -- --check` at each commit.
