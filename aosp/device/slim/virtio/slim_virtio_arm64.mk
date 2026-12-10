# SlimEmu — Clean-Room Minimal AOSP 16 ARM64 VirtIO Product (Apple Silicon & ARM64 Linux KVM)

$(call inherit-product, device/slim/virtio/slim_virtio_base.mk)
$(call inherit-product, device/google/cuttlefish/vsoc_arm64/bootloader.mk)

PRODUCT_NAME := slim_virtio_arm64
PRODUCT_DEVICE := virtio
PRODUCT_BRAND := SlimEmu
PRODUCT_MANUFACTURER := SlimEmu
PRODUCT_MODEL := SlimEmu Android 16 (arm64)
