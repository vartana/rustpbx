#!/usr/bin/env bash
set -euo pipefail
umask 077

# Keep telephony running if the setup helper encounters an unexpected config.
if ! python3 /usr/local/lib/pilot-voicemail/configure.py; then
    echo 'Pilot Voicemail configuration could not be applied. Starting RustPBX with its existing configuration.' >&2
fi

exec /usr/local/bin/start-rustpbx-cipher "$@"
