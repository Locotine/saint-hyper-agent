#!/usr/bin/env bash
# Runs the live tests of Computer on Linux, each in a desktop session of its own: a virtual
# screen with its own message bus, runtime folder and home. Nothing on the real desktop is read
# or touched. Needs kwin_wayland, xdg-desktop-portal-kde, pipewire, wireplumber, Xvfb,
# dbus-run-session, at-spi2-core, python3-gi, python3-pyqt6 and Google Chrome.
#
# Usage: test-linux-access.sh [access|input|input-x11|browser|chrome]...
set -euo pipefail
cd "$(dirname "$0")/.."

test_binary=$(cargo test --lib --no-run --message-format=json 2>/dev/null |
  sed -n 's/.*"executable":"\([^"]*saint_desktop_lib[^"]*\)".*/\1/p' | tail -1)
[ -x "$test_binary" ] || { echo "The test program was not built; run cargo test --lib --no-run." >&2; exit 1; }

sessions=$(mktemp -d /tmp/saint-access.XXXXXX)
[ -n "${KEEP:-}" ] || trap 'rm -rf "$sessions"' EXIT

run_session() {
  local name=$1 test=$2 display=$3
  local session="$sessions/$name"
  mkdir "$session"
  mkdir -m 700 "$session/run" "$session/home"
  # The portal keeps pictures of the screen here.
  mkdir "$session/home/Pictures"

  # The compositor ends with its session program but does not pass on how that ended. The portal
  # would ask a person before it hands out the pointer; its own store of answers says yes here.
  cat > "$session/run-test" <<EOF
#!/usr/bin/env bash
export QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1
dbus-update-activation-environment DISPLAY WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE \
  XDG_RUNTIME_DIR XAUTHORITY QT_LINUX_ACCESSIBILITY_ALWAYS_ON 2>/dev/null
if [ "$display" = wayland ]; then
  for grant in kde-authorized:remote-desktop kde-authorized:screencast screenshot:screenshot; do
    for app in "Saint Hyper Agent" ""; do
      gdbus call --session --dest org.freedesktop.impl.portal.PermissionStore \
        --object-path /org/freedesktop/impl/portal/PermissionStore \
        --method org.freedesktop.impl.portal.PermissionStore.SetPermission \
        "\${grant%:*}" true "\${grant#*:}" "\$app" "['yes']" >/dev/null
    done
  done
fi
"$test_binary" "$test" --ignored --nocapture > "$session/output" 2>&1
echo \$? > "$session/status"
EOF
  cat > "$session/start" <<EOF
#!/usr/bin/env bash
if [ "$display" = x11 ]; then
  exec xvfb-run -a -s "-screen 0 1280x800x24" "$session/run-test"
fi
pipewire >/dev/null 2>&1 &
sleep 0.5
wireplumber >/dev/null 2>&1 &
sleep 0.5
kwin_wayland --virtual --width 1280 --height 800 --no-lockscreen \
  --exit-with-session "$session/run-test"
kill %1 %2
EOF
  chmod +x "$session/run-test" "$session/start"

  env -i PATH="$PATH" HOME="$session/home" XDG_RUNTIME_DIR="$session/run" LANG=C.UTF-8 \
    XDG_SESSION_TYPE="$display" XDG_CURRENT_DESKTOP=KDE KWIN_COMPOSE=O2 \
    LIBGL_ALWAYS_SOFTWARE=1 KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 \
    KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1 \
    timeout 120 dbus-run-session -- "$session/start" > "$session/log" 2>&1 || true
}

[ $# -gt 0 ] || set -- access input input-x11 browser chrome
for name in "$@"; do
  case $name in
    access) run_session access live_accessibility wayland & ;;
    input) run_session input live_real_input wayland & ;;
    input-x11) run_session input-x11 live_real_input x11 & ;;
    browser) run_session browser live_driver_opens wayland & ;;
    chrome) run_session chrome live_chrome_opened wayland & ;;
    *) echo "Unknown session $name." >&2; exit 2 ;;
  esac
done
wait

failed=0
for name in "$@"; do
  status=$(cat "$sessions/$name/status" 2>/dev/null || echo "none")
  echo "== $name: exit $status"
  cat "$sessions/$name/output" 2>/dev/null || tail -20 "$sessions/$name/log"
  [ "$status" = 0 ] || failed=1
done
exit "$failed"
