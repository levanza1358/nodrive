#!/bin/sh
set -eu

usage() {
  echo "Usage: $0 OUTPUT.tar.gz [DATA_DIR] [STATE_DIR]" >&2
  echo "Stop NoDrive before running this script to obtain a consistent backup." >&2
  exit 2
}

[ "$#" -ge 1 ] && [ "$#" -le 3 ] || usage
output=$1
data_dir=${2:-${DATA_DIR:-./data}}
state_dir=${3:-${STATE_DIR:-$data_dir}}

[ -d "$data_dir" ] || { echo "DATA_DIR is not a directory: $data_dir" >&2; exit 1; }
[ -d "$state_dir" ] || { echo "STATE_DIR is not a directory: $state_dir" >&2; exit 1; }
[ ! -e "$output" ] || { echo "Refusing to overwrite: $output" >&2; exit 1; }

output_dir=$(dirname "$output")
[ -d "$output_dir" ] || { echo "Output directory does not exist: $output_dir" >&2; exit 1; }
output_abs=$(cd "$output_dir" && pwd -P)/$(basename "$output")
data_abs=$(cd "$data_dir" && pwd -P)
state_abs=$(cd "$state_dir" && pwd -P)
case "$output_abs/" in "$data_abs/"*|"$state_abs/"*)
  echo "Backup output must be outside DATA_DIR and STATE_DIR" >&2; exit 1 ;;
esac

tmp=$(mktemp -d "${TMPDIR:-/tmp}/nodrive-backup.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
mkdir "$tmp/data"
cp -a "$data_abs/." "$tmp/data/"
if [ "$state_abs" != "$data_abs" ]; then
  mkdir "$tmp/state"
  cp -a "$state_abs/." "$tmp/state/"
fi
cat >"$tmp/README.txt" <<EOF
NoDrive backup
Created UTC: $(date -u '+%Y-%m-%dT%H:%M:%SZ')
data/ contains DATA_DIR.
state/ contains STATE_DIR only when it differed from DATA_DIR.
EOF
tar -C "$tmp" -czf "$output_abs" .
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$output_abs" >"$output_abs.sha256"
fi
echo "Backup created: $output_abs"
