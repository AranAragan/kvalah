#!/usr/bin/env bash
set -eu
export GIT_OPTIONAL_LOCKS=0
home_path() {
  case "$1" in
    '~/'*) printf '%s/%s\n' "$HOME" "$(/bin/echo "$1" | /usr/bin/cut -c3-)" ;;
    /*) printf '%s\n' "$1" ;;
    *) return 21 ;;
  esac
}
root=$(cd -P "$(home_path "$1")" && pwd -P)
rust_bin=$(home_path "$2")
node_bin=$(home_path "$3")
python=$(home_path "$4")
git_read() { /usr/bin/git -c core.fsmonitor=false -C "$root" "$@"; }
test "$(git_read rev-parse --show-toplevel)" = "$root"
probe() {
  name="$1"
  shift
  if value=$("$@" 2>/dev/null); then
    printf '%s=%s\n' "$name" "$(printf '%s' "$value" | /usr/bin/tr '\n' '|')"
  else
    printf '%s=unavailable_exit_%s\n' "$name" "$?"
  fi
}
probe architecture /usr/bin/uname -m
probe process_architecture /usr/bin/arch
probe rosetta /usr/sbin/sysctl -n sysctl.proc_translated
probe os /usr/bin/sw_vers -productVersion
probe os_build /usr/bin/sw_vers -buildVersion
probe hardware /usr/sbin/sysctl -n hw.model
probe ram_bytes /usr/sbin/sysctl -n hw.memsize
probe memory_pressure /usr/sbin/sysctl -n kern.memorystatus_vm_pressure_level
probe xcode /usr/bin/xcodebuild -version
probe sdk /usr/bin/xcrun --no-cache --sdk macosx --show-sdk-version
probe toolchains "$rust_bin/rustup" toolchain list
probe rust_1_89 "$rust_bin/rustup" run 1.89.0 rustc --version --verbose
probe node /usr/bin/env -u NODE_OPTIONS "$node_bin/node" --version
probe python "$python" -I -B --version
probe original_head git_read rev-parse HEAD
probe original_tree git_read rev-parse 'HEAD^{tree}'
printf 'tracked_changes=%s\n' "$(git_read status --porcelain=v1 -uno | /usr/bin/awk 'END{print NR}')"
printf 'untracked_entries=%s\n' "$(git_read ls-files --others --exclude-standard -z | /usr/bin/tr -cd '\000' | /usr/bin/wc -c | /usr/bin/tr -d ' ')"
printf 'tracked_diff_sha256=%s\n' "$(git_read diff --no-ext-diff --no-textconv --binary --full-index HEAD -- | /usr/bin/shasum -a 256 | /usr/bin/awk '{print $1}')"
printf 'worktree_count=%s\n' "$(git_read worktree list --porcelain | /usr/bin/awk '/^worktree /{n++}END{print n+0}')"
printf 'free_kib=%s\n' "$(/bin/df -Pk "$root" | /usr/bin/awk 'NR==2{print $4}')"
printf 'on_ac=%s\n' "$(/usr/bin/pmset -g batt | /usr/bin/awk '/AC Power/{a=1} END{print a+0}')"
printf 'therm=%s\n' "$(/usr/bin/pmset -g therm 2>/dev/null | /usr/bin/tr '\n' '|' || true)"
printf 'build_or_kvalah_processes=%s\n' "$(/bin/ps -ax -o comm= | /usr/bin/awk '$0 ~ /(^|\/)(cargo|rustc|kvalah-desktop|kvalah-daemon|llama-server)$/ {n++}END{print n+0}')"
