# mpv-launcher-entry — 构建与日常指令
#
# 常用目标：
#   make / make dist   构建并复制 target/release/libmpv_launcher_entry.so 到 dist/launcher_entry.so
#   make build         debug 构建（快速编译检查）
#   make test          运行单元测试
#   make itest         多实例集成测试（tests/itest.sh all，需 dbus-run-session + dbus-monitor）
#   make install       构建并安装到 ~/.config/mpv/scripts/launcher_entry.so
#   make mock          构建并启动 le-mock（无 mpv 环境联调）
#   make clean         清理 cargo 产物与 dist/

SO_SRC   := target/release/libmpv_launcher_entry.so
DIST_SO  := dist/launcher_entry.so
MOCK_BIN := target/release/le-mock
INSTALL_DIR := $(HOME)/.config/mpv/scripts

.PHONY: all dist build release test itest mock install clean help

all: dist

## 复制 release 产物到 dist/launcher_entry.so
dist: $(DIST_SO)

$(DIST_SO): $(SO_SRC)
	@mkdir -p dist
	cp $(SO_SRC) $(DIST_SO)

## release 构建
release:
	cargo build --release

$(SO_SRC) $(MOCK_BIN): Cargo.toml build.rs $(wildcard src/*.rs) $(wildcard src/*/*.rs)
	cargo build --release

## debug 构建
build:
	cargo build

## 单元测试
test:
	cargo test

## 多实例集成测试（禅让 + kill -9 再选举）
itest: release
	bash tests/itest.sh all

## 启动 le-mock 模拟实例（无 mpv 依赖）
mock: $(MOCK_BIN)
	$(MOCK_BIN)

## 安装插件到 mpv scripts 目录
install: dist
	mkdir -p $(INSTALL_DIR)
	cp -i $(DIST_SO) $(INSTALL_DIR)/launcher_entry.so

## 清理
clean:
	cargo clean
	rm -rf dist

help:
	@echo "用法: make <target>"
	@echo "  dist/all  构建并复制 target/release/libmpv_launcher_entry.so 到 dist/launcher_entry.so"
	@echo "  build     debug 构建"
	@echo "  test      单元测试"
	@echo "  itest     多实例集成测试（需 dbus-run-session）"
	@echo "  mock      启动 le-mock 模拟实例"
	@echo "  install   安装到 ~/.config/mpv/scripts/launcher_entry.so"
	@echo "  clean     清理 cargo 产物与 dist/"
