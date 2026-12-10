#!/bin/sh
set -eu

REPO="Lanlan13-14/Proxym-Easy"
PREFIX="${PREFIX:-/usr/local/bin}"
CONFIG_DIR="${CONFIG_DIR:-${NUVEX_CONFIG_DIR:-/etc/nuvex}}"
CONFIG="${CONFIG:-${NUVEX_CONFIG:-$CONFIG_DIR/config.yaml}}"
SERVICE="nuvex"
SYSTEMD_DIR="${SYSTEMD_DIR:-/etc/systemd/system}"
BIN="${NUVEX_BIN:-$PREFIX/nuvex}"

die() { printf 'error: %s\n' "$1" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
need_root() { [ "$(id -u)" -eq 0 ] || die "this operation needs root"; }

arch_name() {
    machine=$(uname -m)
    case "$machine" in
        x86_64|amd64) printf '%s\n' x86_64-unknown-linux-musl ;;
        aarch64|arm64) printf '%s\n' aarch64-unknown-linux-musl ;;
        *) die "unsupported architecture: $machine" ;;
    esac
}

url_encode() {
    URI_VALUE=$1 python3 -c 'import os, urllib.parse; print(urllib.parse.quote(os.environ["URI_VALUE"], safe="-_.!~*()\047"), end="")'
}

yaml_quote() {
    printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

valid_choice() {
    case "$1" in native|xorpub|random|x25519|mlkem768|0rtt|1rtt|tcp) return 0 ;; *) return 1 ;; esac
}

generate_material() {
    kind=$1; appearance=$2; ticket=$3; rtt=$4; server_padding=$5; client_padding=$6
    "$BIN" generate --auth "$kind" --appearance "$appearance" --ticket "$ticket" --rtt "$rtt" \
        --server-padding "$server_padding" --client-padding "$client_padding"
}

write_inbound() {
    tag=$1; listen=$2; port=$3; uuid=$4; decryption=$5; outbound=$6; encryption=$7; share_host=$8; remark=$9
    mkdir -p "$CONFIG_DIR"
    if [ ! -f "$CONFIG" ]; then cp "$CONFIG_DIR/config.example.yaml" "$CONFIG" 2>/dev/null || cp config.example.yaml "$CONFIG"; fi
    tag_q=$(yaml_quote "$tag"); listen_q=$(yaml_quote "$listen"); uuid_q=$(yaml_quote "$uuid")
    dec_q=$(yaml_quote "$decryption"); out_q=$(yaml_quote "$outbound")
    enc_q=$(yaml_quote "$encryption"); host_q=$(yaml_quote "$share_host"); remark_q=$(yaml_quote "$remark")
    CONFIG_PATH="$CONFIG" TAG="$tag_q" LISTEN="$listen_q" PORT="$port" UUID="$uuid_q" DECRYPTION="$dec_q" OUTBOUND="$out_q" ENCRYPTION="$enc_q" SHARE_HOST="$host_q" REMARK="$remark_q" \
    python3 - <<'PY'
import os
from pathlib import Path
path = Path(os.environ["CONFIG_PATH"])
text = path.read_text()
block = (
    "  - protocol: vless-enc\n"
    f"    tag: \"{os.environ['TAG']}\"\n"
    f"    listen: \"{os.environ['LISTEN']}\"\n"
    f"    port: {os.environ['PORT']}\n"
    f"    uuid: \"{os.environ['UUID']}\"\n"
    f"    decryption: \"{os.environ['DECRYPTION']}\"\n"
    f"    encryption: \"{os.environ['ENCRYPTION']}\"\n"
    f"    share_host: \"{os.environ['SHARE_HOST']}\"\n"
    f"    remark: \"{os.environ['REMARK']}\"\n"
    "    network: tcp\n"
    f"    outbound: \"{os.environ['OUTBOUND']}\"\n"
)
marker = "outbounds:"
if marker not in text:
    raise SystemExit("config.yaml has no outbounds section")
text = text.replace(marker, block + marker, 1)
path.write_text(text)
PY
}

print_generated_uri() {
    uuid=$1; host=$2; port=$3; encryption=$4; remark=$5
    encoded=$(url_encode "$encryption")
    name=$(url_encode "$remark")
    case "$host" in *:*) host="[$host]" ;; esac
    printf 'vless://%s@%s:%s?encryption=%s&security=none&type=tcp#%s\n' "$uuid" "$host" "$port" "$encoded" "$name"
}

cmd_generate() {
    [ -x "$BIN" ] || die "binary is not installed; run install or build first"
    listen=${LISTEN:-0.0.0.0}; port=${PORT:-443}; tag=${TAG:-vless-enc-$port}
    appearance=${APPEARANCE:-xorpub}; auth=${AUTH:-mlkem768}; rtt=${RTT:-0rtt}; ticket=${TICKET:-600s}
    server_padding=${SERVER_PADDING:-}; client_padding=${CLIENT_PADDING:-}; outbound=${OUTBOUND:-direct}
    host=${HOST:-server-address}; remark=${REMARK:-$port}
    valid_choice "$appearance" || die "appearance must be native, xorpub, or random"
    valid_choice "$auth" || die "auth must be x25519 or mlkem768"
    valid_choice "$rtt" || die "rtt must be 0rtt or 1rtt"
    material=$(generate_material "$auth" "$appearance" "$ticket" "$rtt" "$server_padding" "$client_padding")
    uuid=$(printf '%s\n' "$material" | awk -F= '/^uuid=/{print substr($0,6)}')
    decryption=$(printf '%s\n' "$material" | awk -F= '/^decryption=/{print substr($0,12)}')
    encryption=$(printf '%s\n' "$material" | awk -F= '/^encryption=/{print substr($0,12)}')
    [ -n "$uuid" ] && [ -n "$decryption" ] && [ -n "$encryption" ] || die "key generation returned incomplete material"
    write_inbound "$tag" "$listen" "$port" "$uuid" "$decryption" "$outbound" "$encryption" "$host" "$remark"
    printf 'server decryption: %s\nclient encryption: %s\n' "$decryption" "$encryption"
    print_generated_uri "$uuid" "$host" "$port" "$encryption" "$remark"
    printf 'written: %s\n' "$CONFIG"
}

cmd_install() {
    need_root
    target=$(arch_name)
    version=${VERSION:-latest}
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT HUP INT TERM
    archive="$stage/nuvex-$target.tar.gz"
    release_base=${RELEASE_BASE_URL:-"https://github.com/$REPO/releases/download"}
    url="$release_base/$version/nuvex-$target.tar.gz"
    if [ "$version" = latest ] && [ -z "${RELEASE_BASE_URL:-}" ]; then
        url=$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=20" | python3 -c 'import json,sys; releases=json.load(sys.stdin); target=sys.argv[1]
for release in releases:
    for asset in release.get("assets", []):
        if asset["name"]==f"nuvex-{target}.tar.gz": print(asset["browser_download_url"]); raise SystemExit
raise SystemExit(1)' "$target") || die "no nuvex release asset for $target"
    fi
    curl -fL --retry 3 -o "$archive" "$url"
    curl -fsSL "$url.sha256" -o "$archive.sha256"
    (cd "$stage" && sha256sum -c "$archive.sha256")
    tar -C "$stage" -xzf "$archive"
    mkdir -p "$PREFIX" "$CONFIG_DIR"
    install -m 755 "$stage/nuvex" "$BIN.new"
    mv -f "$BIN.new" "$BIN"
    install -m 755 "$stage/nuvex-easy" "$PREFIX/nuvex-easy.new"
    mv -f "$PREFIX/nuvex-easy.new" "$PREFIX/nuvex-easy"
    install -m 755 "$stage/deploy.sh" "$CONFIG_DIR/deploy.sh"
    install -m 755 "$stage/nuvex-easy" "$PREFIX/nuvex-easy"
    [ -f "$CONFIG" ] || install -m 600 "$stage/config.example.yaml" "$CONFIG"
    write_service
    systemctl daemon-reload
    printf 'installed %s\n' "$BIN"
}

write_service() {
    need_root
    mkdir -p "$SYSTEMD_DIR"
    cat > "$SYSTEMD_DIR/$SERVICE.service" <<EOF
[Unit]
Description=nuvex proxy
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$BIN --config $CONFIG
Restart=on-failure
RestartSec=2
LimitNOFILE=1048576
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF
}

cmd_build_install() {
    need_root
    cargo build --locked --release
    install -m 755 target/release/nuvex "$BIN"
    install -m 755 nuvex-easy "$PREFIX/nuvex-easy"
    mkdir -p "$CONFIG_DIR"
    [ -f "$CONFIG" ] || install -m 600 config.example.yaml "$CONFIG"
    install -m 755 deploy.sh "$CONFIG_DIR/deploy.sh"
    write_service
    systemctl daemon-reload
}

service_action() {
    need_root
    if [ "$1" = start ]; then systemctl enable --now "$SERVICE"; else systemctl "$1" "$SERVICE"; fi
}
cmd_status() { systemctl status "$SERVICE" --no-pager; }
cmd_logs() { journalctl -u "$SERVICE" -f; }
cmd_check() { "$BIN" --config "$CONFIG" --check; }

cmd_uri() {
    [ -f "$CONFIG" ] || die "config does not exist: $CONFIG"
    "$BIN" uri --config "$CONFIG"
}

cmd_tui() {
    if [ -x "$BIN" ]; then exec "$BIN" tui --config "$CONFIG"; fi
    if [ -x "$PREFIX/nuvex-easy" ]; then exec "$PREFIX/nuvex-easy" tui; fi
    die "Nuvex binary is not installed; run install or build-install first"
}

cmd_update() {
    need_root
    cmd_install
    systemctl restart "$SERVICE"
}

cmd_uninstall() {
    need_root
    systemctl disable --now "$SERVICE" >/dev/null 2>&1 || true
    rm -f "$SYSTEMD_DIR/$SERVICE.service" "$BIN" "$PREFIX/nuvex-easy"
    systemctl daemon-reload
    printf 'binary and service removed; config retained at %s\n' "$CONFIG"
}

interactive() {
    printf '%s\n' 'Nuvex Easy manager' '[1] Open TUI / 打开管理界面 / 開啟管理介面' '[2] Install Release' '[3] Install local build' '[4] Generate ENC inbound and URI' '[5] Start' '[6] Stop' '[7] Restart' '[8] Status' '[9] Logs' '[10] Check config' '[11] Update' '[12] Uninstall' '[0] Exit'
    printf 'choice: '
    read -r choice || exit 0
    case "$choice" in
        1) cmd_tui ;; 2) cmd_install ;; 3) cmd_build_install ;; 4) interactive_generate ;; 5) service_action start ;;
        6) service_action stop ;; 7) service_action restart ;; 8) cmd_status ;; 9) cmd_logs ;;
        10) cmd_check ;; 11) cmd_update ;; 12) cmd_uninstall ;; 0) exit 0 ;; *) die "invalid choice" ;;
    esac
}

interactive_generate() {
    printf 'listen [0.0.0.0]: '; read -r listen; LISTEN=${listen:-0.0.0.0}
    printf 'port [443]: '; read -r port; PORT=${port:-443}
    printf 'appearance native/xorpub/random [xorpub]: '; read -r appearance; APPEARANCE=${appearance:-xorpub}
    printf 'auth x25519/mlkem768 [mlkem768]: '; read -r auth; AUTH=${auth:-mlkem768}
    printf 'rtt 0rtt/1rtt [0rtt]: '; read -r rtt; RTT=${rtt:-0rtt}
    printf 'ticket [600s]: '; read -r ticket; TICKET=${ticket:-600s}
    printf 'server padding (empty for core default): '; read -r SERVER_PADDING || true
    printf 'client padding (empty for core default): '; read -r CLIENT_PADDING || true
    printf 'share host: '; read -r host; HOST=${host:-server-address}
    printf 'remark [%s]: ' "$PORT"; read -r remark; REMARK=${remark:-$PORT}
    cmd_generate
}

usage() {
    cat <<'EOF'
usage: deploy.sh <command>

install | build-install | generate | start | stop | restart | status | logs | uri | check | update | uninstall | tui

update: download the latest matching Nuvex Release, verify sha256, atomically replace the binary, and restart the service.
uninstall: stop and disable the service, remove the service and both commands, and keep /etc/nuvex/config.yaml.

generate options, as variables or flags:
  --listen --port --tag --appearance native|xorpub|random --auth x25519|mlkem768
  --rtt 0rtt|1rtt --ticket 600s --server-padding VALUE --client-padding VALUE
  --outbound TAG --host ADDRESS --remark TEXT
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        generate) break ;;
        --listen) LISTEN=$2; shift 2 ;; --port) PORT=$2; shift 2 ;; --tag) TAG=$2; shift 2 ;;
        --appearance) APPEARANCE=$2; shift 2 ;; --auth) AUTH=$2; shift 2 ;; --rtt) RTT=$2; shift 2 ;;
        --ticket) TICKET=$2; shift 2 ;; --server-padding) SERVER_PADDING=$2; shift 2 ;;
        --client-padding) CLIENT_PADDING=$2; shift 2 ;; --outbound) OUTBOUND=$2; shift 2 ;;
        --host) HOST=$2; shift 2 ;; --remark) REMARK=$2; shift 2 ;; --config) CONFIG=$2; shift 2 ;;
        --version) VERSION=$2; shift 2 ;; -h|--help) usage; exit 0 ;; --) shift; break ;;
        *) break ;;
    esac
done

command=${1:-interactive}
shift || true
if [ "$command" = install ] && [ ! -t 0 ]; then
    cmd_install
    printf '%s\n' 'Nuvex installed. Run: nuvex-easy'
    exit 0
fi
if [ "$command" = generate ]; then
    while [ $# -gt 0 ]; do
        case "$1" in
            --listen) LISTEN=$2; shift 2 ;; --port) PORT=$2; shift 2 ;; --tag) TAG=$2; shift 2 ;;
            --appearance) APPEARANCE=$2; shift 2 ;; --auth) AUTH=$2; shift 2 ;; --rtt) RTT=$2; shift 2 ;;
            --ticket) TICKET=$2; shift 2 ;; --server-padding) SERVER_PADDING=$2; shift 2 ;;
            --client-padding) CLIENT_PADDING=$2; shift 2 ;; --outbound) OUTBOUND=$2; shift 2 ;;
            --host) HOST=$2; shift 2 ;; --remark) REMARK=$2; shift 2 ;; --config) CONFIG=$2; shift 2 ;;
            *) die "unknown generate option: $1" ;;
        esac
    done
fi
case "$command" in
    install) cmd_install ;; build-install) cmd_build_install ;; generate) cmd_generate ;;
    start|stop|restart) service_action "$command" ;; status) cmd_status ;; logs) cmd_logs ;;
    check) cmd_check ;; update) cmd_update ;; uninstall) cmd_uninstall ;; uri) cmd_uri ;; tui) cmd_tui ;;
    interactive) interactive ;; *) usage; exit 2 ;;
esac
