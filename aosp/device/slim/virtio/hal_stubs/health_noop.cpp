// Static 100% AC Health AIDL HAL stub for Slim Android Emulator (Section 3.2).
#include <aidl/android/hardware/health/BnHealth.h>
#include <android/binder_manager.h>
#include <android/binder_process.h>
#include <log/log.h>

namespace aidl::android::hardware::health {

class SlimStaticHealth : public BnHealth {
  public:
    ndk::ScopedAStatus registerCallback(const std::shared_ptr<IHealthInfoCallback>& cb) override {
        if (cb != nullptr) {
            HealthInfo info{};
            fillStaticInfo(&info);
            cb->healthInfoChanged(info);
        }
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus unregisterCallback(const std::shared_ptr<IHealthInfoCallback>&) override {
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus update() override { return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getChargeCounterUah(int32_t* out) override { *out = 4000000; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getCurrentNowMicroamps(int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getCurrentAverageMicroamps(int32_t* out) override { *out = 0; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getCapacity(int32_t* out) override { *out = 100; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getEnergyCounterNwh(int64_t* out) override { *out = 15000000000LL; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getChargeStatus(BatteryStatus* out) override { *out = BatteryStatus::FULL; return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getStorageInfo(std::vector<StorageInfo>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getDiskStats(std::vector<DiskStats>* out) override { out->clear(); return ndk::ScopedAStatus::ok(); }
    ndk::ScopedAStatus getHealthInfo(HealthInfo* out) override {
        fillStaticInfo(out);
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getBatteryHealthData(BatteryHealthData* out) override {
        *out = BatteryHealthData{};
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus getChargingPolicy(BatteryChargingPolicy* out) override {
        *out = BatteryChargingPolicy::DEFAULT;
        return ndk::ScopedAStatus::ok();
    }
    ndk::ScopedAStatus setChargingPolicy(BatteryChargingPolicy) override {
        return ndk::ScopedAStatus::ok();
    }

  private:
    static void fillStaticInfo(HealthInfo* info) {
        info->chargerAcOnline = true;
        info->chargerUsbOnline = false;
        info->chargerWirelessOnline = false;
        info->batteryPresent = true;
        info->batteryStatus = BatteryStatus::FULL;
        info->batteryHealth = BatteryHealth::GOOD;
        info->batteryLevel = 100;
        info->batteryVoltageMillivolts = 4200;
        info->batteryTemperatureTenthsCelsius = 250;
    }
};

}  // namespace aidl::android::hardware::health

int main() {
    ABinderProcess_setThreadPoolMaxThreadCount(0);
    auto service = ndk::SharedRefBase::make<aidl::android::hardware::health::SlimStaticHealth>();
    const std::string instance = std::string(aidl::android::hardware::health::SlimStaticHealth::descriptor) + "/default";
    AServiceManager_addService(service->asBinder().get(), instance.c_str());
    ABinderProcess_joinThreadPool();
    return 0;
}
