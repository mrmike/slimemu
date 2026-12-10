# Security Policy

## Supported Versions

Security fixes are applied to the latest `0.x` release and the `main` branch.

| Version | Supported |
| --- | --- |
| `0.1.x` / `main` | Yes |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for suspected security vulnerabilities.

Instead, report vulnerabilities privately through GitHub Security Advisories:
- **Advisory URL**: https://github.com/mrmike/slimemu/security/advisories/new

Please include:
- A clear description of the vulnerability and its potential impact (e.g., host/guest isolation, VMM/hypervisor escape, daemon Unix socket permissions, MCP tool injection, or image integrity verification).
- Steps to reproduce or a minimal proof of concept.
- Your OS, architecture (`arm64` / `x86_64`), and `slim-emu --version` output.

We aim to acknowledge reports within 72 hours and coordinate a fix and disclosure timeline with you.

## Security Model Notes

- `slim-emu` is designed for local development, CI runners, and sandboxed AI agent automation.
- Guest `adb` runs in development mode (`ro.adb.secure=0`) bound strictly to host loopback (`127.0.0.1:<ephemeral-port>`) over per-VM `virtio-vsock`. Do not expose the loopback ADB port, `slim-emud` Unix socket, or live viewer HTTP port to untrusted networks.
- Use `--offline` for hermetic CI runs where guest workloads must not have outbound network access.
