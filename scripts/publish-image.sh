#!/usr/bin/env bash
# Publish SlimEmu Android image bundle(s) (.tar.zst + .sha256 + optional .sha256.sig + manifest)
# to Cloudflare R2 (https://images.slimemu.dev) and/or GitHub Releases (images-<version> + images-latest).
#
# Compatible with macOS Bash 3.2 and Linux Bash.
# All credentials come from environment variables or local CLI configs — never hardcode secrets.
#
# Examples:
#   # Generate SHA-256 + Ed25519 signature and upload to R2 + GitHub Releases:
#   R2_BUCKET=slimemu-images R2_ENDPOINT="https://<account-id>.r2.cloudflarestorage.com" \
#     ./scripts/publish-image.sh --version v0.1.0-aosp16-r5 --sign-key ~/.config/slim-emu/release.key \
#     --all ./dist/android-36-arm64.tar.zst ./dist/android-36-x86_64.tar.zst
#
#   # Sign locally without uploading (e.g. split Hetzner upload + local laptop signing):
#   slim-emu image sign ./android-36-arm64.tar.zst --key ~/.config/slim-emu/release.key

set -euo pipefail

VERSION=""
SIGN_KEY="${SLIM_EMU_SIGNING_KEY:-}"
REPO="${SLIM_EMU_REPO:-mrmike/slimemu}"
R2_BUCKET="${R2_BUCKET:-slimemu-images}"
R2_ENDPOINT="${R2_ENDPOINT:-}"
R2_RCLONE_REMOTE="${R2_RCLONE_REMOTE:-}"
PUBLISH_R2=0
PUBLISH_GITHUB=0
UPDATE_LATEST=1
DRY_RUN=0
SLIM_EMU_BIN="${SLIM_EMU_BIN:-slim-emu}"

usage() {
    cat <<'EOF'
Usage: publish-image.sh --version <ver> [--r2] [--github] [--all] [options] <archive.tar.zst>...

Options:
  --version <ver>       Release version prefix (e.g. v0.1.0-aosp16-r5) [required]
  --sign-key <path>     Ed25519 private key from `slim-emu image keygen` (or SLIM_EMU_SIGNING_KEY)
  --r2                  Upload artifacts to Cloudflare R2 (<version>/ and latest/)
  --github              Mirror artifacts to GitHub Releases (images-<version> and images-latest)
  --all                 Publish to both Cloudflare R2 and GitHub Releases
  --no-latest           Do not update latest/ (R2) or images-latest (GitHub)
  --repo <owner/repo>   GitHub repository (default: mrmike/slimemu)
  --dry-run             Print upload commands without executing them
  -h, --help            Show this help message

Cloudflare R2 environment variables (when --r2 or --all is set):
  Option 1 (aws CLI):   R2_BUCKET, R2_ENDPOINT, AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY
  Option 2 (rclone):    R2_RCLONE_REMOTE (e.g. "r2:slimemu-images")
EOF
}

ARCHIVES=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            VERSION="${2:-}"
            shift 2
            ;;
        --sign-key)
            SIGN_KEY="${2:-}"
            shift 2
            ;;
        --r2)
            PUBLISH_R2=1
            shift
            ;;
        --github)
            PUBLISH_GITHUB=1
            shift
            ;;
        --all)
            PUBLISH_R2=1
            PUBLISH_GITHUB=1
            shift
            ;;
        --no-latest)
            UPDATE_LATEST=0
            shift
            ;;
        --repo)
            REPO="${2:-}"
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Error: unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
        *)
            ARCHIVES+=("$1")
            shift
            ;;
    esac
done

if [ -z "$VERSION" ]; then
    echo "Error: --version is required (e.g. --version v0.1.0-aosp16-r5)" >&2
    exit 1
fi

if [ "${#ARCHIVES[@]}" -eq 0 ]; then
    echo "Error: specify at least one .tar.zst archive to publish" >&2
    exit 1
fi

if [ "$PUBLISH_R2" -eq 0 ] && [ "$PUBLISH_GITHUB" -eq 0 ]; then
    echo "Error: pass --r2, --github, or --all" >&2
    exit 1
fi

run_cmd() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run]'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

compute_sha256() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    else
        shasum -a 256 "$file" | awk '{print $1}'
    fi
}

UPLOAD_FILES=()
for archive in "${ARCHIVES[@]}"; do
    if [ ! -f "$archive" ]; then
        echo "Error: archive not found: $archive" >&2
        exit 1
    fi

    base_name="$(basename "$archive")"
    sha_file="${archive}.sha256"
    sig_file="${sha_file}.sig"

    if [ -n "$SIGN_KEY" ]; then
        echo "==> Signing $base_name with $SIGN_KEY"
        run_cmd "$SLIM_EMU_BIN" image sign "$archive" --key "$SIGN_KEY"
        UPLOAD_FILES+=("$archive" "$sha_file" "$sig_file")
    else
        echo "==> Computing SHA-256 for $base_name (unsigned)"
        if [ "$DRY_RUN" -eq 1 ]; then
            echo "[dry-run] write $sha_file"
        else
            digest="$(compute_sha256 "$archive")"
            printf '%s  %s\n' "$digest" "$base_name" > "$sha_file"
        fi
        UPLOAD_FILES+=("$archive" "$sha_file")
        if [ -f "$sig_file" ]; then
            UPLOAD_FILES+=("$sig_file")
        fi
    fi

    # Include adjacent <tag>-<arch>.manifest.json if present alongside the archive.
    manifest_sidecar="${archive%.tar.zst}.manifest.json"
    if [ -f "$manifest_sidecar" ]; then
        UPLOAD_FILES+=("$manifest_sidecar")
    fi
done

upload_r2_prefix() {
    local prefix="$1"
    if [ -n "$R2_RCLONE_REMOTE" ]; then
        for f in "${UPLOAD_FILES[@]}"; do
            run_cmd rclone copyto "$f" "${R2_RCLONE_REMOTE}/${prefix}/$(basename "$f")" --progress
        done
    else
        if [ -z "$R2_ENDPOINT" ]; then
            echo "Error: set R2_ENDPOINT (or R2_RCLONE_REMOTE) for Cloudflare R2 uploads" >&2
            exit 1
        fi
        for f in "${UPLOAD_FILES[@]}"; do
            run_cmd aws s3 cp "$f" "s3://${R2_BUCKET}/${prefix}/$(basename "$f")" \
                --endpoint-url "$R2_ENDPOINT" \
                --region auto
        done
    fi
}

if [ "$PUBLISH_R2" -eq 1 ]; then
    echo "==> Uploading ${#UPLOAD_FILES[@]} file(s) to Cloudflare R2 (${VERSION}/)"
    upload_r2_prefix "$VERSION"
    if [ "$UPDATE_LATEST" -eq 1 ]; then
        echo "==> Updating Cloudflare R2 latest/ channel"
        upload_r2_prefix "latest"
    fi
fi

upload_github_release() {
    local tag="$1"
    local title="$2"
    local notes="$3"
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "[dry-run] ensure GitHub release $tag in $REPO and upload ${#UPLOAD_FILES[@]} file(s)"
        return
    fi
    if ! gh release view "$tag" --repo "$REPO" >/dev/null 2>&1; then
        gh release create "$tag" \
            --repo "$REPO" \
            --title "$title" \
            --notes "$notes" \
            --latest=false
    fi
    gh release upload "$tag" "${UPLOAD_FILES[@]}" --repo "$REPO" --clobber
}

if [ "$PUBLISH_GITHUB" -eq 1 ]; then
    gh_tag="images-${VERSION}"
    echo "==> Mirroring ${#UPLOAD_FILES[@]} file(s) to GitHub Releases (${REPO} @ ${gh_tag})"
    upload_github_release \
        "$gh_tag" \
        "SlimEmu Android Images (${VERSION})" \
        "Prebuilt SlimEmu Android VirtIO image bundles for ${VERSION}. Use \`slim-emu image pull android-36 --source github\` to pull from GitHub Releases."
    if [ "$UPDATE_LATEST" -eq 1 ]; then
        echo "==> Updating rolling GitHub Releases mirror (${REPO} @ images-latest)"
        upload_github_release \
            "images-latest" \
            "SlimEmu Android Images (latest)" \
            "Rolling mirror of the latest SlimEmu Android VirtIO image bundles (currently ${VERSION}). Published with \`--latest=false\` so CLI releases remain the repository's Latest Release."
    fi
fi

echo "==> Done! Published ${#UPLOAD_FILES[@]} file(s) for ${VERSION}."
