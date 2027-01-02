#!/bin/sh
# Starts a Wayland desktop on the display of the machine (/dev/dri).
# Runs in the guest as /usr/local/bin/weston-desktop.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" HOME="${HOME:-/root}"
mkdir -p -m 700 "$XDG_RUNTIME_DIR"
# seatd opens the devices. There are no virtual terminals to switch between.
if [ ! -S /run/seatd.sock ]; then
  SEATD_VTBOUND=0 setsid seatd -l error </dev/null >/var/log/seatd.log 2>&1 &
  while [ ! -S /run/seatd.sock ]; do
    kill -0 $! 2>/dev/null || { cat /var/log/seatd.log >&2; exit 1; }
    sleep 0.02
  done
fi
cd
exec weston --backend=drm --renderer=pixman "$@"
