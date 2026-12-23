#!/bin/sh
# Compares etmpfiles with systemd-tmpfiles: tests/compare.sh OLD [CASES]
# Each copy of the test runs as root with everything but its own folder read-only.
old=$(realpath "${1:?which program to compare with}")
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
for seed in 1 2 3 4; do
  sudo mkdir "$work/$seed"
  sudo env SHOW="${SHOW:-3}" CODES="$CODES" OPS="$OPS" KEEP="$KEEP" ABS="${ABS:-0}" timeout 100 bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /mnt --bind "$work/$seed" /mnt --unshare-net --unshare-pid --die-with-parent --cap-add ALL \
    python3 -I "$here/tests/compare.py" "$old" "$here/target/release/etmpfiles" /mnt "$((seed + ${SEED:-0}))" "${2:-300}" > "$work/$seed.log" 2>&1 &
done
wait
cat "$work"/*.log
sudo rm -rf --one-file-system "$work"
