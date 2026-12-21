# Сборка релизных артефактов Agentor.
#
# make build-cli     — релизная сборка CLI (crate `agentor`)
# make build-desktop — релизная сборка Desktop (crate `agentor-desktop`);
#                      на macOS результат кладётся в Agentor.app со значком
#                      из crates/agentor-desktop/agentor.icns
# make help          — список целей
#
# BIN_DIR можно переопределить: make build-cli BIN_DIR=dist
#
# Артефакты: $(BIN_DIR)/release/agentor[.exe] и
# $(BIN_DIR)/release/agentor-desktop[.exe] (cargo складывает их в target/release;
# каталог задан через CARGO_TARGET_DIR). На macOS дополнительно
# $(BIN_DIR)/release/Agentor.app.

BIN_DIR ?= target
OS := $(shell uname -s)
DESKTOP = crates/agentor-desktop
APP = $(BIN_DIR)/release/Agentor.app
# Выбираем по отпечатку: имена сертификатов в Связке ключей могут совпадать.
APPLE_DEVELOPMENT = $(shell security find-identity -v -p codesigning | awk '/"Apple Development:/ {print $$2; exit}')
MACOS_SIGN_IDENTITY ?= $(or $(APPLE_DEVELOPMENT),-)

.PHONY: help build-cli build-desktop bundle-macos

help:
	@grep -E '^# make ' Makefile | sed 's/^# //'

build-cli:
	@mkdir -p $(BIN_DIR)
	CARGO_TARGET_DIR=$(BIN_DIR) cargo build --release --locked -p agentor

build-desktop:
	@mkdir -p $(BIN_DIR)
	CARGO_TARGET_DIR=$(BIN_DIR) cargo build --release --locked -p agentor-desktop
ifeq ($(OS),Darwin)
	$(MAKE) bundle-macos
endif

# Собирает Agentor.app из релизного бинарника. Info.plist и agentor.icns
# лежат в каталоге крейта рядом с agentor.ico и версионируются в репозитории.
bundle-macos:
	@mkdir -p $(APP)/Contents/MacOS $(APP)/Contents/Resources
	install -m 755 $(BIN_DIR)/release/agentor-desktop $(APP)/Contents/MacOS/agentor-desktop
	cp $(DESKTOP)/Info.plist $(APP)/Contents/Info.plist
	cp $(DESKTOP)/agentor.icns $(APP)/Contents/Resources/agentor.icns
	codesign --force --sign "$(MACOS_SIGN_IDENTITY)" $(APP)
	codesign --verify --strict $(APP)