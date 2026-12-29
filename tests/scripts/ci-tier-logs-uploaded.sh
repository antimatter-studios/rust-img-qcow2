#!/usr/bin/env bash
#
# ci-tier-logs-uploaded.sh — EVERY UPLOAD WAITS THROUGH RUST-FS-CORE, AND
# EVERY JOB THAT RUNS A TIER KEEPS ITS LOG.
#
# Each tier writes its whole run to tmp/logs/<tier>.log and prints one
# verdict naming it. On a CI runner that log goes away with the runner unless
# it is uploaded, and then a failing run names a file nobody can open while a
# passing run throws away its evidence.
#
# Every upload also goes through rust-fs-core's waiting upload-artifact
# action (rust-fs-core#680, criterion 6 of #687): a direct
# `actions/upload-artifact` step has no bounded wait for the artifact service,
# so a brief refusal loses a job whose tests passed. The shared action keeps
# each caller's own `if-no-files-found` and failure rules.
#
# The check refuses a job that runs a tier and has no upload, an upload that
# does not run on `if: always()`, one that uploads the wrong path, one that
# hides a failure with `continue-on-error: true`, and any direct
# `actions/upload-artifact` use in any workflow.
#
#   bash tests/scripts/ci-tier-logs-uploaded.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORKFLOW="$REPO/.github/workflows/ci.yml"
fails=0
ok()   { echo "ok $*"; }
fail() { echo "not ok $*" >&2; fails=$(( fails + 1 )); }

command -v python3 >/dev/null \
    || { echo "not ok python3 is required" >&2; exit 1; }
python3 -c 'import yaml' 2>/dev/null \
    || { echo "not ok python3's yaml module is required (pip install pyyaml)" >&2; exit 1; }

work="$(mktemp -d "${TMPDIR:-/tmp}/tier-logs-check.XXXXXX")"
trap 'rm -rf "$work"' EXIT

# check WORKFLOW -> prints one line per violation, exits 1 if there is any,
# 0 if none.
check() {
    python3 - "$1" <<'PY'
import re, sys, yaml

CORE = "antimatter-studios/rust-fs-core/.github/actions/upload-artifact@"
TIER = re.compile(r"(?:^|[\s;&|])\S*scripts/tier\.sh(?:\s|$)")

def runs_a_tier(steps):
    for s in steps:
        for line in str(s.get("run", "")).splitlines():
            line = line.strip()
            if line and not line.startswith("#") and TIER.search(line):
                return True
    return False

def truthy(value):
    return value is True or str(value).strip().lower() in ("true", "yes", "1")

doc = yaml.safe_load(open(sys.argv[1])) or {}
violations = []
for name, job in (doc.get("jobs") or {}).items():
    steps = (job or {}).get("steps") or []
    for s in steps:
        uses = str(s.get("uses", ""))
        if "upload-artifact" in uses and not uses.startswith(CORE):
            violations.append(f"job {name} uploads directly: {uses}")
    if not runs_a_tier(steps):
        continue
    kept = False
    for s in steps:
        uses = str(s.get("uses", ""))
        if not uses.startswith(CORE):
            continue
        cond = str(s.get("if", "")).replace("${{", "").replace("}}", "").strip()
        w = s.get("with") or {}
        paths = str(w.get("path", "")).split()
        path_ok = any(p.rstrip("/") == "tmp/logs" or p.rstrip("/").endswith("/tmp/logs")
                      for p in paths)
        if (cond == "always()" and path_ok
                and not truthy(s.get("continue-on-error", False))):
            kept = True
    if not kept:
        violations.append(f"job {name} runs a tier and keeps no logs")

for v in violations:
    print(v)
sys.exit(1 if violations else 0)
PY
}

# --- The real workflows. ----------------------------------------------------
tier_jobs="$(python3 - "$WORKFLOW" <<'PY'
import re, sys, yaml
TIER = re.compile(r"(?:^|[\s;&|])\S*scripts/tier\.sh(?:\s|$)")
jobs = (yaml.safe_load(open(sys.argv[1])) or {}).get("jobs") or {}
count = 0
for job in jobs.values():
    steps = (job or {}).get("steps") or []
    found = False
    for s in steps:
        for line in str(s.get("run", "")).splitlines():
            line = line.strip()
            if line and not line.startswith("#") and TIER.search(line):
                found = True
    if found:
        count += 1
print(count)
PY
)"
if [ "${tier_jobs:-0}" -ge 7 ]; then
    ok "ci.yml has $tier_jobs jobs that run a tier"
else
    fail "ci.yml has at least seven jobs that run a tier (found ${tier_jobs:-0}) -- the scan finds nothing to check"
fi

shopt -s nullglob
workflows=("$REPO"/.github/workflows/*.yml "$REPO"/.github/workflows/*.yaml)
[[ ${#workflows[@]} -gt 0 ]] || fail "no workflows under .github/workflows"

real_violations=""
for wf in "${workflows[@]}"; do
    if ! out="$(check "$wf")"; then
        real_violations="$real_violations$(basename "$wf"): $out"$'\n'
    fi
done
if [ -z "$real_violations" ]; then
    ok "every upload waits through rust-fs-core and every tier job keeps tmp/logs/ with if: always()"
else
    fail "upload/log-retention violations:"$'\n'"$real_violations"
fi

# --- The check refuses what it exists to refuse. ----------------------------
write() {
    cat > "$work/$1.yml" <<EOF
on: pull_request
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: bash ../rust-fs-core/scripts/tier.sh debug debug 10 100 -- cargo test
$2
EOF
}

write none ''
write direct '      - uses: actions/upload-artifact@v4
        if: always()
        with:
          path: tmp/logs/'
write on-success '      - uses: antimatter-studios/rust-fs-core/.github/actions/upload-artifact@latest
        with:
          path: tmp/logs/'
write expression '      - uses: antimatter-studios/rust-fs-core/.github/actions/upload-artifact@latest
        if: ${{ success() }}
        with:
          path: tmp/logs/'
write wrong-path '      - uses: antimatter-studios/rust-fs-core/.github/actions/upload-artifact@latest
        if: always()
        with:
          path: fixtures.tar.gz'
write continue-on-error '      - uses: antimatter-studios/rust-fs-core/.github/actions/upload-artifact@latest
        if: always()
        continue-on-error: true
        with:
          path: tmp/logs/'
write good '      - uses: antimatter-studios/rust-fs-core/.github/actions/upload-artifact@latest
        if: ${{ always() }}
        with:
          name: tier-logs-test
          path: tmp/logs/
          if-no-files-found: warn
          retention-days: 7'

for shape in none direct on-success expression wrong-path continue-on-error; do
    if check "$work/$shape.yml" >/dev/null; then
        fail "a job whose upload is '$shape' is refused"
    else
        ok "a job whose upload is '$shape' is refused"
    fi
done
if check "$work/good.yml" >/dev/null; then
    ok "a job uploading tmp/logs/ through the waiting action with if: always() is accepted"
else
    fail "a job uploading tmp/logs/ through the waiting action with if: always() is accepted"
fi

cat > "$work/direct-fuzz.yml" <<'EOF'
on: schedule
jobs:
  fuzz:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/upload-artifact@v4
        with:
          path: fuzz/artifacts/
EOF
if check "$work/direct-fuzz.yml" >/dev/null; then
    fail "a direct actions/upload-artifact use outside a tier job is refused"
else
    ok "a direct actions/upload-artifact use outside a tier job is refused"
fi

if [ "$fails" -gt 0 ]; then
    echo "FAIL  $fails upload/log-retention violation(s)" >&2
    exit 1
fi
echo "PASS  every upload waits through rust-fs-core and every tier job keeps its log"
