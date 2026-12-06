# BUILD RECEIPT — sandbox v0.1.0

Built 2026-12-05 on the estate VM, per the operator's order: "you fucking
code the sandbox" — sandboxing as a working facility, not a document and
not a reason to refuse work on the operator's own code.

## What was built

- `~/workspace/sandbox/target/release/sandbox` — release binary (644,144 bytes)
- `~/workspace/sandbox/src/main.rs` — stage / verify / run / list
- `~/workspace/sandbox/src/sha256.rs` — std-only SHA-256 (FIPS 180-4)
- `~/workspace/sandbox/tests/acceptance.sh` — end-to-end acceptance pass
- `~/workspace/sandbox/README.md` — usage + claims with evidence states
- Dependencies: **none** (std-only). Target dir: `~/workspace/sandbox/target`
  (never /tmp). Nothing committed or written outside `~/workspace/sandbox/`.

## Commands and exit codes

| Command | Exit |
|---------|------|
| `cargo build --release --offline` | 0 |
| `cargo test --offline` | 0 — 9 passed, 0 failed |
| `bash tests/acceptance.sh` | 0 — **16 passed, 0 failed** |
| `sha256sum` cross-check on 100 KB random file vs `sandbox stage` manifest | digests identical |

Acceptance checks (synthetic fixtures only; Pypeline/GreenPAK content was
NOT touched in this lane): stage, stage-over-existing refusal, verify
clean, list totals, write-lands-in-scratch, no-write-in-staged-tree,
staged-original-verifies-after-run, parent-env-absent, net.sh runs,
isolated-connect-fails, timeout exit 124, TIMEOUT in log, prompt kill
(2s), tamper fails verify, verify names the file.

## Containment layer proven on this VM: (b) unshare+chroot

Probe evidence gathered before and during the build:

- `bwrap --unshare-net ...` → **fails**: `bwrap: loopback: Failed
  RTM_NEWADDR: No child processes` (bubblewrap 0.9.0), with and without
  `--proc`, under `setsid` too. Layer (a) DISPROVEN on this VM.
- `bwrap` without net unshare works, but claims no network isolation, so
  it is not used as a silent substitute.
- `unshare -n -r` → fresh net namespace, only `lo` (down). External TCP
  connect to 1.1.1.1/443 fails (exit 1), ping fails (exit 2). Network
  isolation PROVEN.
- `unshare -n -r -m -p -f` + chroot: fresh `proc` mount is blocked
  (masked parent /proc) → host `/proc` is rbind-mounted instead (read
  exposure documented in README). `mknod` is blocked → `/dev/null`,
  `/dev/zero`, `/dev/urandom` are file-bind-mounted. Merged-usr layout:
  only `/usr` is bound (read-only remount), `bin`/`lib`/`lib64` are
  symlinks inside the rootfs. Scratch binds at `/work`; payload writes
  verified to land in scratch only.
- Sample run log header (acceptance timeout run):

  ```
  layer: unshare+chroot (user+mount+net+pid namespaces)
  NETWORK: ISOLATED
  FS: CONFINED (scratch only, writable; system tree read-only)
  ENV: SCRUBBED (env -i + PATH + HOME only)
  TIMEOUT: 2s
  === TIMEOUT: payload killed after 2s ===
  ```

## Defects found and fixed during the build

1. **`kill -KILL -<pgid>` is unsafe on this VM.** The first timeout
   design used setsid + process-group kill. It killed the caller's
   entire process tree — reproduced twice, including with a bare
   `setsid /bin/sleep 25 &` + `/bin/kill -KILL -<pgid>` in a plain shell
   (the shell died; `/bin/kill` is a stock procps ELF, root cause in the
   runtime environment is UNKNOWN). Redesign: GNU `timeout` wraps the
   payload *inside* the layer (primary kill, exit 124); the outer
   watchdog kills only the direct child. Acceptance (iv) passes on the
   new design.
2. **Run-ID collision.** Run IDs used a 1-second-resolution stamp; fast
   successive runs overwrote each other's logs/scratch. Fixed with a
   pid suffix; four runs now produce four distinct logs.
3. **`json_str` colon-space parsing** — failed on the tool's own
   STAGE.json format; fixed and covered by a unit test.

## Claims left UNKNOWN

- Layer (c) env-only end-to-end behaviour — never selected here (layer
  (b) always wins the probe); labelling honesty is by construction.
- Root cause of the group-kill tree death (above).
- Host `/proc` read exposure inside the chroot is a documented
  limitation, not a claim.
