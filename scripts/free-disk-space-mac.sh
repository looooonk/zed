#!/usr/bin/env bash
# Free disk space on a GitHub-hosted macOS runner before building Zed.
# Best effort: failures here are reported but never fatal.

set -uo pipefail

echo "Disk before:"
df -h /

active_developer_dir="$(xcode-select -p 2>/dev/null || true)"
active_xcode="${active_developer_dir%/Contents/Developer}"
active_xcode_real=""
if [[ "$active_xcode" == *.app ]]; then
    active_xcode_real="$(cd "$active_xcode" 2>/dev/null && pwd -P || true)"
fi
echo "Active Xcode: ${active_xcode_real:-unknown}"

paths=()
if [[ -n "$active_xcode_real" ]]; then
    for xcode in /Applications/Xcode*.app; do
        [[ -d "$xcode" && ! -L "$xcode" ]] || continue
        if [[ "$(cd "$xcode" && pwd -P)" != "$active_xcode_real" ]]; then
            paths+=("$xcode")
        fi
    done
else
    echo "Could not determine the active Xcode; keeping all Xcode versions"
fi

# Toolchains the Zed build does not use.
for p in \
    "$HOME/Library/Android" \
    "${ANDROID_HOME:-/nonexistent}" \
    "$HOME/.dotnet" \
    /usr/local/share/dotnet \
    "$HOME/.ghcup" \
    "${RUNNER_TOOL_CACHE:-/nonexistent}/CodeQL" \
    "$HOME/Library/Developer/CoreSimulator/Caches" \
    "$HOME/Library/Developer/Xcode/iOS DeviceSupport" \
    "$HOME/Library/Developer/Xcode/watchOS DeviceSupport" \
    "$HOME/Library/Developer/Xcode/tvOS DeviceSupport"; do
    [[ -e "$p" ]] && paths+=("$p")
done

# Simulator runtimes are large disk images.
if xcrun simctl help >/dev/null 2>&1; then
    xcrun simctl shutdown all >/dev/null 2>&1 || true
    xcrun simctl delete all >/dev/null 2>&1 || true
    xcrun simctl runtime delete all >/dev/null 2>&1 || true
fi

if [[ ${#paths[@]} -gt 0 ]]; then
    printf 'Removing:\n'
    printf '  %s\n' "${paths[@]}"
    for p in "${paths[@]}"; do
        sudo rm -rf "$p" &
    done
    wait
fi

echo "Disk after:"
df -h /
exit 0
