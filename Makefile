export PATH := $(HOME)/.cargo/bin:$(PATH)

BUILD_DIR ?= $(CURDIR)/build

.PHONY: all

# Every driver lands in BUILD_DIR as <name>.elf.
all:
	cargo build --release --bins \
		--target-dir $(BUILD_DIR)/drivers-target --artifact-dir $(BUILD_DIR)
