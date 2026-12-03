#!/usr/bin/env bash
set -euo pipefail

# NOTE: the archive contents are at the ROOT (no leading staging-dir component) so

# Optional second argument names a release VARIANT (e.g. "hacienda-legal"): the archive is
# then `basemind-<variant>-<triple>.tar.gz` instead of `basemind-<triple>.tar.gz`. The
# binary inside is still `basemind` — the variant only distinguishes the feature-built
# archive on the release page.
if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "Usage: $0 <target-triple> [variant]" >&2
  exit 1
fi

TRIPLE="$1"
VARIANT="${2:-}"
NAME="basemind${VARIANT:+-$VARIANT}"

case "$TRIPLE" in
x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu)
  SYSTEM="linux"
  BINEXT=""
  ;;
aarch64-apple-darwin | x86_64-apple-darwin)
  SYSTEM="macos"
  BINEXT=""
  ;;
x86_64-pc-windows-msvc)
  SYSTEM="windows"
  BINEXT=".exe"
  ;;
*)
  echo "Unknown target triple: $TRIPLE" >&2
  exit 1
  ;;
esac

RELEASE_DIR="target/${TRIPLE}/release"

# The archive ships the code-map/MCP server alone.
BINARIES=(basemind)

for bin in "${BINARIES[@]}"; do
  bin_path="${RELEASE_DIR}/${bin}${BINEXT}"
  if [ ! -f "$bin_path" ]; then
    echo "Binary not found at $bin_path" >&2
    exit 1
  fi
done

STAGING_DIR="basemind-staging-${TRIPLE}"
rm -rf "$STAGING_DIR"
mkdir -p "$STAGING_DIR/lib"

BINS_IN_STAGING=()
for bin in "${BINARIES[@]}"; do
  cp "${RELEASE_DIR}/${bin}${BINEXT}" "$STAGING_DIR/${bin}${BINEXT}"
  BINS_IN_STAGING+=("$STAGING_DIR/${bin}${BINEXT}")
done

case "$SYSTEM" in
linux)
  echo "Gathering Linux dynamic dependencies (ldd transitive closure)..."
  for bin_in_staging in "${BINS_IN_STAGING[@]}"; do
    while IFS= read -r line; do
      lib=$(awk '{ for (i=1;i<=NF;i++){ if ($i=="=>" && $(i+1) ~ /^\//){print $(i+1); exit} if ($i ~ /^\// && $i !~ /^\(/){print $i; exit} } }' <<<"$line")
      if [ -z "$lib" ] || [ ! -f "$lib" ]; then
        continue
      fi
      base=$(basename "$lib")
      case "$base" in
      libc.so* | libm.so* | libpthread.so* | libdl.so* | librt.so* | libresolv.so* | \
        ld-linux*.so* | ld-musl*.so* | libgcc_s.so*) continue ;;
      esac
      [ -f "$STAGING_DIR/lib/$base" ] && continue
      cp -L "$lib" "$STAGING_DIR/lib/" 2>/dev/null || true
    done < <(ldd "$bin_in_staging" 2>/dev/null || true)
  done

  if [ -d "${RELEASE_DIR}/deps" ]; then
    for lib in "${RELEASE_DIR}/deps"/*.so*; do
      [ -f "$lib" ] || continue
      base=$(basename "$lib")
      [ -f "$STAGING_DIR/lib/$base" ] && continue
      cp -L "$lib" "$STAGING_DIR/lib/" 2>/dev/null || true
    done
  fi

  for bin_in_staging in "${BINS_IN_STAGING[@]}"; do
    # shellcheck disable=SC2016  # literal $ORIGIN is intended — patchelf/ld expands it at load time
    patchelf --set-rpath '$ORIGIN/lib' "$bin_in_staging"
  done
  for so in "$STAGING_DIR/lib/"*.so*; do
    [ -f "$so" ] || continue
    # shellcheck disable=SC2016  # literal $ORIGIN is intended — patchelf/ld expands it at load time
    patchelf --set-rpath '$ORIGIN' "$so" 2>/dev/null || true
  done
  tar czf "${NAME}-${TRIPLE}.tar.gz" -C "$STAGING_DIR" .
  echo "✓ Created ${NAME}-${TRIPLE}.tar.gz"
  ;;

macos)
  # shellcheck source=scripts/macos/otool-dependencies.sh
  source scripts/macos/otool-dependencies.sh
  echo "Gathering macOS dynamic dependencies (otool transitive closure)..."
  copied_bases=()
  copied_olds=()
  was_copied() {
    [ ${#copied_bases[@]} -eq 0 ] && return 1
    local b="$1" existing
    for existing in "${copied_bases[@]}"; do
      [ "$existing" = "$b" ] && return 0
    done
    return 1
  }
  resolve_macos_dep() {
    local cur="$1" dep="$2" name dir candidate
    case "$dep" in
    @rpath/*)
      name="${dep#@rpath/}"
      # Rust/CMake commonly emits @rpath for libheif and its codec libraries.
      # Resolve it using the Mach-O's LC_RPATH entries first, then the runtime
      # search path exported by the dependency setup action. Once copied, the
      # install_name_tool pass below rewrites the dependency to @loader_path.
      while IFS= read -r dir; do
        [ -n "$dir" ] || continue
        case "$dir" in
        @loader_path/*) dir="$(dirname "$cur")/${dir#@loader_path/}" ;;
        @executable_path/*) dir="$(dirname "${BINS_IN_STAGING[0]}")/${dir#@executable_path/}" ;;
        esac
        candidate="$dir/$name"
        [ -f "$candidate" ] && {
          printf '%s\n' "$candidate"
          return 0
        }
      done < <(otool -l "$cur" 2>/dev/null | awk '
        /cmd LC_RPATH/ { in_rpath=1; next }
        in_rpath && $1 == "path" { print $2; in_rpath=0; next }
        in_rpath && $1 == "cmd" { in_rpath=0 }
      ')
      IFS=: read -r -a macos_runtime_dirs <<<"${DYLD_LIBRARY_PATH:-}"
      for dir in "${macos_runtime_dirs[@]}"; do
        [ -n "$dir" ] || continue
        candidate="$dir/$name"
        [ -f "$candidate" ] && {
          printf '%s\n' "$candidate"
          return 0
        }
      done
      ;;
    @loader_path/*)
      name="${dep#@loader_path/}"
      candidate="$(dirname "$cur")/$name"
      [ -f "$candidate" ] && {
        printf '%s\n' "$candidate"
        return 0
      }
      ;;
    @executable_path/*)
      name="${dep#@executable_path/}"
      candidate="$(dirname "${BINS_IN_STAGING[0]}")/${name}"
      [ -f "$candidate" ] && {
        printf '%s\n' "$candidate"
        return 0
      }
      ;;
    /*)
      [ -f "$dep" ] && {
        printf '%s\n' "$dep"
        return 0
      }
      ;;
    esac
    return 1
  }
  QUEUE=("${BINS_IN_STAGING[@]}")
  while [ ${#QUEUE[@]} -gt 0 ]; do
    cur="${QUEUE[0]}"
    QUEUE=("${QUEUE[@]:1}")
    macos_otool_dependencies "$cur" >"/tmp/_otool_$$"
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      case "$dep" in
      /usr/lib/* | /System/*) continue ;;
      esac
      resolved_dep="$dep"
      case "$dep" in
      @rpath/* | @loader_path/* | @executable_path/*)
        resolved_dep="$(resolve_macos_dep "$cur" "$dep")" || {
          echo "Unable to resolve macOS dependency '$dep' required by '$cur'" >&2
          exit 1
        }
        ;;
      esac
      [ -f "$resolved_dep" ] || {
        echo "macOS dependency '$dep' required by '$cur' is missing at '$resolved_dep'" >&2
        exit 1
      }
      base=$(basename "$resolved_dep")
      was_copied "$base" && continue
      cp -L "$resolved_dep" "$STAGING_DIR/lib/$base" 2>/dev/null || {
        echo "Failed to copy macOS dependency '$resolved_dep' required by '$cur'" >&2
        exit 1
      }
      chmod u+w "$STAGING_DIR/lib/$base" 2>/dev/null || true
      copied_bases+=("$base")
      copied_olds+=("$dep")
      QUEUE+=("$STAGING_DIR/lib/$base")
    done </tmp/_otool_$$
    rm -f /tmp/_otool_$$
  done

  idx=0
  while [ "$idx" -lt ${#copied_bases[@]} ]; do
    base="${copied_bases[$idx]}"
    old="${copied_olds[$idx]}"
    install_name_tool -id "@loader_path/lib/$base" "$STAGING_DIR/lib/$base" 2>/dev/null || true
    for bin_in_staging in "${BINS_IN_STAGING[@]}"; do
      install_name_tool -change "$old" "@loader_path/lib/$base" "$bin_in_staging" 2>/dev/null || true
    done
    for other in "$STAGING_DIR/lib/"*.dylib; do
      [ -f "$other" ] || continue
      install_name_tool -change "$old" "@loader_path/$base" "$other" 2>/dev/null || true
    done
    idx=$((idx + 1))
  done
  for bin_in_staging in "${BINS_IN_STAGING[@]}"; do
    install_name_tool -add_rpath "@loader_path/lib" "$bin_in_staging" 2>/dev/null || true
  done

  echo "Re-signing bundled dylibs + binaries (ad-hoc) after install_name_tool..."
  for dylib in "$STAGING_DIR/lib/"*.dylib; do
    [ -f "$dylib" ] || continue
    codesign --force --sign - "$dylib"
  done
  for bin_in_staging in "${BINS_IN_STAGING[@]}"; do
    codesign --force --sign - "$bin_in_staging"
    codesign --verify --strict "$bin_in_staging"
  done

  if [ "$TRIPLE" = "x86_64-apple-darwin" ]; then
    # Pinned upstream ONNX Runtime (see below for the source) instead of a
    # Homebrew bottle: Homebrew's onnxruntime formula stopped shipping ANY
    # Intel-macOS bottle as of v1.29.1 (2026-09-10, part of Homebrew 7.0's
    # project-wide Tier-3 downgrade of Intel macOS), and the "sonoma" bottle
    # this used to fetch required macOS 14+ at runtime regardless (its
    # LC_BUILD_VERSION declared minos=14.0), breaking every macOS 13 (Ventura)
    # user even before the bottle disappeared entirely. ort-dynamic
    # (ort/load-dynamic) dlopen's this at runtime — it is never linked at
    # compile time — so any compatible dylib is a drop-in replacement
    # regardless of which toolchain built it.
    #
    # v1.23.2 is the last microsoft/onnxruntime release with an x86_64 macOS
    # build (v1.24.1 onward ships arm64 only — see that release's own notes).
    # Its dylib declares minos=13.4 (Ventura or later) and, unlike the
    # Homebrew bottle, has zero external @rpath/Homebrew dependencies (its
    # abseil/protobuf/re2 deps are statically linked in), so no dependency
    # closure to vendor alongside it.
    #
    # Microsoft removed the onnxruntime-osx-x86_64-1.23.2.tgz release asset
    # (404 since 2026-11-17), which broke every x86_64-apple-darwin archive. The
    # same 1.23.2 dylib ships in the immutable PyPI wheel, which is what
    # ci.yaml and scripts/macos/ort-universal.sh already use: same wheel, same
    # pinned URL and SHA256 as ort-universal.sh's INTEL_* (keep them in step).
    echo "Vendoring pinned ONNX Runtime for Intel macOS..."
    ORT_VERSION="1.23.2"
    ORT_WHEEL="onnxruntime-${ORT_VERSION}-cp311-cp311-macosx_13_0_x86_64.whl"
    ORT_WHEEL_SHA256="87d8b6eaf0fbeb6835a60a4265fde7a3b60157cf1b2764773ac47237b4d48612"
    ORT_WHEEL_URL="https://files.pythonhosted.org/packages/9f/a8/3c23a8f75f93122d2b3410bfb74d06d0f8da4ac663185f91866b03f7da1b/${ORT_WHEEL}"
    ORT_DYLIB_IN_WHEEL="onnxruntime/capi/libonnxruntime.${ORT_VERSION}.dylib"
    ort_tmp="$(mktemp -d)"
    # Bounded: a stalled connection or body must fail the leg, not hold it until the job timeout.
    curl -fsSL --connect-timeout 30 --max-time 600 --retry 3 -o "$ort_tmp/$ORT_WHEEL" "$ORT_WHEEL_URL"
    actual_sha256="$(shasum -a 256 "$ort_tmp/$ORT_WHEEL" | awk '{print $1}')"
    if [ "$actual_sha256" != "$ORT_WHEEL_SHA256" ]; then
      echo "ONNX Runtime wheel checksum mismatch: expected $ORT_WHEEL_SHA256, got $actual_sha256" >&2
      exit 1
    fi
    unzip -oq "$ort_tmp/$ORT_WHEEL" "$ORT_DYLIB_IN_WHEEL" -d "$ort_tmp" || {
      echo "Failed to extract $ORT_DYLIB_IN_WHEEL from $ORT_WHEEL" >&2
      exit 1
    }
    ort_lib="$ort_tmp/$ORT_DYLIB_IN_WHEEL"
    [ -f "$ort_lib" ] || {
      echo "ONNX Runtime dylib not found at $ort_lib" >&2
      exit 1
    }
    ort_archs="$(lipo -archs "$ort_lib")" || {
      echo "Failed to inspect architectures of $ort_lib" >&2
      exit 1
    }
    [ "$ort_archs" = "x86_64" ] || {
      echo "ONNX Runtime dylib from $ORT_WHEEL is not x86_64-only: $ort_archs" >&2
      exit 1
    }
    cp "$ort_lib" "$STAGING_DIR/libonnxruntime.dylib"
    chmod u+w "$STAGING_DIR/libonnxruntime.dylib"
    install_name_tool -id "@loader_path/libonnxruntime.dylib" "$STAGING_DIR/libonnxruntime.dylib"
    codesign --force --sign - "$STAGING_DIR/libonnxruntime.dylib"
    rm -rf "$ort_tmp"
    echo "✓ Vendored ONNX Runtime ${ORT_VERSION} (minos 13.4) next to the binary"
  fi

  tar czf "${NAME}-${TRIPLE}.tar.gz" -C "$STAGING_DIR" .
  echo "✓ Created ${NAME}-${TRIPLE}.tar.gz"
  ;;

windows)
  echo "Gathering Windows DLL dependencies..."
  if [ -d "${RELEASE_DIR}/deps" ]; then
    for dll in "${RELEASE_DIR}/deps"/*.dll; do
      [ -f "$dll" ] || continue
      base=$(basename "$dll")
      [ -f "$STAGING_DIR/$base" ] && continue
      cp -L "$dll" "$STAGING_DIR/" 2>/dev/null || true
    done
  fi
  for ort_path in "C:/Program Files/onnxruntime" "C:/Program Files (x86)/onnxruntime" "${ONNXRUNTIME_ROOT:-}"; do
    if [ -z "$ort_path" ] || [ ! -d "$ort_path/lib" ]; then
      continue
    fi
    for dll in "$ort_path/lib"/*.dll; do
      [ -f "$dll" ] || continue
      base=$(basename "$dll")
      [ -f "$STAGING_DIR/$base" ] && continue
      cp -L "$dll" "$STAGING_DIR/" 2>/dev/null || true
    done
  done

  (cd "$STAGING_DIR" && {
    7z a -tzip "../${NAME}-${TRIPLE}.zip" . >/dev/null 2>&1 ||
      zip -q -r "../${NAME}-${TRIPLE}.zip" . ||
      powershell -Command "Compress-Archive -Path '*' -DestinationPath '../${NAME}-${TRIPLE}.zip' -Force"
  })
  echo "✓ Created ${NAME}-${TRIPLE}.zip"
  ;;
esac

rm -rf "$STAGING_DIR"
echo "✓ Release package ready: ${NAME}-${TRIPLE}.$([ "$SYSTEM" = "windows" ] && echo "zip" || echo "tar.gz")"
