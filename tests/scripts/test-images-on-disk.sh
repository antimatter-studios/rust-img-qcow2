#!/usr/bin/env bash
# Disk images in the tests stay on disk.
#
# Using memory is fine; holding a whole image in it is waste, and libtest
# multiplies it by every test running at once. A test holds what it is
# working on -- a structure, a cluster, a mebibyte -- and reads, compares and
# builds images as files (tests/common/mod.rs: write_pattern,
# first_difference, file_difference, read_region, FileCopy; and rust-fs-core's
# test_support::FileVolume). This refuses the in-memory forms coming back, in
# every tracked Rust file under tests/:
#
#   - a whole file read into memory: `fs::read(`, `.read_to_end(`. Read a
#     region with read_region, compare with file_difference or FileCopy.
#   - a device over memory: a type implementing BlockRead or BlockDevice.
#     Only the wrappers listed in WRAPPERS below may, each over a file and
#     holding no image. A new one is added there, with what it wraps.
#   - the salvage conformance set's Vec form: `impl Driver for`,
#     `Damaged::new(`. Use SourceDriver, run_sources and Overlay.
#   - the explorer's in-memory device, `Bytes(`: the gate walks files.
#   - a vec of a mebibyte or more spelled out: `vec![x; 1024 * 1024]`,
#     `vec![x; 1 << 20]`.
#
# Comment lines are not code and are not read.
#
#   bash tests/scripts/test-images-on-disk.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# path:Type, for each test type allowed to implement BlockRead/BlockDevice.
WRAPPERS=(
    # Forwards to a FileDevice, counting what passes through.
    'tests/synthetic.rs:CountingWrites'
    # Forwards to a FileDevice, counting the saves and not making them.
    'tests/common/unsynced.rs:Unsynced'
    # A fixture file whose reads fail over unreadable extents.
    'tests/salvage.rs:Image'
    # A corpus file with the bytes a mutation changed laid over it.
    'tests/fuzz_decoders.rs:Mutated'
)

fail() { echo "FAIL  $*" >&2; exit 1; }

FORBIDDEN='fs::read\(|\.read_to_end\(|impl[[:space:]]+Driver[[:space:]]+for[[:space:]]|Damaged::new\(|(^|[^[:alnum:]_])Bytes\(|vec!\[[^]]*;[^]]*(1024[[:space:]]*\*[[:space:]]*1024|<<[[:space:]]*(2[0-9]|3[0-9]))'
DEVICE='impl([[:space:]]|<).*Block(Read|Device)[[:space:]]+for[[:space:]]+([[:alnum:]_]+)'

# Every refused line in the work tree at <root>, as path:line:text.
scan() {
    local root="$1" allowed
    allowed="$(printf '%s\n' "${WRAPPERS[@]}")"
    {
        git -C "$root" grep -nE -e "$FORBIDDEN" -- 'tests/*.rs' || true
        git -C "$root" grep -nE -e "$DEVICE" -- 'tests/*.rs' |
            while IFS= read -r hit; do
                path="${hit%%:*}"
                type="$(sed -E "s/.*$DEVICE.*/\\3/" <<<"$hit")"
                grep -qxF "$path:$type" <<<"$allowed" || printf '%s\n' "$hit"
            done
    } | awk -F: '{ text = $0; sub(/^[^:]*:[^:]*:/, "", text) } text !~ /^[[:space:]]*\/\// { print }' |
        sort -u
}

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/images-on-disk.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

# --- 1. The scan recognises every form it refuses. ------------------------
#
# Without this a pattern that matched nothing -- a typo, a grep that reads
# the classes differently -- would pass the real tree having checked nothing.
git -C "$SANDBOX" init -q
mkdir -p "$SANDBOX/tests/common" "$SANDBOX/src"
cat > "$SANDBOX/tests/bad.rs" <<'EOF'
let image = std::fs::read(&path).unwrap();
file.read_to_end(&mut all).unwrap();
struct Mem(Vec<u8>);
impl BlockRead for Mem {
impl fs_core::BlockDevice for Mem {}
impl Driver for Mine {
let case = Damaged::new("bad", bytes, Evidence::BrokenWalk);
let dev = Arc::new(Bytes(image));
let big = vec![0u8; 64 * 1024 * 1024];
let big = vec![0u8; 1 << 20];
EOF
cat > "$SANDBOX/tests/common/mod.rs" <<'EOF'
impl<T: Send> BlockRead for Held<T> {
EOF
cat > "$SANDBOX/tests/synthetic.rs" <<'EOF'
// A comment may say std::fs::read( and Bytes( and impl BlockRead for Mem.
impl fs_core::BlockRead for CountingWrites {
let text = std::fs::read_to_string(&path).unwrap();
let names = std::fs::read_dir(&dir).unwrap();
let buf = vec![0u8; 4096];
let chunk = vec![0u8; CHUNK];
let n = MyBytes(3);
EOF
# Outside tests/, and untracked, are not this guard's.
printf 'let image = std::fs::read(&path);\n' > "$SANDBOX/src/lib.rs"
printf 'let image = std::fs::read(&path);\n' > "$SANDBOX/tests/untracked.rs"
git -C "$SANDBOX" add tests/bad.rs tests/common/mod.rs tests/synthetic.rs src/lib.rs

found="$(scan "$SANDBOX")"
expect=(
    "tests/bad.rs:1:"
    "tests/bad.rs:2:"
    "tests/bad.rs:4:"
    "tests/bad.rs:5:"
    "tests/bad.rs:6:"
    "tests/bad.rs:7:"
    "tests/bad.rs:8:"
    "tests/bad.rs:9:"
    "tests/bad.rs:10:"
    "tests/common/mod.rs:1:"
)
for e in "${expect[@]}"; do
    grep -qF "$e" <<<"$found" || fail "the scan missed $e:"$'\n'"$found"
done
count="$(grep -c . <<<"$found")"
[[ "$count" -eq ${#expect[@]} ]] ||
    fail "the scan found $count lines, expected ${#expect[@]}:"$'\n'"$found"

# --- 2. Every listed wrapper still exists. --------------------------------
#
# A stale entry would let a new type of the same name in that file through.
for w in "${WRAPPERS[@]}"; do
    path="${w%%:*}"
    type="${w#*:}"
    git -C "$REPO" grep -qE "impl([[:space:]]|<).*Block(Read|Device)[[:space:]]+for[[:space:]]+$type([^[:alnum:]_]|$)" -- "$path" ||
        fail "WRAPPERS lists $w, which implements no BlockRead or BlockDevice: remove it"
done

# --- 3. The repository's tests hold no image in memory. -------------------
found="$(scan "$REPO")"
if [[ -n "$found" ]]; then
    echo "FAIL  these hold a disk image in memory; keep it on disk (see this script's header):" >&2
    printf '%s\n' "$found" >&2
    exit 1
fi

echo "PASS  no test holds a disk image in memory"
