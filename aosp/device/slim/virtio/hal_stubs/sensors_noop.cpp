// Minimal static stub Sensors AIDL HAL for Slim Android Emulator (Section 3.2).
// Exposes an empty sensor list so SensorService initializes cleanly with zero polling overhead.
#include <aidl/android/hardware/sensors/BnSensors.h>
#include <android/binder_manager.h>
#include <android/binder_process.h>

namespace aidl::android::hardware::sensors {

class SlimNoopSensors : public BnSensors {
  public:
    ndk::ScopedAStatus activate(int32_t, bool) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus batch(int32_t, int64_t, int64_t) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus configDirectReport(int32_t, int32_t, RateLevel, int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus flush(int32_t) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getSensorsList(std::vector<SensorInfo>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus initialize(const ::aidl::android::hardware::common::fmq::MQDescriptor<Event, ::aidl::android::hardware::common::fmq::SynchronizedReadWrite>&,
                                  const ::aidl::android::hardware::common::fmq::MQDescriptor<int32_t, ::aidl::android::hardware::common::fmq::SynchronizedReadWrite>&,
                                  const std::shared_ptr<ISensorsCallback>&) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus injectSensorData(const Event&) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus registerDirectChannel(const SharedMemInfo&, int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus setOperationMode(OperationMode) override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus unregisterDirectChannel(int32_t) override { return ndk::ScopedAStatus::ok(); }
};

}  // namespace aidl::android::hardware::sensors

int main() {
    ABinderProcess_setThreadPoolMaxThreadCount(0);
    auto service = ndk::SharedRefBase::make<aidl::android::hardware::sensors::SlimNoopSensors>();
    const std::string instance = std::string(aidl::android::hardware::sensors::SlimNoopSensors::descriptor) + "/default";
    AServiceManager_addService(service->asBinder().get(), instance.c_str());
    ABinderProcess_joinThreadPool();
    return 0;
}
