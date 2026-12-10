# Slim Android Emulator — AOSP 16 VirtIO Product Registry

PRODUCT_MAKEFILES := \
    $(LOCAL_DIR)/slim_virtio_arm64.mk \
    $(LOCAL_DIR)/slim_virtio_x86_64.mk

COMMON_LUNCH_CHOICES := \
    slim_virtio_arm64-trunk_staging-userdebug \
    slim_virtio_x86_64-trunk_staging-userdebug
