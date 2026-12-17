#!/bin/sh
# Run test/e2e.sh on a Linux machine with no screen, such as a CI runner.
# Needs xvfb, xauth, openbox, dbus and at-spi2-core.
# Usage: test/headless.sh <webtree binary> <browser> <command that starts the browser>
set -eu
if [ -z "${WEBTREE_HEADLESS:-}" ]; then
    # Start again inside a fake screen and a fresh desktop session.
    # The screen comes first, so the services that the session starts can find it.
    WEBTREE_HEADLESS=1 exec xvfb-run -a dbus-run-session -- "$0" "$@"
fi
webtree=$1 browser=$2
shift 2
# A window manager, so that one window counts as the active one.
openbox &
# The first run turns on the accessibility switch. Chrome must start after that.
"$webtree" tab
"$@" "file://$PWD/test/one.html" &
# Wait for the page, for up to a minute. A cold browser on a small machine is slow.
tries=0
until "$webtree" tab | grep "webtree test one" >/dev/null; do
    tries=$((tries + 1))
    test "$tries" -lt 30 || break
    sleep 2
done
sh test/e2e.sh "$webtree" "$browser" && exit
# Show what was on the fake screen. WEBTREE_SHOT names the picture file. Needs scrot.
"$webtree" tab || true
test -z "${WEBTREE_SHOT:-}" || scrot "$WEBTREE_SHOT" || true
exit 1
