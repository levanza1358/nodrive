#!/bin/sh
set -eu

usage() {
  echo "Usage: $0 BACKUP.tar.gz DATA_DIR [STATE_DIR]" >&2
  echo "NoDrive must be stopped. Destination directories must be absent or empty." >&2
  exit 2
}

[ "$#" -ge 2 ] && [ "$#" -le 3 ] || usage
archive=$1
data_dir=$2
state_dir=${3:-$data_dir}
[ -f "$archive" ] || { echo "Backup not found: $archive" >&2; exit 1; }

for dest in "$data_dir" "$state_dir"; do
  if [ -d "$dest" ] && [ -n "$(find "$dest" -mindepth 1 -maxdepth 1 -print -quit)" ]; then
    echo "Refusing to restore into non-empty directory: $dest" >&2; exit 1
  fi
done

# Reject absolute paths and parent traversal before extracting the trusted format.
if tar -tzf "$archive" | grep -Eq '(^|/)\.\.(/|$)|^/'; then
  echo "Unsafe path in backup archive" >&2; exit 1
fi
tmp=$(mktemp -d "${TMPDIR:-/tmp}/nodrive-restore.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
tar -C "$tmp" -xzf "$archive"
[ -d "$tmp/data" ] || { echo "Archive is not a NoDrive backup (data/ missing)" >&2; exit 1; }
mkdir -p "$data_dir"
cp -a "$tmp/data/." "$data_dir/"
if [ "$state_dir" != "$data_dir" ] && [ -d "$tmp/state" ]; then
  mkdir -p "$state_dir"
  cp -a "$tmp/state/." "$state_dir/"
fi
echo "Restore complete. Verify ownership and permissions before starting NoDrive."
