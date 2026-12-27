#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Run the same drags as on X11, with Maktab-Kit's headless Sway setup.
set -euo pipefail
unset DISPLAY WAYLAND_DISPLAY SWAYSOCK
export XDG_RUNTIME_DIR
XDG_RUNTIME_DIR=$(mktemp -d)
export HOME="$XDG_RUNTIME_DIR" GDK_BACKEND=wayland SLINT_BACKEND=winit-software
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
cat > "$XDG_RUNTIME_DIR/config" <<'EOF'
xwayland disable
output * mode 2560x1800 scale 2
default_border none
mouse_warping none
EOF

sway -c "$XDG_RUNTIME_DIR/config" &
pid=$!
trap 'kill "$pid" || true' EXIT
for _ in {1..100}; do
    displays=("$XDG_RUNTIME_DIR"/wayland-*)
    sockets=("$XDG_RUNTIME_DIR"/sway-ipc.*.sock)
    if [[ -S "${displays[0]}" && -S "${sockets[0]}" ]]; then
        export WAYLAND_DISPLAY="${displays[0]##*/}" SWAYSOCK="${sockets[0]}"
        /usr/bin/python3 .github/drag/drag.py "$@"
        exit 0
    fi
    sleep 0.1
done
echo "Sway did not start" >&2
exit 1
