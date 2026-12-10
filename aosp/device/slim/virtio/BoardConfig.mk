# SlimEmu — AOSP 16 Minimal VirtIO Board Configuration (arm64 & x86_64)
# Verified on android-16.0.0_r4 (API 36) for Apple Virtualization.framework and Linux KVM.

ifeq ($(TARGET_ARCH),x86_64)
TARGET_BOARD_PLATFORM := vsoc_x86_64
TARGET_ARCH_VARIANT := x86_64
TARGET_CPU_ABI := x86_64
TARGET_CPU_VARIANT := generic
else
TARGET_BOARD_PLATFORM := vsoc_arm64
TARGET_ARCH := arm64
TARGET_ARCH_VARIANT := armv8-a
TARGET_CPU_ABI := arm64-v8a
TARGET_CPU_VARIANT := cortex-a53
endif

AUDIOSERVER_MULTILIB := first

-include device/google/cuttlefish/shared/BoardConfig.mk
-include device/google/cuttlefish/shared/graphics/BoardConfig.mk
-include device/google/cuttlefish/shared/swiftshader/BoardConfig.mk
