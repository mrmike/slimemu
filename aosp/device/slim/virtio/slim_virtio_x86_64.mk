# SlimEmu — Clean-Room Minimal AOSP 16 x86_64 VirtIO Product (x86_64 Linux KVM CI runners)

TARGET_ARCH := x86_64

$(call inherit-product, device/slim/virtio/slim_virtio_base.mk)
$(call inherit-product, device/google/cuttlefish/vsoc_x86_64/bootloader.mk)

PRODUCT_NAME := slim_virtio_x86_64
PRODUCT_DEVICE := virtio
PRODUCT_BRAND := SlimEmu
PRODUCT_MANUFACTURER := SlimEmu
PRODUCT_MODEL := SlimEmu Android 16 (x86_64)
