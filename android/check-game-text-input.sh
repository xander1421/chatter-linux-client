#!/usr/bin/env bash
# Check one APK, or all classes*.dex from :app:mergeExtDexDebug together.
# The log message templates can survive D8. Check invocations in the actual class.
set -euo pipefail
[[ $# -gt 0 ]] || { echo "Usage: $0 app.apk | classes*.dex" >&2; exit 2; }
sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}}"
dexdump="$(printf '%s\n' "$sdk"/build-tools/*/dexdump | sort -V | tail -1)"
[[ -x "$dexdump" ]] || { echo "Missing dexdump under $sdk/build-tools" >&2; exit 2; }

"$dexdump" -d -n "$@" | LC_ALL=C awk '
    /Class descriptor/ {
        input = /Lcom\/google\/androidgamesdk\/gametextinput\/InputConnection;/
        gate = /Lcom\/google\/androidgamesdk\/ChatterTextInputGate;/
        if (input) found++
    }
    input && /name +: .*processKeyEvent/ { key = 1 }
    (input || gate) && /invoke-.*Landroid\/util\/Log;/ { calls++ }
    END {
        if (found != 1 || !key) {
            print "Expected GameTextInput InputConnection.processKeyEvent in DEX" > "/dev/stderr"
            exit 1
        }
        if (calls) {
            print "Found " calls " Android log calls in text input bytecode" > "/dev/stderr"
            exit 1
        }
        print "GameTextInput DEX check passed"
    }
'
