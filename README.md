# sandbox — the estate sandbox facility

Content with scripts in it is normal. This tool exists so that work on the
operator's own messy real-world code proceeds **inside containment** instead
of being refused because the content can execute.

It does three things:

1. **Stage** content copy-only (nothing is executed, ever) with a sha256
   manifest of every file.
2. **Verify** a staged tree byte-for-byte against its manifest.
3. **Run** commands against a *writable scratch copy* of the staged tree —
   the staged original stays pristine — inside the strongest containment
   layer this machine can actually establish, with a scrubbed environment
   and a wall-clock timeout. Every run reports exactly which layer was
   active and what it does and does not isolate. No silent downgrades:
   if network isolation was not established, the run log header says
   `NETWORK: NOT ISOLATED`.

Pure Rust, std-only (SHA-256 is implemented in `src/sha256.rs` and
cross-checked against the system `sha256sum`). No dependencies.

## Usage

```
sandbox stage <source-path> <name>     # copy-only stage + MANIFEST.sha256 + STAGE.json
sandbox verify <name>                  # re-hash vs manifest; OK/MISMATCH/MISSING per file
sandbox run [--timeout SECS] <name> -- <command> [args...]
sandbox list                           # staged trees, totals, manifest status
```

Layout (all under `~/workspace/sandbox/`):

```
staging/<name>/     staged trees (pristine) + MANIFEST.sha256 + STAGE.json
scratch/<run-id>/   per-run writable copy (work/) and chroot root (rootfs/)
runs/<run-id>.log   per-run log: header (layer + claims), payload output, exit footer
```

`stage` refuses to stage over an existing name. `run` refuses to run
against a staged tree that fails verification. Run exit codes: the
payload's own code; `124` on timeout.

### Timeout design

The payload is wrapped in GNU `timeout` *inside* the layer — that is the
primary kill (exit 124 after the budget, `-k 2` hard kill 2s later). An
outer watchdog in `sandbox` itself (budget + 10s) kills only its direct
child if the layer wrapper wedges. Process-group kill
(`kill -KILL -<pgid>`) is deliberately **not** used: on this VM it
reliably kills the caller's whole process tree (reproduced with a bare
`setsid` + `sleep`; see BUILD-RECEIPT.md).

## Containment layers (probed at every run, first that works wins)

| # | Layer | Mechanism | Network | FS |
|---|-------|-----------|---------|----|
| a | `bwrap` | bubblewrap `--unshare-net --unshare-pid`, scratch bound rw, system dirs ro | isolated | confined |
| b | `unshare+chroot` | `unshare -n -r -m -p -f`, chroot with scratch bound at `/work`, `/usr` bound read-only | isolated | confined |
| c | env-only | scrubbed env + cwd = scratch | **NOT ISOLATED** | **NOT CONFINED** |

**On this VM, layer (b) is the active layer.** Layer (a) cannot be
established here: bubblewrap 0.9.0 fails to configure loopback in a new
net namespace (`bwrap: loopback: Failed RTM_NEWADDR`). The probe detects
this at run time and falls through — the log header names the layer that
actually ran.

## Claims and their evidence state

| Claim | State | Evidence |
|-------|-------|----------|
| Staging executes nothing; it copies and hashes only | PROVEN | acceptance: executable fixtures staged, no side-effect files appeared in the staged tree |
| Manifest hashes are correct sha256 | PROVEN | cross-checked vs system `sha256sum` on 100 KB random data (identical digest); unit tests vs FIPS vectors |
| `verify` detects tampering and names the file | PROVEN | acceptance: modified staged file → `MISMATCH data.txt`, exit non-zero |
| Runs write only into scratch; staged original stays pristine | PROVEN | acceptance (i): write landed in scratch; `verify` still OK after the run |
| Parent environment does not leak into runs | PROVEN | acceptance (ii): marker env var absent inside |
| Network is isolated under the active layer (b) | PROVEN | acceptance (iii): connect to 1.1.1.1/443 failed inside; header said `NETWORK: ISOLATED` |
| Payload is killed at the timeout and the log records it | PROVEN | acceptance (iv): `sleep 30` with `--timeout 2` → exit 124, `TIMEOUT` in log, ~2s wall |
| Layer (a) bwrap works on this VM | **DISPROVEN** | probe + manual runs: loopback setup fails (bubblewrap 0.9.0) |
| Layer (c) env-only behaves as labelled | UNKNOWN | never selected on this VM (layer (b) always wins the probe); its header honesty is by construction |
| Symlinks stage/verify faithfully | PROVEN | manual check: symlink staged as a link, `verify` OK |
| Payload cannot *read* host process state | **NOT CLAIMED** | the chroot binds the host `/proc` (a fresh proc mount is blocked on this VM), so same-uid host process info is readable inside. Writes to the host filesystem are confined; host `/proc` reads are a known limitation, stated here rather than hidden. |
| Payload runs as root inside its user namespace | fact | uid 0 in-namespace maps to the operator's unprivileged uid on the host |

## Tests

```
cargo test --offline          # 9 unit tests (sha256 vectors, manifest, json, stamps)
bash tests/acceptance.sh      # 16 end-to-end checks, synthetic fixtures only
```
