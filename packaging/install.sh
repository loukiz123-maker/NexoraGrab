#!/usr/bin/env bash
# Установка NexoraGrab в домашний каталог (без sudo).
# Для системной установки: sudo PREFIX=/usr ./install.sh
set -euo pipefail

APP_ID="io.github.loukiz123maker.NexoraGrab"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
ICON_DIR="$PREFIX/share/icons/hicolor/scalable/apps"
DESKTOP_DIR="$PREFIX/share/applications"
SERVICEMENU_DIR="$PREFIX/share/kio/servicemenus"

cd "$(dirname "$0")/.."

echo "==> Проверка зависимостей сборки"
missing=0
for tool in cargo rustc pkg-config; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "Не найден инструмент: $tool"
        missing=1
    fi
done
if ! pkg-config --exists gtk4 2>/dev/null; then
    echo "Не найдены заголовки GTK 4 (pkg-config gtk4)."
    missing=1
elif ! pkg-config --atleast-version=4.12 gtk4 2>/dev/null; then
    echo "Требуется GTK >= 4.12 для сборки (найдена версия: $(pkg-config --modversion gtk4))."
    missing=1
fi
if [ "$missing" -ne 0 ]; then
    echo
    echo "Установите зависимости на CachyOS / Arch Linux:"
    echo "  sudo pacman -S rustup base-devel pkgconf gtk4 yt-dlp ffmpeg"
    echo "  rustup default stable   # если используете rustup"
    exit 1
fi

echo "==> Сборка release-версии (это может занять несколько минут)"
cargo build --release

echo "==> Установка файлов в $PREFIX"
mkdir -p "$BIN_DIR" "$ICON_DIR" "$DESKTOP_DIR" "$SERVICEMENU_DIR"
install -m 0755 target/release/nexoragrab "$BIN_DIR/nexoragrab"
install -m 0644 icons/nexoragrab.svg "$ICON_DIR/$APP_ID.svg"
install -m 0644 packaging/$APP_ID.desktop "$DESKTOP_DIR/$APP_ID.desktop"
install -m 0644 packaging/nexoragrab-servicemenu.desktop "$SERVICEMENU_DIR/nexoragrab-servicemenu.desktop"

# Обновить кэши иконок и меню (если утилиты доступны).
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q "$PREFIX/share/icons/hicolor" || true
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$DESKTOP_DIR" || true

cat <<'EOF'

Готово. Запуск:
  nexoragrab
или найдите «NexoraGrab» в меню приложений KDE.

Если зависимости yt-dlp / ffmpeg не установлены:
  sudo pacman -S yt-dlp ffmpeg

Удаление программы файлы загрузок не трогает: они остаются в вашей папке.
EOF
