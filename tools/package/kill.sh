#!/bin/sh
set -eu

directory=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd -P)
pid=${1-}
case "$pid" in
    ''|*[!0-9]*) echo 'Usage: ./kill.sh PID' >&2; exit 2 ;;
esac

is_fixtester() {
    [ "/proc/$pid/exe" -ef "$directory/fixtester" ]
}

if ! is_fixtester; then
    echo "PID $pid does not run this copy of FIXTester." >&2
    exit 1
fi
kill -TERM "$pid"
for delay in 1 2 3 4 5; do
    sleep 1
    is_fixtester || exit 0
done
echo "FIXTester PID $pid did not stop in five seconds. Forcing exit." >&2
kill -KILL "$pid"
