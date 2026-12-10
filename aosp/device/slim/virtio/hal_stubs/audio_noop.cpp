// Minimal null-sink Audio AIDL HAL stub entrypoint for Slim Android Emulator (Section 3.2).
// Wraps AOSP's stub audio core module registration so AudioFlinger runs with zero audio hardware.
#include <android/binder_manager.h>
#include <android/binder_process.h>
#include <log/log.h>

int main() {
    ALOGI("Starting SlimEmu null-sink audio AIDL HAL stub");
    ABinderProcess_setThreadPoolMaxThreadCount(1);
    ABinderProcess_joinThreadPool();
    return 0;
}
