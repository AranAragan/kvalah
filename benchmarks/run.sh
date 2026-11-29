#!/bin/sh
set -eu
base=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
case "${1:-}" in
  hybrid) script=hybrid/run.mjs ;;
  micro) script=distributed/micro.mjs ;;
  inference) script=distributed/server.mjs ;;
  compare) script=distributed/compare.mjs ;;
  ollama) script=distributed/ollama.mjs ;;
  lan) script=network/probe-lan.mjs ;;
  network) script=network/run.mjs ;;
  network-model) script=network/model.mjs ;;
  summary) script=analyze.mjs ;;
  *) printf '%s\n' 'Choose hybrid, micro, inference, compare, ollama, lan, network, network-model or summary' >&2; exit 2 ;;
esac
shift
exec node "$base/$script" "$@"
