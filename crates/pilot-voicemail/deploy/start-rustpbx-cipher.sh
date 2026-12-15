#!/usr/bin/env bash
set -euo pipefail
umask 077

# Both volumes must be mounted before boot. Never generate a replacement key
# for an installation whose configuration already enables the cipher.
for volume in /data /cipher-key; do
    if ! awk -v mount="$volume" '$5 == mount { found = 1 } END { exit !found }' /proc/self/mountinfo; then
        echo "Required RustPBX volume is not mounted: $volume" >&2
        exit 1
    fi
done

config=/data/config.toml
if [[ ! -s $config ]]; then
    echo 'Existing RustPBX configuration is required at /data/config.toml' >&2
    exit 1
fi

tls_dir=/cipher-key/sip-tls
if [[ ! -d $tls_dir ]]; then
    sip_name=${RUSTPBX_TLS_SERVER_NAME:-localhost}
    if [[ ! $sip_name =~ ^[A-Za-z0-9][A-Za-z0-9.-]*$ || ${#sip_name} -gt 253 ]]; then
        echo 'RUSTPBX_TLS_SERVER_NAME must be a DNS hostname' >&2
        exit 1
    fi
    tls_staged=$(mktemp -d /cipher-key/.sip-tls.XXXXXX)
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -days 365 -subj "/CN=$sip_name" \
        -addext "subjectAltName=DNS:$sip_name" \
        -addext 'extendedKeyUsage=serverAuth' \
        -keyout "$tls_staged/key.pem" -out "$tls_staged/cert.pem"
    mv "$tls_staged" "$tls_dir"
fi

# This listener is internal to Docker. CapRover does not publish its TCP port.
if ! grep -Fxq 'ssl_certificate = "/cipher-key/sip-tls/cert.pem"' "$config"; then
    staged=$(mktemp /data/.config.toml.XXXXXX)
    awk '
        /^\[proxy\][[:space:]]*$/ {
            print
            print "tls_port = 15061"
            print "ssl_certificate = \"/cipher-key/sip-tls/cert.pem\""
            print "ssl_private_key = \"/cipher-key/sip-tls/key.pem\""
            print "tls_ca_certificates = \"/etc/ssl/certs/ca-certificates.crt\""
            found = 1
            next
        }
        { print }
        END { exit !found }
    ' "$config" > "$staged"
    mv "$staged" "$config"
fi

# RustPBX 0.5 starts by reading route files, even when the console managed
# the rules. Put its generated route file on the existing data volume.
if ! grep -Fxq 'routes_files = ["/data/routes/routes.generated.toml"]' "$config"; then
    staged=$(mktemp /data/.config.toml.XXXXXX)
    awk '
        /^\[proxy\][[:space:]]*$/ {
            print
            print "routes_files = [\"/data/routes/routes.generated.toml\"]"
            found = 1
            next
        }
        { print }
        END { exit !found }
    ' "$config" > "$staged"
    mv "$staged" "$config"
fi

# Classify the carrier source before the extension authentication module runs.
if grep -Fxq 'modules = ["auth", "registrar", "call"]' "$config"; then
    staged=$(mktemp /data/.config.toml.XXXXXX)
    sed 's/^modules = \["auth", "registrar", "call"\]$/modules = ["acl", "auth", "registrar", "call"]/' \
        "$config" > "$staged"
    mv "$staged" "$config"
fi

init=()
if ! grep -q '^\[cipher\.http\]' "$config"; then
    init=(--init-key)
elif ! grep -Fxq 'endpoint = "http://127.0.0.1:18765/cipher"' "$config"; then
    echo 'Existing RustPBX cipher endpoint differs from this deployment' >&2
    exit 1
fi

/usr/local/bin/rustpbx-cipher "${init[@]}" &
cipher_pid=$!
trap 'kill -TERM "$cipher_pid" 2>/dev/null || true' EXIT
/usr/local/bin/rustpbx-cipher --check

if ((${#init[@]})); then
    staged=$(mktemp /data/.config.toml.XXXXXX)
    cat "$config" > "$staged"
    printf '\n[cipher.http]\nendpoint = "http://127.0.0.1:18765/cipher"\ntimeout_ms = 2000\n' >> "$staged"
    mv "$staged" "$config"
fi

/app/rustpbx --conf "$config" "$@" &
pbx_pid=$!
trap 'kill -TERM "$pbx_pid" 2>/dev/null || true' TERM INT

set +e
wait -n "$cipher_pid" "$pbx_pid"
result=$?
kill -TERM "$pbx_pid" 2>/dev/null
wait "$pbx_pid"
exit "$result"
