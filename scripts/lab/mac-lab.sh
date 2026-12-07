#!/usr/bin/env bash
set -euo pipefail
umask 077

fail() { printf '%s\n' "$*" >&2; exit 1; }
home_path() {
  case "$1" in
    '~/'*) printf '%s/%s\n' "$HOME" "${1:2}" ;;
    /*) printf '%s\n' "$1" ;;
    *) fail 'Use an absolute or home-relative lab path' ;;
  esac
}
sha() { /usr/bin/shasum -a 256 "$1" | awk '{print $1}'; }

[[ $# -ge 7 ]] || fail 'Usage: mac-lab.sh ACTION WORKSPACE RUN RUST_BIN NODE_BIN PYTHON TOOLCHAIN [REVISION] [BUNDLE_SHA256]'
action=$1
root=$(cd -P "$(home_path "$2")" && pwd -P)
run=$3
export PATH="$(home_path "$4"):$(home_path "$5"):$PATH"
python=$(home_path "$6")
toolchain=$7
revision=${8-}
bundle_sha=${9-}
[[ "$run" =~ ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$ ]] || fail 'Invalid run identifier'
[[ "$(uname -ms)" = 'Darwin arm64' ]] || fail 'Expected a physical Darwin ARM64 lab'
[[ "$(git -C "$root" rev-parse --show-toplevel)" = "$root" ]] || fail 'Expected the dedicated Git checkout'

export PYTHONDONTWRITEBYTECODE=1 HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1
export CUDA_VISIBLE_DEVICES=-1 CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true
lab="$root/rust/target/kvalah-mac-lab"
stage="$lab/$run"
source="$stage/source"
report="$stage/report"

snapshot_original() {
  git -C "$root" rev-parse HEAD
  git -C "$root" status --porcelain=v1
  git -C "$root" diff --no-ext-diff --binary --full-index HEAD -- | /usr/bin/shasum -a 256
}

if [[ "$action" = inspect ]]; then
  uname -ms
  /usr/bin/sw_vers -productVersion
  /usr/sbin/sysctl hw.model hw.memsize kern.memorystatus_vm_pressure_level
  rustc "+$toolchain" -Vv
  node --version
  "$python" --version
  snapshot_original
  exit
fi

git -C "$root" check-ignore -q "$lab/"
if [[ "$action" = init ]]; then
  mkdir -p "$lab"
  [[ "$(cd -P "$lab" && pwd -P)" = "$lab" ]] || fail 'Lab directory resolves outside the checkout'
  mkdir "$stage"
  mkdir "$report"
  snapshot_original > "$report/original-before.txt"
  git -C "$root" diff --no-ext-diff --binary --full-index HEAD -- > "$stage/original.patch"
  printf '%s\n' 'Isolated lab run initialized'
  exit
fi
[[ "$(cd -P "$stage" && pwd -P)" = "$stage" ]] || fail 'Lab run resolves outside the checkout'
[[ "$(cd -P "$report" && pwd -P)" = "$report" ]] || fail 'Evidence directory resolves outside the lab run'

if [[ "$action" = prepare ]]; then
  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] || fail 'Pin an exact commit SHA'
  if [[ -n "$bundle_sha" ]]; then
    [[ "$bundle_sha" =~ ^[0-9a-f]{64}$ && "$(sha "$stage/source.bundle")" = "$bundle_sha" ]] || fail 'Git bundle checksum mismatch'
    git -C "$root" bundle verify "$stage/source.bundle"
    git -C "$root" bundle unbundle "$stage/source.bundle"
  fi
  git -C "$root" worktree add --detach "$source" "$revision"
  git -C "$source" log -1 --format='%H%n%T' > "$report/source.txt"
  sha "$source/rust/Cargo.lock" > "$report/cargo-lock-sha256.txt"
  exit
fi

[[ "$(cd -P "$source" && pwd -P)" = "$source" ]] || fail 'Source directory resolves outside the lab run'
cd "$source"
[[ "$(git rev-parse HEAD)" = "$(head -1 "$report/source.txt")" && -z "$(git status --porcelain=v1)" ]] || fail 'Lab source differs from prepared revision'
export CARGO_TARGET_DIR="$lab/cargo-target"
[[ ! -L "$CARGO_TARGET_DIR" ]] || fail 'Unexpected Cargo target symlink'

case "$action" in
  build)
    build_lock="$lab/build.lock"
    mkdir "$build_lock"
    trap 'rmdir "$build_lock"' EXIT
    [[ ! -e "$stage/bin" && ! -L "$stage/bin" ]] || fail 'This run already contains built binaries'
    if ! cargo "+$toolchain" build --manifest-path rust/Cargo.toml --workspace --release --locked --offline > "$report/build.log" 2>&1; then
      tail -30 "$report/build.log" >&2
      exit 1
    fi
    mkdir "$stage/bin"
    for exe in kvalah-desktop kvalah-daemon; do
      cp "$CARGO_TARGET_DIR/release/$exe" "$stage/bin/$exe"
      /usr/bin/lipo -verify_arch arm64 "$stage/bin/$exe"
      printf '%s  %s\n' "$(sha "$stage/bin/$exe")" "$exe"
    done | tee "$report/binaries.sha256"
    ;;
  test)
    bin="$stage/bin/kvalah-desktop"
    [[ -x "$bin" ]] || fail 'Build the lab binaries before testing'
    failures=0
    check() {
      local name=$1 status=0
      shift
      "$@" > "$report/$name.log" 2>&1 || status=$?
      printf '%s %s\n' "$name" "$status" | tee -a "$report/tests.status"
      if [[ $status != 0 ]]; then failures=1; tail -20 "$report/$name.log" >&2; fi
    }
    : > "$report/tests.status"
    check fmt cargo "+$toolchain" fmt --manifest-path rust/Cargo.toml --all -- --check
    check clippy cargo "+$toolchain" clippy --manifest-path rust/Cargo.toml --workspace --all-targets --locked --offline -- -D warnings
    check tests cargo "+$toolchain" test --manifest-path rust/Cargo.toml --workspace --locked --offline
    check native-http node rust/tests/rust07completion/native-http.mjs "$bin" "$report/native-http.json"
    check compute-native node rust/tests/rust07completion/compute-native.mjs "$bin" "$report/compute-native.json" "$python"
    check lan-rebind node rust/tests/rust07final/lan-rebind.mjs "$bin" "$report/lan-rebind.json"
    exit "$failures"
    ;;
  msrv)
    cargo +1.89.0 test --manifest-path rust/Cargo.toml --workspace --locked --offline > "$report/msrv.log" 2>&1 || {
      tail -30 "$report/msrv.log" >&2
      exit 1
    }
    ;;
  mlx)
    [[ -x "$stage/bin/kvalah-desktop" ]] || fail 'Build the lab binaries before checking MLX'
    node rust/tests/rust07final/darwin-mlx-runtime.mjs "$stage/bin/kvalah-desktop" "$python" "$report/mlx-runtime.json"
    ;;
  mlx-training-preflight)
    [[ -x "$stage/bin/kvalah-desktop" ]] || fail 'Build the lab binaries before checking MLX'
    fixture_path="$(cd -P "$(home_path "${9:?An independent MLX fixture directory is required}")" && pwd -P)"
    [[ "$fixture_path" = "$root/rust/target/"* ]] || fail 'The MLX fixture must be inside the isolated lab target directory'
    [[ "$(/usr/sbin/sysctl -n kern.memorystatus_vm_pressure_level)" = 1 ]] || fail 'Apple Unified Memory pressure is above normal'
    node rust/tests/rust07final/darwin-mlx-preflight.mjs "$stage/bin/kvalah-desktop" "$python" \
      "$fixture_path/conversion.provenance.json" "$report/mlx-training-preflight.json"
    ;;
  bench)
    bin="$stage/bin/kvalah-desktop"
    [[ -x "$bin" ]] || fail 'Build the lab binaries before benchmarking'
    export KVALAH_CANDIDATE_SHA
    KVALAH_CANDIDATE_SHA=$(git rev-parse HEAD)
    for sample in cold warm; do
      node rust/tests/rust07final/b09.mjs "$bin" "$report/b09-$sample.json" "$sample" 100 > "$report/b09-$sample.log" 2>&1 || {
        tail -30 "$report/b09-$sample.log" >&2
        exit 1
      }
    done
    "$python" rust/tests/rust07final/b09_summary.py "$report/b09-summary.json" "$report/b09-cold.json" "$report/b09-warm.json"
    ;;
  metal|worker)
    [[ -x "$stage/bin/kvalah-desktop" ]] || fail 'Build the lab binaries before testing'
    [[ "$(/usr/sbin/sysctl -n kern.memorystatus_vm_pressure_level)" = 1 ]] || fail 'Apple Unified Memory pressure is above normal'
    [[ "$(sha "$stage/engine.tar.gz")" = '264fd872de61679c45ad57e1e21c2a2a54e29b35734ecf3d50f24166447ab8d2' ]] || fail 'Expected the pinned upstream ARM64 engine archive'
    [[ "$(sha "$stage/stories260K.gguf")" = '270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d' ]] || fail 'Expected the pinned public GGUF fixture'
    if [[ ! -d "$stage/engine" ]]; then
      mkdir "$stage/engine"
      /usr/bin/tar -xzf "$stage/engine.tar.gz" -C "$stage/engine"
    fi
    engine="$stage/engine/llama-b12651"
    /usr/bin/lipo -verify_arch arm64 "$engine/llama-server"
    /usr/bin/lipo -verify_arch arm64 "$engine/ggml-rpc-server"
    printf '%s  engine.tar.gz\n' "$(sha "$stage/engine.tar.gz")" > "$report/engine.sha256"
    printf '%s  stories260K.gguf\n' "$(sha "$stage/stories260K.gguf")" >> "$report/engine.sha256"
    if [[ "$action" = worker ]]; then
      exec node rust/tests/rust07final/physical-lan.mjs worker "$stage/bin/kvalah-desktop" "$engine" metal \
        "${8:?Worker IP required}" "${9:?Host IP required}" "${10:?Discovery port required}" \
        "${11:?Discovery mode required}" "$report/lan-worker-${11}.json"
    fi
    "$python" rust/tests/rust07final/darwin-rpc-startup.py "$engine/ggml-rpc-server" "$engine/llama-server" "$report/upstream-rpc"
    node rust/tests/rust07completion/network-product.mjs "$stage/bin/kvalah-desktop" "$engine" "$stage/stories260K.gguf" "$report/metal.json" --metal
    ;;
  collect)
    snapshot_original > "$report/original-after.txt"
    if cmp -s "$report/original-before.txt" "$report/original-after.txt"; then
      printf '%s\n' 'UNCHANGED' > "$report/original-integrity.txt"
    else
      printf '%s\n' 'CHANGED DURING RUN' > "$report/original-integrity.txt"
    fi
    (
      cd "$report"
      [[ ! -L upstream-rpc ]] || fail 'Unexpected RPC evidence symlink'
      artifacts=()
      for file in ./*.json ./*.log ./*.sha256 ./*.txt ./*.status ./upstream-rpc/*.json ./upstream-rpc/*.log; do
        if [[ -f "$file" && ! -L "$file" && "$file" != './SHA256SUMS.txt' ]]; then
          artifacts+=("$file")
        fi
      done
      /usr/bin/shasum -a 256 "${artifacts[@]}" > SHA256SUMS.txt
      /usr/bin/tar -czf "$stage/results.tar.gz" "${artifacts[@]}" ./SHA256SUMS.txt
    )
    (cd "$stage" && /usr/bin/shasum -a 256 results.tar.gz > results.tar.gz.sha256)
    ;;
  *) fail 'Unknown lab action' ;;
esac
exit
