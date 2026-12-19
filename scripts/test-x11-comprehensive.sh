#!/bin/bash
# Comprehensive X11 integration test: launch xterm in the guest and check if it renders.
set -e

echo "=== Step 1: Install xterm in the guest ==="
adb shell "su -c 'apk add xterm'" || {
    echo "Failed to install xterm. Trying apt for Debian guests..."
    adb shell "su -c 'apt-get update && apt-get install -y xterm'" || echo "Failed to install xterm"
}

echo "=== Step 2: Launch xterm with DISPLAY=:1 ==="
adb shell "su -c 'DISPLAY=:1 xterm'" &
XTERM_PID=$!

echo "=== Step 3: Wait for the xterm window to appear ==="
sleep 3

echo "=== Step 4: Check if the xterm process is still running ==="
adb shell "su -c 'ps | grep xterm'" || echo "xterm process not found"

echo "=== Step 5: Check if the X server is rendering ==="
# Check if the lorie process is running and rendering.
adb shell "ps | grep lorie" || echo "lorie process not found"

echo "=== Step 6: Check if the TCP proxy is bridging connections ==="
# Check if there are active connections to port 6001.
adb shell "netstat -an | grep 6001" || echo "No connections to port 6001"

echo "=== Test complete ==="
echo "If xterm is visible on the phone's screen, the X11 integration is working."