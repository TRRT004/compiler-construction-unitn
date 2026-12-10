#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
ORIGINAL_REPO="$REPO_ROOT/A2/original_repo"
OUT_ZIP="${1:-$SCRIPT_DIR/A3_submission.zip}"

if [ ! -f "$ORIGINAL_REPO/rwetac/Cargo.toml" ]; then
    echo "Missing A2/original_repo. Run 'git submodule update --init' first." >&2
    exit 1
fi

if [[ "$OUT_ZIP" != /* ]]; then
    OUT_ZIP="$(pwd)/$OUT_ZIP"
fi

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

cp -a "$REPO_ROOT/rwetac" "$STAGE_DIR/rwetac"
mkdir -p "$STAGE_DIR/original_repo"
cat > "$STAGE_DIR/original_repo/Cargo.toml" << 'EOF'
[workspace]
members = [
    "rwetac"
]
resolver = "3"

[workspace.package]
license = "MIT"
EOF
cp -a "$ORIGINAL_REPO/Cargo.lock" "$STAGE_DIR/original_repo/Cargo.lock"
cp -a "$ORIGINAL_REPO/architecture.md" "$STAGE_DIR/original_repo/architecture.md"
cp -a "$ORIGINAL_REPO/rwetac" "$STAGE_DIR/original_repo/rwetac"
cp -a "$REPO_ROOT/architecture.md" "$STAGE_DIR/architecture.md"
cp -a "$REPO_ROOT/Cargo.lock" "$STAGE_DIR/Cargo.lock"

cat > "$STAGE_DIR/Cargo.toml" << 'EOF'
[package]
name = "a3_cse"
version = "0.1.0"
edition = "2024"
license.workspace = true

[dependencies]
anyhow = "1.0.99"
wasmer = "6.0.1"

[workspace]
members = [
    "rwetac"
]
exclude = ["original_repo"]
resolver = "3"

[workspace.package]
license = "MIT"
EOF

mkdir -p "$STAGE_DIR/src" "$STAGE_DIR/examples"
cp -a "$SCRIPT_DIR/src/main.rs" "$STAGE_DIR/src/main.rs"
cp -a "$SCRIPT_DIR/README.md" "$STAGE_DIR/README.md"
EXTRA_FILES=()
if [ -f "$SCRIPT_DIR/assignment_3.pdf" ]; then
    cp -a "$SCRIPT_DIR/assignment_3.pdf" "$STAGE_DIR/assignment_3.pdf"
    EXTRA_FILES+=(assignment_3.pdf)
fi

for f in "$SCRIPT_DIR/examples"/*.eta; do
    [ -e "$f" ] || continue
    cp -L "$f" "$STAGE_DIR/examples/$(basename "$f")"
done

rm -f "$OUT_ZIP"
(
    cd "$STAGE_DIR"
    zip -r -q "$OUT_ZIP" README.md rwetac original_repo src examples Cargo.toml Cargo.lock architecture.md "${EXTRA_FILES[@]}"
)

echo "Created zip archive at: $OUT_ZIP"
