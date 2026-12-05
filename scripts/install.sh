#!/bin/sh
# NoDrive installer: Linux (systemd) dan macOS (launchd).
# Jalankan dari root repo (./scripts/install.sh) atau biarkan script meng-clone repo.
set -eu

VERSION=""
PORT=1325
DIR=""
PASSWORD=""
NO_SERVICE=0
UNINSTALL=0
PURGE=0
REPO="${NODRIVE_REPO:-https://git.miraya.my.id/kmzway000/nodrive.git}"
REF="${NODRIVE_REF:-master}"

usage() {
	cat <<'EOF'
Pemakaian: install.sh [opsi]

  --port N          Port server (default 1325, bind 127.0.0.1)
  --dir PATH        Direktori instalasi (default /opt/nodrive di Linux,
                    ~/.local/opt/nodrive di macOS)
  --password VALUE  Password login. Default: dibuat acak
  --password-file F Ambil password dari file
  --no-service      Jangan pasang service/launchd agent
  --uninstall       Hentikan dan hapus service, binary, dan web
  --purge           Dengan --uninstall: hapus juga data dan state
  -h, --help        Bantuan ini

Env:
  NODRIVE_REPO       URL git (default https://git.miraya.my.id/kmzway000/nodrive.git)
  NODRIVE_REF        Branch/tag (default master)
  NODRIVE_SRC        Pakai checkout lokal ini, jangan clone
  NODRIVE_BINARY_URL URL binary prebuilt bila Rust tidak tersedia
EOF
}

log() { printf '\033[1m==>\033[0m %s\n' "$*"; }
die() { printf 'gagal: %s\n' "$*" >&2; exit 1; }
need_root() { [ "$(id -u)" -eq 0 ] || die "jalankan dengan sudo: sudo $0 $*"; }

while [ $# -gt 0 ]; do
	case "$1" in
	--port) PORT=$2; shift 2 ;;
	--dir) DIR=$2; shift 2 ;;
	--password) PASSWORD=$2; shift 2 ;;
	--password-file) PASSWORD=$(cat "$2"); shift 2 ;;
	--no-service) NO_SERVICE=1; shift ;;
	--uninstall) UNINSTALL=1; shift ;;
	--purge) PURGE=1; shift ;;
	-h | --help) usage; exit 0 ;;
	*) usage >&2; die "opsi tidak dikenal: $1" ;;
	esac
done

OS=$(uname -s)
ARCH=$(uname -m)
case "$ARCH" in
x86_64 | amd64) ARCH=amd64 ;;
aarch64 | arm64) ARCH=arm64 ;;
esac

if [ "$OS" = "Linux" ]; then
	DIR=${DIR:-/opt/nodrive}
	DATA_DIR=/var/lib/nodrive/data
	STATE_DIR=/var/lib/nodrive/state
	ENV_FILE=/etc/nodrive/nodrive.env
	UNIT=/etc/systemd/system/nodrive.service
elif [ "$OS" = "Darwin" ]; then
	DIR=${DIR:-$HOME/.local/opt/nodrive}
	DATA_DIR=$HOME/.local/share/nodrive/data
	STATE_DIR=$HOME/.local/share/nodrive/state
	ENV_FILE=$DIR/nodrive.env
	UNIT=$HOME/Library/LaunchAgents/com.nodrive.server.plist
else
	die "OS $OS belum didukung oleh script ini; di Windows pakai scripts/install.ps1"
fi

# ---------- uninstall ----------
if [ "$UNINSTALL" -eq 1 ]; then
	if [ "$OS" = "Linux" ]; then
		need_root "$@"
		systemctl stop nodrive 2>/dev/null || true
		systemctl disable nodrive 2>/dev/null || true
		rm -f "$UNIT"
		systemctl daemon-reload
		[ "$PURGE" -eq 1 ] && rm -rf /var/lib/nodrive
		rm -rf "$DIR"
	else
		launchctl unload -w "$UNIT" 2>/dev/null || true
		rm -f "$UNIT"
		[ "$PURGE" -eq 1 ] && rm -rf "$HOME/.local/share/nodrive"
		rm -rf "$DIR"
	fi
	log "NoDrive dihapus"
	exit 0
fi

# ---------- sumber ----------
SRC=""
if [ -n "${NODRIVE_SRC:-}" ]; then
	SRC=$NODRIVE_SRC
elif [ -f ./server-rs/Cargo.toml ] && [ -d ./web ]; then
	SRC=$PWD
elif command -v git >/dev/null 2>&1; then
	tmp=$(mktemp -d)
	log "meng-clone $REPO ($REF)"
	git clone --depth 1 --branch "$REF" "$REPO" "$tmp/nodrive" || die "clone gagal; set NODRIVE_SRC ke checkout lokal"
	SRC=$tmp/nodrive
fi
if [ -n "$SRC" ] && [ ! -f "$SRC/server-rs/Cargo.toml" ]; then
	die "$SRC bukan checkout NoDrive (server-rs/Cargo.toml tidak ada)"
fi
# The version the binary reports is embedded from VERSION at build time.
if [ -n "$SRC" ] && [ -f "$SRC/VERSION" ]; then
	VERSION=$(tr -d ' \t\r\n' < "$SRC/VERSION")
fi

# ---------- siapkan direktori ----------
if [ "$OS" = "Linux" ]; then
	need_root "$@"
	id nodrive >/dev/null 2>&1 || useradd --system --home /var/lib/nodrive --shell /usr/sbin/nologin nodrive
	install -d -o nodrive -g nodrive -m 0700 "$DATA_DIR" "$STATE_DIR"
	install -d -m 0755 "$DIR" "$DIR/web"
else
	install -d "$DIR" "$DIR/web" "$DATA_DIR" "$STATE_DIR" "$HOME/Library/LaunchAgents"
fi

# ---------- binary ----------
if [ -n "$SRC" ] && command -v cargo >/dev/null 2>&1; then
	log "build server dari source"
	(cd "$SRC/server-rs" && cargo build --release --locked)
	install -m 0755 "$SRC/server-rs/target/release/nodrive-server" "$DIR/nodrive-server"
elif [ -n "${NODRIVE_BINARY_URL:-}" ]; then
	log "unduh binary prebuilt"
	curl -fsSL "$NODRIVE_BINARY_URL" -o "$DIR/nodrive-server" || die "unduh binary gagal"
elif [ -n "$SRC" ]; then
	die "Rust tidak ditemukan. Install Rust (https://rustup.rs/) atau set NODRIVE_BINARY_URL"
else
	die "tidak ada source dan tidak ada binary"
fi
chmod 0755 "$DIR/nodrive-server"
[ -n "$SRC" ] && cp -a "$SRC/web/." "$DIR/web/"
[ -f "$DIR/web/index.html" ] || die "$DIR/web/index.html tidak ada; butuh checkout repo (NODRIVE_SRC) untuk aset web"

# ---------- password ----------
if [ ! -s "$ENV_FILE" ]; then
	if [ -z "$PASSWORD" ]; then
		PASSWORD=$(openssl rand -base64 24 2>/dev/null || head -c 32 /dev/urandom | base64)
	fi
	install -d -m 0750 "$(dirname "$ENV_FILE")"
	umask 077
	printf 'NODRIVE_PASSWORD=%s\n' "$PASSWORD" >"$ENV_FILE"
	[ "$OS" = "Linux" ] && chown root:nodrive "$ENV_FILE"
	chmod 0600 "$ENV_FILE"
	log "password disimpan di $ENV_FILE (mode 0600, jangan di-commit)"
fi

# ---------- service ----------
if [ "$NO_SERVICE" -eq 0 ]; then
	if [ "$OS" = "Linux" ]; then
		cat >"$UNIT" <<EOF
[Unit]
Description=NoDrive personal file server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=nodrive
Group=nodrive
StateDirectory=nodrive
StateDirectoryMode=0700
Environment=LISTEN_ADDR=127.0.0.1:$PORT
Environment=DATA_DIR=$DATA_DIR
Environment=STATE_DIR=$STATE_DIR
Environment=WEB_DIR=$DIR/web
EnvironmentFile=$ENV_FILE
ExecStart=$DIR/nodrive-server
Restart=on-failure
RestartSec=5s
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=true
ProtectSystem=strict
ReadWritePaths=/var/lib/nodrive

[Install]
WantedBy=multi-user.target
EOF
		systemctl daemon-reload
		systemctl enable --now nodrive
	else
		cat >"$UNIT" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.nodrive.server</string>
  <key>ProgramArguments</key><array><string>$DIR/nodrive-server</string></array>
  <key>WorkingDirectory</key><string>$DIR</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>EnvironmentVariables</key><dict>
    <key>LISTEN_ADDR</key><string>127.0.0.1:$PORT</string>
    <key>DATA_DIR</key><string>$DATA_DIR</string>
    <key>STATE_DIR</key><string>$STATE_DIR</string>
    <key>WEB_DIR</key><string>$DIR/web</string>
    <key>NODRIVE_PASSWORD</key><string>$PASSWORD</string>
  </dict>
  <key>StandardOutPath</key><string>$DIR/nodrive.log</string>
  <key>StandardErrorPath</key><string>$DIR/nodrive.log</string>
</dict></plist>
EOF
		launchctl unload -w "$UNIT" 2>/dev/null || true
		launchctl load -w "$UNIT"
	fi
else
	log "service dilewati; jalankan manual:"
	printf '  LISTEN_ADDR=127.0.0.1:%s DATA_DIR=%s STATE_DIR=%s WEB_DIR=%s/web %s/nodrive-server\n' \
		"$PORT" "$DATA_DIR" "$STATE_DIR" "$DIR" "$DIR"
fi

# ---------- verifikasi ----------
i=0
while [ $i -lt 20 ]; do
	if curl -fsS "http://127.0.0.1:$PORT/api/config" >/dev/null 2>&1; then
		log "OK: http://127.0.0.1:$PORT (listening)"
		break
	fi
	i=$((i + 1))
	sleep 1
done
[ $i -lt 20 ] || printf 'peringatan: /api/config belum merespons di port %s; cek log: %s\n' "$PORT" \
	"$( [ "$OS" = Linux ] && echo 'journalctl -u nodrive -n 50' || echo "cat $DIR/nodrive.log" )"

cat <<EOF

NoDrive ${VERSION:-unknown} terpasang.

  Direktori : $DIR
  Data      : $DATA_DIR
  State     : $STATE_DIR
  Env/pass  : $ENV_FILE
  Lokal     : http://127.0.0.1:$PORT

Password tersimpan di file env di atas (mode 0600). Untuk melihatnya:
  $( [ "$OS" = Linux ] && echo "sudo cat $ENV_FILE" || echo "cat $ENV_FILE" )

Langkah berikut:
  1. Pasang HTTPS reverse proxy (deploy/nginx.conf.example) sebelum dibuka ke internet.
  2. Jalankan backup berkala: deploy/backup.sh (lihat setup.md).
  3. Desktop client: unduh installer dari halaman Releases, isi URL server + password.
EOF
