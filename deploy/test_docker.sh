#!/usr/bin/env bash
# Validate Docker sharing semantics in containers with no uplink or published ports.
set -euo pipefail

image=${1:?Supply the digest-pinned synthetic Alpine fixture image}
[[ $image =~ @sha256:[0-9a-f]{64}$ ]]
platform=$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')
[[ $platform == linux/* ]]
docker pull --platform "$platform" "$image"
keeper=
cleanup() {
    if [[ -n "$keeper" ]]; then
        docker rm -f "$keeper" >/dev/null
    fi
}
trap cleanup EXIT

keeper=$(docker run -d --pull=never --platform="$platform" --network=none --dns=9.9.9.9 \
    --user=10001:10001 --cap-drop=ALL --security-opt=no-new-privileges --read-only \
    --entrypoint=/bin/sh "$image" -c 'while :; do sleep 3600 & wait $!; done')
network=$(docker exec "$keeper" readlink /proc/1/ns/net)
pidns=$(docker exec "$keeper" readlink /proc/1/ns/pid)

docker run --rm --pull=never --platform="$platform" --network="container:$keeper" \
    --user=10001:10001 --cap-drop=ALL --security-opt=no-new-privileges \
    --read-only --init=false --ipc=private --shm-size=128m --pids-limit=256 \
    --tmpfs=/run/callperch-profiles:rw,nosuid,nodev,noexec,size=256m,mode=0700,uid=10001,gid=10001 \
    --entrypoint=/bin/sh "$image" -ec '
        test "$$" = 1
        test "$(id -u)" = 10001
        test "$(readlink /proc/1/ns/net)" = "$1"
        test "$(readlink /proc/1/ns/pid)" != "$2"
        grep -Eq "^CapBnd:[[:space:]]+0+$" /proc/1/status
        grep -Eq "^NoNewPrivs:[[:space:]]+1$" /proc/1/status
        grep -Fxq "nameserver 9.9.9.9" /etc/resolv.conf
        test -z "$(ip route)"
        touch /run/callperch-profiles/fixture
        test "$(df -m /dev/shm | tail -1 | awk "{print \$2}")" = 128
        echo "verified offline Docker namespace sharing, distinct non-root PID 1 and profile mounts"
    ' fixture "$network" "$pidns"
