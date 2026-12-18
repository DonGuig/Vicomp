#!/bin/bash
# Builds the Windows installer from a Mac, inside a Parallels VM: NSIS packaging
# only works on Windows. The installer comes back to
# target/x86_64-pc-windows-msvc/release/.
#
# The VM needs Rust, cargo-packager, and Parallels' shared home folder (Z:).
# Set VICOMP_WINDOWS_VM if it isn't called "Windows 11".
set -euo pipefail

vm="${VICOMP_WINDOWS_VM:-Windows 11}"
root="$(cd "$(dirname "$0")/.." && pwd)"
case "$root" in
    "$HOME"/*) ;;
    *) echo "error: $root is outside your home folder, so the VM can't see it" >&2; exit 1 ;;
esac

# Parallels pauses idle VMs, so being asleep is the normal case. It's left running.
status="$(prlctl status "$vm")" # on its own line so an unknown VM stops the script
case "$status" in
    *running) ;;
    *stopped) echo "Starting $vm"; prlctl start "$vm" ;;
    *) echo "Resuming $vm"; prlctl resume "$vm" ;;
esac

# --current-user: the default is SYSTEM, which has neither the toolchain nor Z:.
in_vm() { prlctl exec "$vm" --current-user cmd.exe /c "$1"; }
for attempt in {1..30}; do
    in_vm "if not exist Z:\\ exit 1" >/dev/null 2>&1 && break
    [ "$attempt" -lt 30 ] || { echo "error: $vm isn't ready (no user session, or no Z: share)" >&2; exit 1; }
    sleep 2
done

relative="${root#"$HOME"/}"
in_vm "Z:\\${relative//\//\\}\\scripts\\package-windows.cmd --via-copy"

echo
ls -la "$root"/target/x86_64-pc-windows-msvc/release/*-setup.exe
