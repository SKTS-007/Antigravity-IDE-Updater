#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: uninstall.sh [OPTIONS]

Uninstall Antigravity 2.0 or Antigravity IDE.

Options:
  --app, --agent   Uninstall Antigravity 2.0
  --ide            Uninstall Antigravity IDE
  --both           Uninstall both
  --user           Only remove files under ~/.local
  --self, --purge  Also remove antigravity-update
  --dry-run        Preview actions without making changes
  -y, --yes        Accept prompts automatically
  -h, --help       Show this help message and exit

Environment:
  ANTIGRAVITY_RELEASE_REPO      GitHub repo for releases (default: SKTS-007/Antigravity-IDE-Updater)
  ANTIGRAVITY_RELEASE_BASE_URL  Override release download base URL
EOF
}

for arg in "$@"; do
    case "$arg" in
        -h|--help)
            usage
            exit 0
            ;;
        --)
            break
            ;;
    esac
done

TMP_DIR=""
cleanup() {
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64) ASSET_NAME="antigravity-update-linux-x86_64" ;;
    aarch64|arm64) ASSET_NAME="antigravity-update-linux-aarch64" ;;
    *)
        echo "Error: Unsupported CPU architecture: $ARCH" >&2
        exit 1
        ;;
esac

SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" ]]; then
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" 2>/dev/null && pwd || true)"
fi

CLI_PATH=""
if [[ -x "$HOME/.local/bin/antigravity-update" ]]; then
    CLI_PATH="$HOME/.local/bin/antigravity-update"
elif [[ -z "${ANTIGRAVITY_RELEASE_BASE_URL:-}" && -n "$SCRIPT_DIR" && -x "$SCRIPT_DIR/target/release/antigravity-update" ]]; then
    CLI_PATH="$SCRIPT_DIR/target/release/antigravity-update"
elif command -v antigravity-update >/dev/null 2>&1; then
    CLI_PATH="$(command -v antigravity-update)"
else
    for tool in curl sha256sum; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            echo "Error: Required tool '${tool}' is missing." >&2
            exit 1
        fi
    done

    REPO="${ANTIGRAVITY_RELEASE_REPO:-SKTS-007/Antigravity-IDE-Updater}"
    BASE_URL="${ANTIGRAVITY_RELEASE_BASE_URL:-https://github.com/${REPO}/releases/latest/download}"
    BASE_URL="${BASE_URL%/}"

    TMP_DIR="$(mktemp -d)"
    curl -fsSL "${BASE_URL}/${ASSET_NAME}" -o "$TMP_DIR/${ASSET_NAME}"
    curl -fsSL "${BASE_URL}/SHA256SUMS" -o "$TMP_DIR/SHA256SUMS"

    checksum_line="$(grep -E "^[0-9a-fA-F]{64}[[:space:]]+\\*?${ASSET_NAME}\$" "$TMP_DIR/SHA256SUMS" | head -n 1 || true)"
    if [[ -z "$checksum_line" ]]; then
        echo "Error: SHA256SUMS does not contain a valid entry for ${ASSET_NAME}." >&2
        exit 1
    fi

    if ! printf '%s\n' "$checksum_line" | (cd "$TMP_DIR" && sha256sum -c --status -); then
        echo "Error: SHA-256 verification failed for downloaded ${ASSET_NAME}." >&2
        exit 1
    fi

    chmod 0755 "$TMP_DIR/${ASSET_NAME}"
    CLI_PATH="$TMP_DIR/${ASSET_NAME}"
fi

"$CLI_PATH" uninstall "$@"
