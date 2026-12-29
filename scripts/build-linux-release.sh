#!/usr/bin/env bash
# Build a signed native Linux package; never publish it.
set -euo pipefail
umask 077
export LC_ALL=C
cd "$(dirname "$0")/.."
[[ "$(uname -s):$(uname -m)" == Linux:x86_64 ]] || { echo "Linux x86_64 required" >&2; exit 2; }
# The commit named in the manifest must actually be the build input.
[[ -z "$(git status --porcelain --untracked-files=normal)" ]] || { echo "Clean committed checkout required" >&2; exit 2; }
version=$(python3 -c 'import tomllib;print(tomllib.load(open("Cargo.toml","rb"))["workspace"]["package"]["version"])')
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && "${PACKAGE_VERSION:-$version}" == "$version" ]] || { echo "Version must match Cargo.toml" >&2; exit 2; }
sha=$(git rev-parse --verify HEAD)
[[ "$sha" =~ ^[0-9a-f]{40}$ ]]
if [[ -n "${EXPECTED_COMMIT:-}" && "$EXPECTED_COMMIT" != "$sha" ]]; then echo "Commit mismatch" >&2; exit 2; fi
if [[ -n "${EXPECTED_TAG:-}" && "$EXPECTED_TAG" != "v$version" ]]; then echo "Tag version mismatch" >&2; exit 2; fi
schema=$(sed -n 's/^pub const SCHEMA_VERSION: u32 = \([0-9][0-9]*\);$/\1/p' crates/workspace-server/src/storage.rs)
# Only explicitly reviewed schemas are accepted; never silently advertise
# compatibility for an unknown future migration.
case "$schema" in
  11|12) min_schema=9 ;;
  *) echo "Review migration compatibility before packaging a new schema" >&2; exit 2 ;;
esac
phase="${1:-all}"
case "$phase" in all|build|package) ;; *) echo "Use build or package" >&2; exit 2;; esac
mode="${PACKAGE_SIGN:-false}"
case "$mode" in true|false) ;; *) echo "Invalid PACKAGE_SIGN" >&2; exit 2;; esac
if [[ "$phase" != package ]]; then
  [[ "$mode" == false && -z "${PACKAGE_KEY:-}" ]] || { echo "First build without any signing key; then use package phase" >&2; exit 2; }
fi
if [[ "$mode" == true ]]; then
  [[ -n "${PACKAGE_KEY:-}" && -f "$PACKAGE_KEY" && ! -L "$PACKAGE_KEY" ]] || { echo "Explicit regular private signing key required" >&2; exit 2; }
  key=$(realpath -- "$PACKAGE_KEY")
  repo=$(pwd -P)
  [[ "$key" != "$repo" && "$key" != "$repo/"* ]] || { echo "Signing key must be outside repository" >&2; exit 2; }
  key_meta=$(stat -c '%u:%a:%h' -- "$key")
  [[ "$key_meta" == "$EUID:600:1" || "$key_meta" == "$EUID:400:1" ]] || { echo "Signing key must be private, owned and single-linked" >&2; exit 2; }
else
  [[ -z "${PACKAGE_KEY:-}" ]] || { echo "TEST must not use a production key" >&2; exit 2; }
fi
# Do not inherit secret values or arbitrary compiler flags from the dispatch.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export SOURCE_DATE_EPOCH=$(git show -s --format=%ct "$sha")
export WORKSPACE_BUILD_SHA="$sha"
export WORKSPACE_BUILD_TIME="unix:$SOURCE_DATE_EPOCH"
export RUSTFLAGS="-C target-cpu=x86-64"
if [[ "$phase" != package ]]; then
  # The target CPU baseline must not be overridden by Cargo environment
  # variables that take precedence over RUSTFLAGS or bypass our pinned rustc.
  for override in CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS; do
    [[ ! -v "$override" ]] || { echo "Release compiler override refused: $override" >&2; exit 2; }
  done
  [[ "$(rustc --version)" == "rustc 1.100.0 "* ]] || { echo "Rust 1.100.0 required" >&2; exit 2; }
  [[ "$(node --version)" == v24.* ]] || { echo "Node.js 24 required" >&2; exit 2; }
  python3 -I -B scripts/test-linux-deployment.py
  python3 -I -B scripts/test-linux-release-guards.py
  npm --prefix web ci --no-audit --no-fund
  npm --prefix web run typecheck
  npm --prefix web run build
  cargo build --release --locked -p workspace-cli --features web-ui
  bash scripts/build-linux-musl.sh
  (
    cd "$CARGO_TARGET_DIR"
    printf '%s\n' "$sha" > workspace-linux-build-commit
    sha256sum release/workspace x86_64-unknown-linux-musl/release/workspace-helper \
      x86_64-unknown-linux-musl/release/workspace-egress > workspace-linux-build.sha256
  )
  if [[ "$phase" == build ]]; then exit 0; fi
fi
[[ "$(cat "$CARGO_TARGET_DIR/workspace-linux-build-commit")" == "$sha" ]] || { echo "Build provenance mismatch" >&2; exit 2; }
(cd "$CARGO_TARGET_DIR" && sha256sum --strict -c workspace-linux-build.sha256)

native="$CARGO_TARGET_DIR/release/workspace"
[[ -s web/dist/index.html && -x "$native" ]]
file "$native" | grep -q 'ELF 64-bit.*x86-64'
version_info=$("$native" --version --config /dev/null)
grep -Fxq "ALXPRGS Workspace $version" <<< "$version_info"
grep -Fxq "build: $sha" <<< "$version_info"
for binary in workspace-helper workspace-egress; do
  path="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/$binary"
  file "$path" | grep -q 'ELF 64-bit.*x86-64'
  headers=$(readelf -l "$path")
  [[ "$headers" != *INTERP* ]] || { echo "Nonstatic helper" >&2; exit 2; }
  dynamic=$(readelf -d "$path")
  [[ "$dynamic" != *NEEDED* ]] || { echo "Dynamic helper dependency" >&2; exit 2; }
done
mkdir -p dist
# Serialize publication of local output names, not model/runtime actions.
# A second producer must not silently overwrite or claim another zip.
exec 9>dist/.linux-package.lock
flock -n 9 || { echo "Another package writer is active" >&2; exit 2; }
stage=$(mktemp -d "$PWD/dist/.linux-stage.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$stage/files/linux" "$stage/files/deploy"
install -m 0755 "$native" "$stage/files/workspace"
for binary in workspace-helper workspace-egress; do
  install -m 0755 "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/$binary" "$stage/files/linux/$binary"
done
install -m 0755 deploy/linux/alxprgs-quota "$stage/files/deploy/alxprgs-quota"
install -m 0644 deploy/linux/workspace.service deploy/linux/config.example.toml deploy/linux/nginx.example.conf deploy/linux/alxprgs-workspace-quota.sudoers "$stage/files/deploy/"
install -m 0644 docs/LINUX_DEPLOYMENT.md docs/RELEASES.md docs/UPDATE.md "$stage/files/"
if [[ "$mode" == true ]]; then
  filename="workspace-$version-linux-x86_64.zip"
  channel=stable
  verify=()
else
  filename="workspace-$version-linux-x86_64-TEST.zip"
  channel=test
  "$native" release keygen --out "$stage/test-key"
  key="$stage/test-key/release-signing-key.pk8"
  verify=(--public-key "$stage/test-key/release-public-key.txt")
fi
[[ ! -e "dist/$filename" && ! -L "dist/$filename" && ! -e "dist/$filename.sha256" && ! -L "dist/$filename.sha256" && ! -e "dist/$filename.test-public-key.txt" && ! -L "dist/$filename.test-public-key.txt" ]] || { echo "Refusing to overwrite an existing package" >&2; exit 2; }
"$native" release package --files "$stage/files" --output "$stage/$filename" \
  --release-version "$version" --git-sha "$sha" --build-time-unix "$SOURCE_DATE_EPOCH" \
  --schema-version "$schema" --min-schema "$min_schema" --max-schema "$schema" --channel "$channel" \
  --changelog docs/RELEASE_NOTES.md --key "$key"
"$native" release verify --package "$stage/$filename" "${verify[@]}"
# Test builds must also FAIL the embedded production trust check.
if [[ "$mode" == false ]] && "$native" release verify --package "$stage/$filename" >/dev/null 2>&1; then
  echo "TEST package unexpectedly trusted by production key" >&2; exit 2
fi
(cd "$stage" && sha256sum -- "$filename" > "$filename.sha256")
# Same-filesystem exclusive hard links fail if any destination exists;
# unlike mv -n they never report success after skipping a conflicting file.
ln -- "$stage/$filename" "dist/$filename"
ln -- "$stage/$filename.sha256" "dist/$filename.sha256"
if [[ "$mode" == false ]]; then
  ln -- "$stage/test-key/release-public-key.txt" "dist/$filename.test-public-key.txt"
fi
(cd dist && sha256sum --strict -c "$filename.sha256")
echo "Verified $filename (commit $sha); no release published."
