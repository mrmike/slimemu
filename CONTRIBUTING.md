# Contributing to SlimEmu

Thank you for your interest in contributing to SlimEmu!

## Development Setup

### Prerequisites
- **Rust** (stable toolchain with `rustfmt` and `clippy`)
- **macOS 14+ (Apple Silicon)**: Xcode Command Line Tools (`swift` toolchain for `macos/slim-emu-vz`) and `adb` (`platform-tools`)
- **Linux**: `/dev/kvm` and `crosvm` for running VMs locally
- **Website (`website/`)**: Node.js 20+ and `npm`

### Git Hooks
Install the tracked pre-commit and pre-push hooks once per clone:

```bash
./scripts/install-hooks.sh
```

## Required Verification Before Opening a PR

Run all Rust checks locally (matching `.github/workflows/ci.yml`):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

When modifying:
- **macOS Swift helper** (`macos/slim-emu-vz/`): run `./macos/slim-emu-vz/build.sh` on macOS.
- **Shell scripts** (`scripts/`, `aosp/scripts/`, `.githooks/`): verify with `bash -n <script>` and keep compatibility with macOS Bash 3.2 (avoid Bash 4+ features like `mapfile` or associative arrays).
- **Website or documentation** (`website/`, `docs/`, `README.md`): build the site (`cd website && npm run build`) and run `python3 .agents/skills/docs-fact-check/scripts/audit_docs.py`.

## Architecture & Coding Guidelines

- Review [docs/architecture.md](docs/architecture.md) before making structural changes.
- Keep platform-specific code properly gated (`#[cfg(target_os = "linux")]`, `#[cfg(target_os = "macos")]`, `#[cfg(any(target_os = "linux", target_os = "android"))]`) so both Linux and macOS CI jobs pass with `-D warnings`.
- Never commit personal paths, secrets, tokens, or local binary artifacts.

## License

By contributing to SlimEmu, you agree that your contributions will be licensed under the [Apache License, Version 2.0](LICENSE).
