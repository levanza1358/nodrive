#!/bin/sh
set -eu

usage() {
  cat >&2 <<'EOF'
Usage: backup.sh OUTPUT.tar.gz[.gpg] [DATA_DIR] [STATE_DIR]

Stop NoDrive before running this script to obtain a consistent backup.

Encryption (recommended). Set at most one:
  NODRIVE_BACKUP_RECIPIENT=gpg-key-id-or-email  asymmetric; needs the recipient's public key
  NODRIVE_BACKUP_PASSPHRASE_FILE=/path/to/pass  symmetric; gpg reads it from a private 0600 file
The output name must end in .gpg whenever encryption is enabled.
EOF
  exit 2
}

[ "$#" -ge 1 ] && [ "$#" -le 3 ] || usage
output=$1
data_dir=${2:-${DATA_DIR:-./data}}
state_dir=${3:-${STATE_DIR:-$data_dir}}
recipient=${NODRIVE_BACKUP_RECIPIENT:-}
pass_file=${NODRIVE_BACKUP_PASSPHRASE_FILE:-}

if [ -n "$recipient" ] && [ -n "$pass_file" ]; then
  echo "Set only one of NODRIVE_BACKUP_RECIPIENT and NODRIVE_BACKUP_PASSPHRASE_FILE" >&2; exit 1
fi
if { [ -n "$recipient" ] || [ -n "$pass_file" ]; } && [ "${output%.gpg}" = "$output" ]; then
  echo "Encrypted backup output must end in .gpg: $output" >&2; exit 1
fi
if [ -n "$pass_file" ] && [ ! -r "$pass_file" ]; then
  echo "Passphrase file is not readable: $pass_file" >&2; exit 1
fi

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
plain=$(mktemp "${TMPDIR:-/tmp}/nodrive-archive.XXXXXX.tar.gz")
trap 'rm -rf "$tmp"; rm -f "$plain"' EXIT HUP INT TERM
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

# The plain tar is built first and the result is written under a temporary name next to the final
# one, then renamed. A gpg failure therefore never leaves a truncated file that a later restore
# would treat as a valid backup.
tar -C "$tmp" -czf "$plain" .
staged="$output_abs.tmp.$$"
trap 'rm -rf "$tmp"; rm -f "$plain" "$staged"' EXIT HUP INT TERM
if [ -n "$recipient" ]; then
  gpg --batch --yes --trust-model always --encrypt --recipient "$recipient" \
    --output "$staged" "$plain"
elif [ -n "$pass_file" ]; then
  gpg --batch --yes --symmetric --cipher-algo AES256 \
    --passphrase-file "$pass_file" --output "$staged" "$plain"
else
  cp "$plain" "$staged"
fi
chmod 600 "$staged"
mv "$staged" "$output_abs"

if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$output_abs" >"$output_abs.sha256"
fi
if [ -z "$recipient" ] && [ -z "$pass_file" ]; then
  echo "Backup created without encryption: $output_abs" >&2
  echo "Deployment rules require an encrypted copy stored off this host." >&2
fi
echo "Backup created: $output_abs"
