#!/bin/bash
# sandbox acceptance pass — synthetic fixtures ONLY.
# Exercises stage/verify/run/list against the four required scenarios:
#   (i)   payload writes land in scratch; staged original stays pristine
#   (ii)  parent env vars are absent inside the run
#   (iii) network connect fails iff the active layer claims isolation;
#         otherwise the run header must honestly say NOT ISOLATED
#   (iv)  a payload that sleeps past the timeout is killed, log says TIMEOUT
# Plus: stage-over-existing refusal and tamper detection.
set -u

SBX="$(cd "$(dirname "$0")/.." && pwd)/target/release/sandbox"
ACC="$(cd "$(dirname "$0")/.." && pwd)/.acceptance"
rm -rf "$ACC"
export HOME="$ACC/home"
BASE="$HOME/workspace/sandbox"
mkdir -p "$BASE" "$ACC/fixture-src/sub"

PASS=0; FAIL=0
check() { # check <label> <0=pass>
  if [ "$2" -eq 0 ]; then echo "PASS: $1"; PASS=$((PASS+1));
  else echo "FAIL: $1"; FAIL=$((FAIL+1)); fi
}

# ---- fixtures -------------------------------------------------------------
cat > "$ACC/fixture-src/write.sh" <<'EOF'
#!/bin/bash
echo payload-data > out.txt
echo wrote-out
EOF
cat > "$ACC/fixture-src/net.sh" <<'EOF'
#!/bin/bash
if timeout 4 bash -c 'echo > /dev/tcp/1.1.1.1/443' 2>/dev/null; then
  echo NET_OK > net-result.txt
else
  echo NET_FAIL > net-result.txt
fi
EOF
echo "static-content" > "$ACC/fixture-src/data.txt"
echo "nested" > "$ACC/fixture-src/sub/nested.txt"
chmod +x "$ACC/fixture-src/write.sh" "$ACC/fixture-src/net.sh"

latest_scratch() { ls -d "$BASE"/scratch/"$1"-*/work 2>/dev/null | sort | tail -1; }
latest_log()     { ls    "$BASE"/runs/"$1"-*.log    2>/dev/null | sort | tail -1; }

# ---- stage ----------------------------------------------------------------
"$SBX" stage "$ACC/fixture-src" fix1 >/dev/null; check "stage fix1" $?
"$SBX" stage "$ACC/fixture-src" fix1 >/dev/null 2>&1
[ $? -ne 0 ]; check "stage over existing name refused" $?
"$SBX" verify fix1 >/dev/null; check "verify fix1 clean" $?
"$SBX" list | grep -q "fix1: 4 files"; check "list shows fix1 totals" $?

# ---- (i) write lands in scratch, original pristine ------------------------
"$SBX" run fix1 -- /bin/bash write.sh >/dev/null; check "run write.sh exits 0" $?
S="$(latest_scratch fix1)"
[ -f "$S/out.txt" ] && grep -q payload-data "$S/out.txt"
check "write landed in scratch" $?
[ ! -f "$BASE/staging/fix1/out.txt" ]; check "no write in staged tree" $?
"$SBX" verify fix1 >/dev/null; check "staged original still verifies after run" $?

# ---- (ii) env scrub --------------------------------------------------------
export SANDBOX_LEAK_MARKER="topsecret123"
"$SBX" run fix1 -- /usr/bin/printenv SANDBOX_LEAK_MARKER >/dev/null 2>&1
L="$(latest_log fix1)"
! grep -q "topsecret123" "$L"; check "parent env var absent inside run" $?
unset SANDBOX_LEAK_MARKER

# ---- (iii) network ----------------------------------------------------------
"$SBX" run fix1 -- /bin/bash net.sh >/dev/null; check "run net.sh exits 0" $?
S="$(latest_scratch fix1)"; L="$(latest_log fix1)"
if grep -q "NETWORK: ISOLATED" "$L"; then
  grep -q NET_FAIL "$S/net-result.txt"
  check "isolated layer: external connect failed" $?
else
  grep -q "NETWORK: NOT ISOLATED" "$L"
  check "non-isolating layer: header honestly says NOT ISOLATED" $?
fi

# ---- (iv) timeout ------------------------------------------------------------
T0=$(date +%s)
"$SBX" run --timeout 2 fix1 -- /bin/sleep 30 >/dev/null 2>&1
RC=$?
T1=$(date +%s)
[ "$RC" -eq 124 ]; check "timeout run exits 124" $?
L="$(latest_log fix1)"
grep -q "TIMEOUT" "$L"; check "log records TIMEOUT" $?
[ $((T1-T0)) -lt 15 ]; check "sleeper actually killed promptly ($((T1-T0))s)" $?

# ---- tamper detection ---------------------------------------------------------
"$SBX" stage "$ACC/fixture-src" fix2 >/dev/null
echo "tampered" >> "$BASE/staging/fix2/data.txt"
"$SBX" verify fix2 >/dev/null 2>&1
[ $? -ne 0 ]; check "tampered staged file fails verify" $?
"$SBX" verify fix2 2>/dev/null | grep -q "MISMATCH data.txt"
check "verify names the mismatched file" $?

echo "---"
echo "acceptance: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
