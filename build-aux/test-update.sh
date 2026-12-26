#!/usr/bin/env bash
# Tests that the background service makes way for a newer version after a
# Flatpak update, with no window open.
#
# It builds Piopio twice from this tree into a local repository (the two
# builds are different commits), installs the first into your user
# installation, and, once you've started the service, updates to the
# second and watches the service restart as it.
#
#   build-aux/test-update.sh            build, install the first, then update
#   build-aux/test-update.sh --cleanup  remove the test install and remote
#
# Your user installation's Piopio is replaced for the test (a system-wide
# install is left alone). Accounts and chats are kept: they're in your
# data folder, not the app.
set -euo pipefail

APP=net.dunevent.Piopio
REMOTE=piopio-update-test
WORK=${PIOPIO_UPDATE_TEST_DIR:-$HOME/.cache/piopio-update-test}
REPO=$WORK/repo
MANIFEST=build-aux/net.dunevent.Piopio.Devel.yml

cd "$(dirname "$0")/.."

if [ "${1:-}" = --cleanup ]; then
    flatpak --user uninstall -y "$APP" || true
    flatpak --user remote-delete "$REMOTE" || true
    rm -rf "$WORK"
    echo "Removed the test install. Reinstall Piopio from AJHub if you use it."
    exit 0
fi

origin=$(flatpak --user info --show-origin "$APP" 2>/dev/null || true)
if [ -n "$origin" ] && [ "$origin" != "$REMOTE" ]; then
    echo "Piopio is installed for your user from '$origin'."
    echo "This test replaces it; run 'flatpak --user uninstall $APP' first if that's fine."
    exit 1
fi

mkdir -p "$WORK"
build() {
    flatpak-builder --user --force-clean --repo="$REPO" \
        --state-dir="$WORK/state" "$WORK/build" "$MANIFEST"
}
service_pid() { pgrep -f -n "piopio-daemon" || true; }

echo "== Building the first version"
build
flatpak --user remote-add --if-not-exists --no-gpg-verify "$REMOTE" "$REPO"
flatpak --user install -y --reinstall "$REMOTE" "$APP"

cat <<'EOF'

== Start the service, then close the window
1. Open Piopio, turn on Run in Background in Preferences, and close the window.
   (Optionally have a second device send you messages during the update.)
2. Press Enter here.
EOF
read -r

before=$(service_pid)
if [ -z "$before" ]; then
    echo "No Piopio service is running: start it as above first."
    exit 1
fi
echo "The service is running as PID $before."

echo "== Building and installing the second version"
build
flatpak --user update -y "$APP"
echo "Updated at $(date +%T). Waiting for the service to restart as the new version..."

for _ in $(seq 1 120); do
    now=$(service_pid)
    if [ -n "$now" ] && [ "$now" != "$before" ]; then
        echo "PASS: the service restarted by itself (PID $before -> $now)."
        if pgrep -x piopio >/dev/null; then
            echo "FAIL: a window opened."
        else
            echo "PASS: no window opened."
        fi
        cat <<'EOF'

Now check by hand:
- No notification appeared again for messages you'd already been notified of.
- Messages sent to you during the update arrived, and ones you sent arrived once.
- Open Piopio: it shows everything as before, and Preferences are unchanged.

Second pass, from 0.2.2: install 0.2.2 from AJHub, start its service as
above, then install this build (flatpak --user install ...) and open the
window. The window replaces the old service (after any call ends).

When done: build-aux/test-update.sh --cleanup
EOF
        exit 0
    fi
    sleep 1
done
echo "FAIL: the service didn't restart within two minutes."
echo "Its log: journalctl --user --since '-5min' | grep -i piopio"
exit 1
