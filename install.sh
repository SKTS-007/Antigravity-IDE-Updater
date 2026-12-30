#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: install.sh [OPTIONS]

Install Antigravity 2.0 or Antigravity IDE into ~/.local.

Options:
  --mode <app|ide|agent>  App to install (prompted if omitted)
  --gui                   Launch the graphical installer UI instead of CLI install
  --user                  Compatibility no-op (always installs to ~/.local)
  --url <url>             Override upstream tarball URL
  --dry-run               Preview actions without making changes
  -y, --yes               Accept prompts automatically
  --no-timer              Skip enabling the systemd user update timer
  -h, --help              Show this help message and exit

Environment:
  ANTIGRAVITY_RELEASE_REPO      GitHub repo for releases (default: SKTS-007/Antigravity-IDE-Updater)
  ANTIGRAVITY_RELEASE_BASE_URL  Override release download base URL
EOF
}

DRY_RUN=0
LAUNCH_GUI=0
PASSTHROUGH=()
skip_next=0
for arg in "$@"; do
    if [[ "$skip_next" -eq 1 ]]; then
        PASSTHROUGH+=("$arg")
        skip_next=0
        continue
    fi
    case "$arg" in
        -h|--help)
            usage
            exit 0
            ;;
        --gui)
            LAUNCH_GUI=1
            continue
            ;;
        --dry-run)
            DRY_RUN=1
            ;;
        --mode|--url)
            skip_next=1
            ;;
        --)
            PASSTHROUGH+=("$arg")
            break
            ;;
    esac
    PASSTHROUGH+=("$arg")
done

TMP_DIR=""
STAGE_CLI=""
cleanup() {
    if [[ -n "$STAGE_CLI" && -e "$STAGE_CLI" ]]; then
        rm -f "$STAGE_CLI"
    fi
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

SOURCE_CLI=""
if [[ -z "${ANTIGRAVITY_RELEASE_BASE_URL:-}" && -n "$SCRIPT_DIR" ]]; then
    if [[ -x "$SCRIPT_DIR/target/release/antigravity-update" ]]; then
        SOURCE_CLI="$SCRIPT_DIR/target/release/antigravity-update"
    elif [[ -f "$SCRIPT_DIR/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
        echo "Building antigravity-update from source (release profile)..."
        (cd "$SCRIPT_DIR" && cargo build --release)
        SOURCE_CLI="$SCRIPT_DIR/target/release/antigravity-update"
    fi
fi

if [[ -z "$SOURCE_CLI" ]]; then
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
    SOURCE_CLI="$TMP_DIR/${ASSET_NAME}"
fi

SUBCMD="install"
if [[ "$LAUNCH_GUI" -eq 1 ]]; then
    SUBCMD="gui"
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
    "$SOURCE_CLI" "$SUBCMD" "${PASSTHROUGH[@]}"
else
    TARGET_DIR="$HOME/.local/bin"
    TARGET_CLI="$TARGET_DIR/antigravity-update"
    mkdir -p "$TARGET_DIR"

    if [[ ! "$SOURCE_CLI" -ef "$TARGET_CLI" ]]; then
        STAGE_CLI="$TARGET_DIR/.antigravity-update.tmp.$$"
        cp "$SOURCE_CLI" "$STAGE_CLI"
        chmod 0755 "$STAGE_CLI"
        mv -f "$STAGE_CLI" "$TARGET_CLI"
        STAGE_CLI=""
    fi

    "$TARGET_CLI" "$SUBCMD" "${PASSTHROUGH[@]}"
fi
