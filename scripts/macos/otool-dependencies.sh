#!/usr/bin/env bash
# Print the install names from `otool -L` without its display indentation or
# compatibility-version suffix. Keep this in one place so package-release.sh
# does not accidentally treat an indented @rpath or absolute path as unknown.
set -euo pipefail

macos_otool_dependencies() {
  local file="$1"
  otool -L "$file" | awk '
    NR == 1 { next }
    {
      sub(/^[[:space:]]+/, "")
      sub(/[[:space:]]+\(compatibility version .*/, "")
      if (length($0) > 0) print
    }
  '
}
