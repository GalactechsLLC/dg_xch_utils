#!/usr/bin/env bash
# Builds every published dgx file inside containers and writes them, with checksums, to
# dist/<version>/. Run from anywhere inside the repository.
#
#   docker/build-release.sh [amd64|arm64|windows ...]   # default: all three
#
# CARGO_BUILD_JOBS limits the compiler's parallelism (default 16).
# WINDOWS_CUDA names the directory plotter/cuda/build-windows.ps1 wrote on a Windows machine
# (gh3/ and pos2/); with it the Windows build gets CUDA plotting.
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
test -n "$version" || { echo "cannot read the workspace version" >&2; exit 1; }
out="dist/$version"
jobs="${CARGO_BUILD_JOBS:-16}"
targets=("$@")
test "${#targets[@]}" -gt 0 || targets=(amd64 arm64 windows)

for target in "${targets[@]}"; do
  case "$target" in
    amd64 | arm64 | windows) ;;
    *) echo "unknown target: $target (use amd64, arm64 or windows)" >&2; exit 1 ;;
  esac
  echo "== $target"
  staging=$(mktemp -d)
  extra=()
  if [ "$target" = windows ] && [ -n "${WINDOWS_CUDA:-}" ]; then
    extra=(--build-context "windows-cuda=$WINDOWS_CUDA")
  fi
  docker buildx build --file docker/Dockerfile.release --target "export-$target" \
    --build-arg "CARGO_BUILD_JOBS=$jobs" "${extra[@]}" --output "type=local,dest=$staging" .
  mkdir -p "$out/$target"
  cp "$staging/$target/"* "$out/$target/"
  rm -rf "$staging"
done

(cd "$out" && find . -type f ! -name SHA256SUMS -printf '%P\n' | sort | xargs sha256sum > SHA256SUMS)
echo "== wrote $out"
cat "$out/SHA256SUMS"
