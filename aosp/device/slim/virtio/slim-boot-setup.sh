#!/vendor/bin/sh
# SlimEmu AOSP 16 boot initialization: unlock screen, disable animations, ensure eth0 up.
is_keyguard_showing() {
    case "$(dumpsys window policy 2>/dev/null)" in
        *isKeyguardShowing=true*|*mShowingLockscreen=true*|*mDreamingLockscreen=true*|*isStatusBarKeyguard=true*|*" showing=true"*|*mIsShowing=true*|*mAwake=false*|*screenState=SCREEN_STATE_OFF*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

i=0
while [ "$i" -lt 90 ]; do
    ip link set eth0 up 2>/dev/null || true
    if [ "$(getprop sys.boot_completed)" = "1" ]; then
        settings put global window_animation_scale 0 2>/dev/null || true
        settings put global transition_animation_scale 0 2>/dev/null || true
        settings put global animator_duration_scale 0 2>/dev/null || true
        settings put system screen_off_timeout 1800000 2>/dev/null || true
        svc power stayon true 2>/dev/null || true

        unlocked=0
        j=0
        while [ "$j" -lt 15 ]; do
            input keyevent 224 2>/dev/null || true
            locksettings set-disabled true 2>/dev/null || true
            wm dismiss-keyguard 2>/dev/null || true
            input keyevent 82 2>/dev/null || true
            if ! is_keyguard_showing; then
                unlocked=$((unlocked + 1))
                if [ "$unlocked" -ge 2 ]; then
                    break
                fi
            else
                unlocked=0
            fi
            sleep 1
            j=$((j + 1))
        done
        break
    fi
    sleep 1
    i=$((i + 1))
done
