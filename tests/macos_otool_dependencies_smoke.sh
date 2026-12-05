#!/usr/bin/env bash
# Regression check for the indentation in `otool -L` output. This is portable
# so the parser contract can be checked without a macOS runner.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/basemind-otool-smoke.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/otool" <<'EOF'
#!/usr/bin/env bash
if [ "$1" = "-L" ]; then
  cat <<'OUTPUT'
/tmp/basemind:
	@rpath/libheif.1.dylib (compatibility version 1.0.0, current version 1.0.0)
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1.0.0)
  @loader_path/lib/libcodec.dylib (compatibility version 2.0.0, current version 2.1.0)
OUTPUT
fi
EOF
chmod +x "$tmp/otool"
PATH="$tmp:$PATH"
source "$repo/scripts/macos/otool-dependencies.sh"

actual="$(macos_otool_dependencies /tmp/basemind)"
expected=$(
  cat <<'EOF'
@rpath/libheif.1.dylib
/usr/lib/libSystem.B.dylib
@loader_path/lib/libcodec.dylib
EOF
)
[ "$actual" = "$expected" ] || {
  printf 'dependency parser output mismatch\nexpected:\n%s\nactual:\n%s\n' "$expected" "$actual" >&2
  exit 1
}

printf 'OK: indented otool dependency names are normalized\n'
