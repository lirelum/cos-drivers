export PATH := $(HOME)/.cargo/bin:$(PATH)

BUILD_DIR ?= $(CURDIR)/build
DEPS_DIR  := $(CURDIR)/deps
COS_SDK_REPO := https://github.com/lirelum/cos-sdk.git
COS_SDK_REV  := b67b28177e2df7b62e293da6c0c786f06f071671
COS_SDK   ?= $(DEPS_DIR)/cos-sdk

.PHONY: all setup

setup: $(DEPS_DIR)/cos-sdk

$(DEPS_DIR)/cos-sdk:
	mkdir -p $(DEPS_DIR)
	git clone $(COS_SDK_REPO) $@
	git -C $@ checkout $(COS_SDK_REV)

# Every driver lands in BUILD_DIR as <name>.elf.
all:
	@if [ ! -d "$(COS_SDK)" ]; then \
		mkdir -p "$(dir $(COS_SDK))" && \
		git clone "$(COS_SDK_REPO)" "$(COS_SDK)" && \
		git -C "$(COS_SDK)" checkout "$(COS_SDK_REV)"; \
	fi
	cargo build --release --bins \
		--target-dir $(BUILD_DIR)/drivers-target --artifact-dir $(BUILD_DIR)
