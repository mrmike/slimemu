// Minimal no-op Vibrator AIDL HAL stub for Slim Android Emulator.
#include <aidl/android/hardware/vibrator/BnVibrator.h>
#include <android/binder_manager.h>
#include <android/binder_process.h>
#include <log/log.h>

namespace aidl::android::hardware::vibrator {

class SlimNoopVibrator : public BnVibrator {
  public:
    ndk::ScopedAStatus getCapabilities(int32_t* _aidl_return) override {
        *_aidl_return = 0;
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus off() override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus on(int32_t, const std::shared_ptr<IVibratorCallback>& cb) override {
        if (cb != nullptr) cb->onComplete();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus perform(Effect, EffectStrength,
                               const std::shared_ptr<IVibratorCallback>& cb,
                               int32_t* _aidl_return) override {
        *_aidl_return = 0;
        if (cb != nullptr) cb->onComplete();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getSupportedEffects(std::vector<Effect>* _aidl_return) override {
        _aidl_return->clear();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus setAmplitude(float) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus setExternalControl(bool) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getCompositionDelayMax(int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getCompositionSizeMax(int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getSupportedPrimitives(std::vector<CompositePrimitive>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getPrimitiveDuration(CompositePrimitive, int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus compose(const std::vector<CompositeEffect>&, const std::shared_ptr<IVibratorCallback>& cb) override {
        if (cb != nullptr) cb->onComplete();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getSupportedAlwaysOnEffects(std::vector<Effect>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus alwaysOnEnable(int32_t, Effect, EffectStrength) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus alwaysOnDisable(int32_t) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getResonantFrequency(float* out) override { *out = 0.0f; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getQFactor(float* out) override { *out = 0.0f; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getFrequencyResolution(float* out) override { *out = 0.0f; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getFrequencyMinimum(float* out) override { *out = 0.0f; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getBandwidthAmplitudeMap(std::vector<float>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getPwlePrimitiveDurationMax(int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getPwleCompositionSizeMax(int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getSupportedBraking(std::vector<Braking>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus composePwle(const std::vector<PrimitivePwle>&, const std::shared_ptr<IVibratorCallback>& cb) override {
        if (cb != nullptr) cb->onComplete();
        return ndk::ScopedAStatus::ok();
    }
};

}  // namespace aidl::android::hardware::vibrator

int main() {
    ABinderProcess_setThreadPoolMaxThreadCount(0);
    auto service = ndk::SharedRefBase::make<aidl::android::hardware::vibrator::SlimNoopVibrator>();
    const std::string instance = std::string(aidl::android::hardware::vibrator::SlimNoopVibrator::descriptor) + "/default";
    AServiceManager_addService(service->asBinder().get(), instance.c_str());
    ABinderProcess_joinThreadPool();
    return 0;
}
