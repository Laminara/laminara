#!/usr/bin/env bash
# Сборка JVMTI-сторожа под все платформы.
# Бинари кладутся плоско в core/src/launch/guard-bin/ — оттуда их вшивает
# в лаунчер include_bytes! (core/src/launch/guard.rs). Каталог не коммитится.
#   linux:   gcc (сборка в WSL/Linux)
#   windows: mingw-w64 (x86_64-w64-mingw32-gcc, apt install gcc-mingw-w64-x86-64)
#   macos:   osxcross из client/macos-cross.sh (или нативно на маке)
# Готовые файлы: laminara-guard.dll, laminara-guard.so, liblaminara_guard.dylib
# На Apple Silicon dylib обязана быть подписана хотя бы ad-hoc.

set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
out="${1:-$(cd "$script_dir/.." && pwd)/core/src/launch/guard-bin}"

# Заголовки JVMTI/JNI: JDK на хосте или смонтированный с Windows.
find_jdk_inc() {
        if [ -n "${LAMINARA_JDK_INC:-}" ]; then
                echo "$LAMINARA_JDK_INC"
                return
        fi
        local cand
        for cand in "${JAVA_HOME:-/dev/null}/include" \
                    /usr/lib/jvm/default/include \
                    /usr/lib/jvm/java-21-openjdk-amd64/include \
                    "/mnt/c/Program Files/BellSoft/LibericaJDK-21-Full/include"; do
                if [ -f "$cand/jvmti.h" ]; then
                        echo "$cand"
                        return
                fi
        done
        echo ""
}
JDK_INC="$(find_jdk_inc)"
if [ -z "$JDK_INC" ]; then
        echo "не найдены заголовки JDK (jvmti.h): задай LAMINARA_JDK_INC" >&2
        exit 1
fi
echo "==> JDK include: $JDK_INC"

# Для Windows-сборки нужен инклуд с win32/jni_md.h — это JDK на хосте
# (WSL JDK несёт только linux-инклуды).
find_win_jdk_inc() {
        if [ -n "${LAMINARA_JDK_INC_WIN:-}" ]; then
                echo "$LAMINARA_JDK_INC_WIN"
                return
        fi
        local cand
        for cand in "/mnt/c/Program Files/BellSoft/LibericaJDK-21-Full/include" \
                    "/mnt/c/Program Files/Java/"*"/include" \
                    "/mnt/c/Program Files/Eclipse Adoptium/"*"/include"; do
                if [ -f "$cand/win32/jni_md.h" ]; then
                        echo "$cand"
                        return
                fi
        done
        echo ""
}
JDK_INC_WIN="$(find_win_jdk_inc)"
[ -n "$JDK_INC_WIN" ] || echo "==> предупреждение: win32-jni_md.h не найден — DLL не соберётся"

mkdir -p "$out"

case "$(uname -s)" in
Linux)
        echo "==> linux .so"
        gcc -shared -fPIC -O2 -I "$JDK_INC" -I "$JDK_INC/linux" \
                -o "$out/laminara-guard.so" "$script_dir/laminara_guard.c"

        if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
                echo "==> windows .dll (mingw-w64)"
                if [ -n "$JDK_INC_WIN" ]; then
                        x86_64-w64-mingw32-gcc -shared -O2 -I "$JDK_INC_WIN" -I "$JDK_INC_WIN/win32" \
                                -o "$out/laminara-guard.dll" \
                                "$script_dir/laminara_guard.c" -lws2_32 -static-libgcc
                else
                        echo "==> DLL не собрана: нет JDK-инклуда с win32/jni_md.h (LAMINARA_JDK_INC_WIN)"
                fi
        else
                echo "==> mingw-w64 не установлен: DLL не собрана (apt install gcc-mingw-w64-x86-64)"
        fi

        # macos universal: arm64 + x86_64 через lipo. Тулчейн — osxcross
        # (client/macos-cross.sh живёт в ветке local-templates), на Apple
        # Silicon dylib обязана быть подписана хотя бы ad-hoc.
        if [ -f "$script_dir/../macos-cross.sh" ]; then
                . "$script_dir/../macos-cross.sh"
                macos_cross_ensure
                slices=()
                for apple in aarch64-apple-darwin x86_64-apple-darwin; do
                        macos_cross_env "$apple"
                        slice="$out/liblaminara_guard.$apple.dylib"
                        o64 -shared -O2 -I "$JDK_INC" -o "$slice" "$script_dir/laminara_guard.c"
                        if command -v rcodesign >/dev/null 2>&1; then
                                rcodesign sign "$slice"
                        fi
                        slices+=("$slice")
                done
                "$(macos_cross_lipo)" -create -output "$out/liblaminara_guard.dylib" "${slices[@]}"
                rm -f "${slices[@]}"
                echo "==> macos universal dylib"
        else
                echo "==> macos: osxcross не установлен (client/macos-cross.sh из local-templates)"
                echo "    или собери на маке: clang -arch arm64 -arch x86_64 -shared -O2 -o liblaminara_guard.dylib laminara_guard.c && codesign --force --sign - liblaminara_guard.dylib"
        fi
        ;;
Darwin)
        echo "==> macos universal (нативно на маке)"
        slices=()
        for arch in arm64 x86_64; do
                slice="$out/liblaminara_guard.$arch.dylib"
                clang -arch "$arch" -shared -O2 -I "$JDK_INC" -o "$slice" "$script_dir/laminara_guard.c"
                codesign --force --sign - "$slice"
                slices+=("$slice")
        done
        lipo -create -output "$out/liblaminara_guard.dylib" "${slices[@]}"
        rm -f "${slices[@]}"
        ;;
*)
        echo "неизвестная система: $(uname -s)" >&2
        exit 1
        ;;
esac

ls -la "$out"
