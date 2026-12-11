#!/bin/sh
# Retrieve the exact package bytes selected by the signed Ubuntu snapshot.
# When the public Ubuntu pool has those same bytes, use it for the download.
set -eu

requests=$(apt-get --print-uris --yes "$@")
printf '%s\n' "$requests" | while read -r quoted_uri archive _; do
    case "$quoted_uri" in
        \'https://snapshot.ubuntu.com/ubuntu/*/pool/*\') ;;
        *) continue ;;
    esac
    case "$archive" in
        ''|*[!a-zA-Z0-9._+%~:-]*) exit 1 ;;
    esac
    uri=${quoted_uri#\'}
    uri=${uri%\'}
    pool_path=pool/${uri#*/pool/}
    # APT escapes "+" and "~" in request URIs and leaves them literal in Filename.
    snapshot_filename=$(printf '%s\n' "$pool_path" | sed 's/%2[bB]/+/g; s/%7[eE]/~/g')
    package=${archive%%_*}
    hash=$(apt-cache show "$package" | awk -v path="$snapshot_filename" '
        BEGIN { RS=""; FS="\n" }
        {
            file = ""; checksum = ""
            for (i=1; i<=NF; i++) {
                if ($i ~ /^Filename: /) file = substr($i, 11)
                if ($i ~ /^SHA256: /) checksum = substr($i, 9)
            }
            if (file == path && checksum != "") print checksum
        }
    ' | sort -u)
    case "$hash" in
        ''|*[!a-f0-9]*) continue ;;
    esac
    if [ "${#hash}" -ne 64 ]; then continue; fi

    target=/var/cache/apt/archives/$archive
    if test -f "$target"; then continue; fi
    partial="/var/cache/apt/archives/partial/$archive.callperch-partial"
    if /usr/lib/apt/apt-helper -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
           -o Acquire::https::Timeout=15 -o Acquire::Retries=0 \
           download-file "https://archive.ubuntu.com/ubuntu/$pool_path" "$partial" "SHA256:$hash" &&
       printf '%s  %s\n' "$hash" "$partial" | sha256sum --check --strict; then
        mv "$partial" "$target"
    elif test -f "$partial"; then
        unlink "$partial"
    fi
done
