// Minimal empty Camera Provider AIDL HAL stub for Slim Android Emulator (Section 3.2).
// Reports zero cameras so CameraServer initializes cleanly without host camera devices.
#include <aidl/android/hardware/camera/provider/BnCameraProvider.h>
#include <android/binder_manager.h>
#include <android/binder_process.h>

namespace aidl::android::hardware::camera::provider {

class SlimNoopCameraProvider : public BnCameraProvider {
  public:
    ndk::ScopedAStatus setCallback(const std::shared_ptr<ICameraProviderCallback>&) override {
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getVendorTags(std::vector<::aidl::android::hardware::camera::common::VendorTagSection>* out) override {
        out->clear();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getCameraIdList(std::vector<std::string>* out) override {
        out->clear();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getCameraDeviceInterface(const std::string&,
                                                std::shared_ptr<::aidl::android::hardware::camera::device::ICameraDevice>* out) override {
        *out = nullptr;
        return ndk::ScopedAStatus::fromServiceSpecificError(static_cast<int32_t>(
            ::aidl::android::hardware::camera::common::Status::ILLEGAL_ARGUMENT));
    }
    ndk::ScopedAStatus notifyDeviceStateChange(int64_t) override {
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getConcurrentCameraIds(std::vector<ConcurrentCameraIdCombination>* out) override {
        out->clear();
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus isConcurrentStreamCombinationSupported(
        const std::vector<CameraIdAndStreamCombination>&, bool* out) override {
        *out = false;
        return ndk::ScopedAStatus::ok();
    }
};

}  // namespace aidl::android::hardware::camera::provider

int main() {
    ABinderProcess_setThreadPoolMaxThreadCount(0);
    auto service = ndk::SharedRefBase::make<aidl::android::hardware::camera::provider::SlimNoopCameraProvider>();
    const std::string instance = std::string(aidl::android::hardware::camera::provider::SlimNoopCameraProvider::descriptor) + "/slim_noop/0";
    AServiceManager_addService(service->asBinder().get(), instance.c_str());
    ABinderProcess_joinThreadPool();
    return 0;
}
