#!/bin/sh
# Launcher used by the desktop autostart entry.
#
# Exists so the autostarted display application's output goes somewhere
# readable. Autostart discards stdout and stderr by default, which meant a
# failure at boot — most importantly the server failing to bind before wifi had
# associated — left no trace at all and looked exactly like a working frame that
# no control application could see.
#
# The log is truncated on each start so it cannot grow without bound; it always
# describes the current run.

set -eu

LOG_DIR="$HOME/.local/share/reflection"
BINARY="$HOME/dev/reflection/target/release/display"

mkdir -p "$LOG_DIR"

exec "$BINARY" > "$LOG_DIR/display.log" 2>&1
