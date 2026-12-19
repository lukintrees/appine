#!/bin/bash
# Test the X11 integration end-to-end.
set -e

echo "=== Step 1: Check if Appine is installed ==="
adb shell pm list packages | grep appine || {
    echo "Appine not installed. Installing from CI..."
    # Download the latest APK from the fork's CI.
    cd /tmp/opencode
    wget -q https://github.com/lukintrees/appine/releases/download/debug/appine-debug.apk -O appine.apk 2>/dev/null || {
        echo "Failed to download Appine APK. Using local build."
        cd /var/tmp/appine-fork
        ./gradlew assembleDebug
        adb install android/app/build/outputs/apk/debug/app-debug.apk
    }
}

echo "=== Step 2: Launch Appine ==="
adb shell am start -n io.github.mthli.appine/.MainActivity

echo "=== Step 3: Wait for the app to load ==="
sleep 5

echo "=== Step 4: Check if termux-x11 is running ==="
adb shell ps | grep termux.x11 || echo "termux-x11 process not found"

echo "=== Step 5: Check if the X server is listening on port 6001 ==="
adb shell netstat -tlnp | grep 6001 || echo "Port 6001 not listening"

echo "=== Step 6: Check if the guest can connect to the X server ==="
# Spawn a guest process that checks DISPLAY.
adb shell "su -c 'echo DISPLAY=\$DISPLAY'" || echo "Failed to check DISPLAY in guest"

echo "=== Test complete ==="