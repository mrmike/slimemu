# SlimEmu — Clean-Room Minimal AOSP 16 VirtIO Base Product Configuration
# Implements Section 3.1–3.3 of docs/architecture.md and verified on android-16.0.0_r4.

# Slim locales & fonts (shrinks system.img by hundreds of MiB)
PRODUCT_LOCALES := en_US
PRODUCT_AAPT_CONFIG := normal hdpi xhdpi
PRODUCT_AAPT_PREF_CONFIG := xhdpi
SMALLER_FONT_FOOTPRINT := true
EXCLUDE_SERIF_FONTS := true
PRODUCT_RINGTONE_ASSETS :=

# Disable host-coupled Cuttlefish HALs & unneeded radio stacks before inheriting shared/device.mk
LOCAL_ENABLE_OEMLOCK := false
LOCAL_ENABLE_LIGHT := false
LOCAL_ENABLE_WIDEVINE := false
CF_VENDOR_NO_UWB := true
CF_VENDOR_NO_THREADNETWORK := true

# System (core Android 16 framework, PermissionController, SettingsProvider, adbd — no consumer apps)
$(call inherit-product, $(SRC_TARGET_DIR)/product/core_64_bit_only.mk)
$(call inherit-product, $(SRC_TARGET_DIR)/product/generic_system.mk)

PRODUCT_ENFORCE_ARTIFACT_PATH_REQUIREMENTS := relaxed

# System_ext (media + minimal SystemUI, Settings, SlimLauncher, SlimUiBridge)
$(call inherit-product, $(SRC_TARGET_DIR)/product/media_system_ext.mk)
PRODUCT_PACKAGES += \
    SystemUI \
    Settings \
    Provision \
    SlimLauncher \
    SlimUiBridge \
    slim-ui-bridge \
    preinstalled-packages-handheld-system-ext.xml

# Include prebuilt Rust `slim-agentd` via cc_prebuilt_binary when staged in prebuilt/Android.bp
ifneq ($(wildcard device/slim/virtio/prebuilt/Android.bp),)
PRODUCT_PACKAGES += slim-agentd
endif

# Product (WebView + minimal media codecs — NO Dialer, Calendar, Contacts, Gallery2, Music, Browser2, etc.)
$(call inherit-product, $(SRC_TARGET_DIR)/product/media_product.mk)

# Vendor (VirtIO graphics + SwiftShader + core Cuttlefish VirtIO without BT/Telephony/Camera/Sensors/GNSS/Biometrics)
PRODUCT_MANIFEST_FILES += device/google/cuttlefish/shared/config/product_manifest.xml
SYSTEM_EXT_MANIFEST_FILES += device/google/cuttlefish/shared/config/system_ext_manifest.xml
$(call inherit-product, $(SRC_TARGET_DIR)/product/handheld_vendor.mk)
PRODUCT_COPY_FILES += \
    frameworks/native/data/etc/handheld_core_hardware.xml:$(TARGET_COPY_OUT_VENDOR)/etc/permissions/handheld_core_hardware.xml \
    frameworks/native/data/etc/android.hardware.faketouch.xml:$(TARGET_COPY_OUT_VENDOR)/etc/permissions/android.hardware.faketouch.xml \
    frameworks/native/data/etc/aosp_excluded_hardware.xml:$(TARGET_COPY_OUT_VENDOR)/etc/permissions/aosp_excluded_hardware.xml

$(call inherit-product, frameworks/native/build/phone-xhdpi-2048-dalvik-heap.mk)
$(call inherit-product, device/google/cuttlefish/shared/graphics/device_vendor.mk)
$(call inherit-product, device/google/cuttlefish/shared/swiftshader/device_vendor.mk)
$(call inherit-product, device/google/cuttlefish/shared/device.mk)

PRODUCT_PACKAGES += \
    cuttlefish_phone_overlay_frameworks_base_core

# Inject SlimEmu boot setup script + init rc
PRODUCT_COPY_FILES += \
    device/slim/virtio/slim-boot-setup.sh:$(TARGET_COPY_OUT_VENDOR)/bin/slim-boot-setup.sh \
    device/slim/virtio/init.slim.rc:$(TARGET_COPY_OUT_VENDOR)/etc/init/init.slim.rc

# Satisfy xi:include in Cuttlefish audio_policy_configuration.xml so AIDL Audio HAL registers IModule/default
# without pulling in the Bluetooth stack.
PRODUCT_COPY_FILES += \
    frameworks/av/services/audiopolicy/config/bluetooth_with_le_audio_policy_configuration_7_0.xml:$(TARGET_COPY_OUT_VENDOR)/etc/bluetooth_with_le_audio_policy_configuration_7_0.xml

# Slim runtime properties (keep eth0, skip bootanimation, permissive adb)
PRODUCT_VENDOR_PROPERTIES += \
    ro.soc.manufacturer=SlimEmu \
    ro.soc.model=slim_virtio \
    ro.vendor.disable_rename_eth0=1 \
    ro.boot.nobootanim=1 \
    debug.sf.nobootanimation=1 \
    ro.adb.secure=0
