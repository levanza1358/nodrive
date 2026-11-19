#!/bin/sh
set -eu

usage() {
  cat >&2 <<'EOF'
Usage: restore.sh BACKUP.tar.gz[.gpg] DATA_DIR [STATE_DIR]

NoDrive must be stopped. Destination directories must be absent or empty.
A .gpg archive is decrypted with gpg first; set NODRIVE_BACKUP_PASSPHRASE_FILE when the backup is
symmetric and gpg cannot prompt on a terminal.
EOF
  exit 2
}

[ "$#" -ge 2 ] && [ "$#" -le 3 ] || usage
archive=$1
data_dir=$2
state_dir=${3:-$data_dir}
pass_file=${NODRIVE_BACKUP_PASSPHRASE_FILE:-}
[ -f "$archive" ] || { echo "Backup not found: $archive" >&2; exit 1; }

for dest in "$data_dir" "$state_dir"; do
  if [ -d "$dest" ] && [ -n "$(find "$dest" -mindepth 1 -maxdepth 1 -print -quit)" ]; then
    echo "Refusing to restore into non-empty directory: $dest" >&2; exit 1
  fi
done

tmp=$(mktemp -d "${TMPDIR:-/tmp}/nodrive-restore.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

# A checksum next to the archive is a corruption guard, not authentication: verify it before the
# bytes are decrypted or extracted, and never restore past a mismatch.
if [ -f "$archive.sha256" ] && command -v sha256sum >/dev/null 2>&1; then
  expected=$(cut -d' ' -f1 "$archive.sha256")
  actual=$(sha256sum "$archive" | cut -d' ' -f1)
  if [ "$expected" != "$actual" ]; then
    echo "Checksum mismatch, refusing to restore: $archive" >&2; exit 1
  fi
fi

plain=$archive
case "$archive" in
  *.gpg)
    plain="$tmp/backup.tar.gz"
    if [ -n "$pass_file" ]; then
      gpg --batch --yes --passphrase-file "$pass_file" --output "$plain" --decrypt "$archive"
    else
      gpg --yes --output "$plain" --decrypt "$archive"
    fi
    ;;
esac

# Reject absolute paths and parent traversal before extracting the trusted format.
if tar -tzf "$plain" | grep -Eq '(^|/)\.\.(/|$)|^/'; then
  echo "Unsafe path in backup archive" >&2; exit 1
fi
tar -C "$tmp" -xzf "$plain"
[ -d "$tmp/data" ] || { echo "Archive is not a NoDrive backup (data/ missing)" >&2; exit 1; }
mkdir -p "$data_dir"
cp -a "$tmp/data/." "$data_dir/"
if [ "$state_dir" != "$data_dir" ] && [ -d "$tmp/state" ]; then
  mkdir -p "$state_dir"
  cp -a "$tmp/state/." "$state_dir/"
fi
echo "Restore complete. Verify ownership and permissions before starting NoDrive."
