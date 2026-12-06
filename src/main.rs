//! sandbox — the estate sandbox facility.
//!
//! Stage messy real-world content (scripts and all) copy-only with a sha256
//! manifest, verify it byte-for-byte, and run commands against a writable
//! scratch copy inside the strongest containment layer this machine can
//! actually establish — reported honestly, never silently downgraded.

mod sha256;

use sha256::Sha256;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------- paths

fn base_dir() -> PathBuf {
    let home = env::var_os("HOME").expect("HOME must be set");
    PathBuf::from(home).join("workspace").join("sandbox")
}

fn staging_dir(name: &str) -> PathBuf {
    base_dir().join("staging").join(name)
}

fn runs_dir() -> PathBuf {
    base_dir().join("runs")
}

fn scratch_root() -> PathBuf {
    base_dir().join("scratch")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.starts_with('.')
}

// ---------------------------------------------------------------- time

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format unix seconds as YYYYMMDD-HHMMSS in UTC (std-only civil conversion).
fn stamp(unix: u64) -> String {
    let days = (unix / 86400) as i64;
    let secs = unix % 86400;
    let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        y, m, d, hh, mm, ss
    )
}

// ---------------------------------------------------------------- hashing

fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(sha256::to_hex(&h.finalize()))
}

// ---------------------------------------------------------------- manifest

#[derive(Debug, Clone, PartialEq)]
enum Entry {
    File(String),      // sha256 hex
    Link(String),      // symlink target
    Dir,               // directory (structure only)
}

type Manifest = BTreeMap<String, Entry>;

fn manifest_line(rel: &str, e: &Entry) -> String {
    match e {
        Entry::File(h) => format!("F {} {}", h, rel),
        Entry::Link(t) => format!("L {} {}", t, rel),
        Entry::Dir => format!("D - {}", rel),
    }
}

fn parse_manifest(text: &str) -> Result<Manifest, String> {
    let mut m = Manifest::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, ' ');
        let kind = parts.next().ok_or("bad manifest line")?;
        let val = parts.next().ok_or("bad manifest line")?;
        let rel = parts.next().ok_or("bad manifest line")?;
        let e = match kind {
            "F" => Entry::File(val.to_string()),
            "L" => Entry::Link(val.to_string()),
            "D" => Entry::Dir,
            _ => return Err(format!("unknown manifest entry kind: {}", kind)),
        };
        m.insert(rel.to_string(), e);
    }
    Ok(m)
}

fn is_meta(rel: &str) -> bool {
    rel == "MANIFEST.sha256" || rel == "STAGE.json"
}

/// Walk a tree and build its manifest. Paths are relative, `/`-separated.
fn build_manifest(root: &Path) -> std::io::Result<Manifest> {
    let mut m = Manifest::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for ent in fs::read_dir(&dir)? {
            let ent = ent?;
            let path = ent.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if is_meta(&rel) {
                continue;
            }
            let md = fs::symlink_metadata(&path)?;
            let ft = md.file_type();
            if ft.is_symlink() {
                let target = fs::read_link(&path)?;
                m.insert(rel, Entry::Link(target.to_string_lossy().into_owned()));
            } else if ft.is_dir() {
                m.insert(rel, Entry::Dir);
                stack.push(path);
            } else if ft.is_file() {
                m.insert(rel, Entry::File(hash_file(&path)?));
            }
        }
    }
    Ok(m)
}

fn manifest_totals(m: &Manifest, root: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    for (rel, e) in m {
        if let Entry::File(_) = e {
            files += 1;
            if let Ok(md) = fs::metadata(root.join(rel)) {
                bytes += md.len();
            }
        }
    }
    (files, bytes)
}

// ---------------------------------------------------------------- copy

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    let ft = md.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)?;
        #[cfg(not(unix))]
        fs::copy(src, dst)?;
    } else if ft.is_dir() {
        fs::create_dir_all(dst)?;
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            copy_tree(&ent.path(), &dst.join(ent.file_name()))?;
        }
    } else if ft.is_file() {
        fs::copy(src, dst)?;
        fs::set_permissions(dst, md.permissions())?;
    }
    Ok(())
}

// ---------------------------------------------------------------- json

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Extract a `"key": number` value from the flat STAGE.json we write.
fn json_num(text: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{}\":", key);
    let start = text.find(&pat)? + pat.len();
    let rest = text[start..].trim_start();
    let mut end = 0;
    for (i, c) in rest.char_indices() {
        if c.is_ascii_digit() {
            end = i + 1;
        } else {
            break;
        }
    }
    rest[..end].parse().ok()
}

fn json_str(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{}\":", key);
    let start = text.find(&pat)? + pat.len();
    let rest = text[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                let n = chars.next()?;
                out.push(match n {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    _ => n,
                });
            }
            c => out.push(c),
        }
    }
    None
}

// ---------------------------------------------------------------- stage

fn cmd_stage(source: &str, name: &str) -> i32 {
    if !valid_name(name) {
        eprintln!("error: invalid name {:?} (allowed: [A-Za-z0-9._-], not dot-led)", name);
        return 2;
    }
    let src = PathBuf::from(source);
    if !src.exists() && fs::symlink_metadata(&src).is_err() {
        eprintln!("error: source does not exist: {}", source);
        return 2;
    }
    let dst = staging_dir(name);
    if dst.exists() {
        eprintln!(
            "error: staging name {:?} already exists at {} — refusing to stage over it",
            name,
            dst.display()
        );
        return 2;
    }
    if let Err(e) = fs::create_dir_all(&dst) {
        eprintln!("error: cannot create {}: {}", dst.display(), e);
        return 1;
    }
    let result = (|| -> std::io::Result<(u64, u64)> {
        if src.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            let fname = src
                .file_name()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad source"))?;
            copy_tree(&src, &dst.join(fname))?;
        }
        let manifest = build_manifest(&dst)?;
        let mut text = String::new();
        for (rel, e) in &manifest {
            text.push_str(&manifest_line(rel, e));
            text.push('\n');
        }
        fs::write(dst.join("MANIFEST.sha256"), &text)?;
        let (files, bytes) = manifest_totals(&manifest, &dst);
        let stage = format!(
            "{{\n  \"name\": \"{}\",\n  \"source\": \"{}\",\n  \"staged_at_unix\": {},\n  \"staged_at\": \"{}\",\n  \"files\": {},\n  \"bytes\": {}\n}}\n",
            json_escape(name),
            json_escape(&src.to_string_lossy()),
            unix_now(),
            stamp(unix_now()),
            files,
            bytes
        );
        fs::write(dst.join("STAGE.json"), stage)?;
        Ok((files, bytes))
    })();
    match result {
        Ok((files, bytes)) => {
            println!(
                "STAGED {} <- {} ({} files, {} bytes)",
                name, source, files, bytes
            );
            println!("manifest: {}", dst.join("MANIFEST.sha256").display());
            0
        }
        Err(e) => {
            eprintln!("error: staging failed: {}", e);
            let _ = fs::remove_dir_all(&dst);
            1
        }
    }
}

// ---------------------------------------------------------------- verify

struct VerifyReport {
    ok: u64,
    mismatch: Vec<String>,
    missing: Vec<String>,
    extra: Vec<String>,
}

fn verify_tree(root: &Path) -> Result<VerifyReport, String> {
    let text = fs::read_to_string(root.join("MANIFEST.sha256"))
        .map_err(|e| format!("cannot read manifest: {}", e))?;
    let expected = parse_manifest(&text)?;
    let actual = build_manifest(root).map_err(|e| format!("cannot walk tree: {}", e))?;
    let mut rep = VerifyReport {
        ok: 0,
        mismatch: Vec::new(),
        missing: Vec::new(),
        extra: Vec::new(),
    };
    for (rel, e) in &expected {
        match actual.get(rel) {
            None => rep.missing.push(rel.clone()),
            Some(a) if a == e => rep.ok += 1,
            Some(_) => rep.mismatch.push(rel.clone()),
        }
    }
    for rel in actual.keys() {
        if !expected.contains_key(rel) {
            rep.extra.push(rel.clone());
        }
    }
    Ok(rep)
}

fn cmd_verify(name: &str) -> i32 {
    let root = staging_dir(name);
    if !root.is_dir() {
        eprintln!("error: no staged tree named {:?}", name);
        return 2;
    }
    match verify_tree(&root) {
        Ok(rep) => {
            let text = fs::read_to_string(root.join("MANIFEST.sha256")).unwrap_or_default();
            let expected = parse_manifest(&text).unwrap_or_default();
            for rel in expected.keys() {
                if rep.mismatch.contains(rel) {
                    println!("MISMATCH {}", rel);
                } else if rep.missing.contains(rel) {
                    println!("MISSING {}", rel);
                } else {
                    println!("OK {}", rel);
                }
            }
            for rel in &rep.extra {
                println!("EXTRA {}", rel);
            }
            if rep.mismatch.is_empty() && rep.missing.is_empty() {
                println!("VERIFY {}: OK ({} entries)", name, rep.ok);
                0
            } else {
                println!(
                    "VERIFY {}: FAILED ({} mismatch, {} missing, {} ok)",
                    name,
                    rep.mismatch.len(),
                    rep.missing.len(),
                    rep.ok
                );
                1
            }
        }
        Err(e) => {
            eprintln!("error: {}", e);
            1
        }
    }
}

// ---------------------------------------------------------------- list

fn cmd_list() -> i32 {
    let dir = base_dir().join("staging");
    if !dir.is_dir() {
        println!("(nothing staged)");
        return 0;
    }
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for ent in rd.flatten() {
            if ent.path().is_dir() {
                names.push(ent.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    if names.is_empty() {
        println!("(nothing staged)");
        return 0;
    }
    for name in &names {
        let root = dir.join(name);
        let stage_text = fs::read_to_string(root.join("STAGE.json")).unwrap_or_default();
        let files = json_num(&stage_text, "files").unwrap_or(0);
        let bytes = json_num(&stage_text, "bytes").unwrap_or(0);
        let status = match verify_tree(&root) {
            Ok(rep) if rep.mismatch.is_empty() && rep.missing.is_empty() => "manifest OK".to_string(),
            Ok(rep) => format!(
                "manifest FAILED ({} mismatch, {} missing)",
                rep.mismatch.len(),
                rep.missing.len()
            ),
            Err(e) => format!("manifest ERROR ({})", e),
        };
        println!("{}: {} files, {} bytes, {}", name, files, bytes, status);
    }
    0
}

// ---------------------------------------------------------------- run

#[derive(Debug, Clone, Copy, PartialEq)]
enum Layer {
    BwrapFull,
    UnshareChroot,
    EnvOnly,
}

impl Layer {
    fn label(&self) -> &'static str {
        match self {
            Layer::BwrapFull => "bwrap (net+pid namespaces, fs binds)",
            Layer::UnshareChroot => "unshare+chroot (user+mount+net+pid namespaces)",
            Layer::EnvOnly => "none (env scrub + cwd confinement only)",
        }
    }
    fn network_isolated(&self) -> bool {
        matches!(self, Layer::BwrapFull | Layer::UnshareChroot)
    }
    fn fs_confined(&self) -> bool {
        matches!(self, Layer::BwrapFull | Layer::UnshareChroot)
    }
}

fn probe_ok(mut cmd: Command) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            // Bounded probe: 10s is generous for namespace setup.
            let start = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return status.success(),
                    Ok(None) => {
                        if start.elapsed() > Duration::from_secs(10) {
                            let _ = child.kill();
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => return false,
                }
            }
        }
        Err(_) => false,
    }
}

fn probe_bwrap() -> bool {
    let mut c = Command::new("bwrap");
    c.args([
        "--unshare-net",
        "--unshare-pid",
        "--ro-bind", "/usr", "/usr",
        "--ro-bind", "/lib64", "/lib64",
        "--symlink", "usr/bin", "/bin",
        "--symlink", "usr/lib", "/lib",
        "--proc", "/proc",
        "--dev", "/dev",
        "--", "/bin/true",
    ]);
    probe_ok(c)
}

/// Write the chroot setup script for the unshare layer. Returns its path.
/// Layout under `run_dir`:
///   rootfs/           — the chroot root (binds assembled inside the ns)
///   work/             — the writable scratch copy, bound at rootfs/work
///   setup.sh          — runs under unshare, assembles + chroots + execs "$@"
fn write_unshare_setup(run_dir: &Path) -> std::io::Result<PathBuf> {
    let script = r#"#!/bin/bash
# sandbox unshare-layer setup: runs INSIDE unshare -n -r -m -p -f.
# $1 = rootfs dir, $2 = work dir, rest = payload command.
set -u
R="$1"; W="$2"; shift 2
mkdir -p "$R/usr" "$R/proc" "$R/dev" "$R/work" "$R/tmp" "$R/etc" || exit 11
mount --rbind /usr "$R/usr" || exit 12
mount -o remount,bind,ro "$R/usr" 2>/dev/null || true
ln -sfn usr/bin "$R/bin"
ln -sfn usr/lib "$R/lib"
ln -sfn usr/lib64 "$R/lib64"
mount --bind "$W" "$R/work" || exit 13
mount --rbind /proc "$R/proc" || exit 14
mount -t tmpfs tmpfs "$R/dev" || exit 15
for d in null zero urandom; do
  touch "$R/dev/$d" 2>/dev/null || true
  mount --bind "/dev/$d" "$R/dev/$d" 2>/dev/null || true
done
exec chroot "$R" /usr/bin/env -i PATH=/usr/bin:/bin HOME=/work \
  /bin/bash -c 'cd /work && exec "$@"' _ "$@"
"#;
    let path = run_dir.join("setup.sh");
    fs::write(&path, script)?;
    let mut perms = fs::metadata(&path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms)?;
    Ok(path)
}

fn probe_unshare() -> bool {
    let probe_dir = base_dir()
        .join(".probe")
        .join(format!("probe-{}", std::process::id()));
    let rootfs = probe_dir.join("rootfs");
    let work = probe_dir.join("work");
    let ok = (|| -> std::io::Result<bool> {
        fs::create_dir_all(&rootfs)?;
        fs::create_dir_all(&work)?;
        let setup = write_unshare_setup(&probe_dir)?;
        let mut c = Command::new("unshare");
        c.args(["-n", "-r", "-m", "-p", "-f"])
            .arg("/bin/bash")
            .arg(&setup)
            .arg(&rootfs)
            .arg(&work)
            .args(["/bin/true"]);
        Ok(probe_ok(c))
    })()
    .unwrap_or(false);
    let _ = fs::remove_dir_all(&probe_dir);
    ok
}

fn select_layer() -> Layer {
    if probe_bwrap() {
        Layer::BwrapFull
    } else if probe_unshare() {
        Layer::UnshareChroot
    } else {
        Layer::EnvOnly
    }
}

enum RunOutcome {
    Exited(i32),
    /// The outer watchdog fired: the layer wrapper itself wedged and the
    /// direct child was killed. (The in-layer GNU timeout is the primary
    /// payload kill and fires first in any normal timeout.)
    OuterTimeout,
    SpawnError(String),
}

fn run_with_timeout(mut cmd: Command, deadline: Duration, log: &mut fs::File) -> RunOutcome {
    cmd.stdin(Stdio::null());
    match log.try_clone() {
        Ok(l2) => {
            cmd.stdout(Stdio::from(l2));
        }
        Err(e) => return RunOutcome::SpawnError(format!("log clone: {}", e)),
    }
    match log.try_clone() {
        Ok(l2) => {
            cmd.stderr(Stdio::from(l2));
        }
        Err(e) => return RunOutcome::SpawnError(format!("log clone: {}", e)),
    }
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return RunOutcome::SpawnError(e.to_string()),
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return RunOutcome::Exited(status.code().unwrap_or(-1));
            }
            Ok(None) => {
                if start.elapsed() >= deadline {
                    // Direct-child kill ONLY. Group kill (`kill -KILL -<pgid>`)
                    // is deliberately not used: on this VM it reliably takes
                    // down the caller's whole process tree (reproduced with a
                    // bare setsid+sleep; see BUILD-RECEIPT.md).
                    let _ = child.kill();
                    let _ = child.wait();
                    return RunOutcome::OuterTimeout;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return RunOutcome::SpawnError(e.to_string()),
        }
    }
}

fn cmd_run(name: &str, timeout_secs: u64, payload: &[String]) -> i32 {
    if payload.is_empty() {
        eprintln!("error: run needs a command after --");
        return 2;
    }
    let staged = staging_dir(name);
    if !staged.is_dir() {
        eprintln!("error: no staged tree named {:?}", name);
        return 2;
    }
    // Pristine staged trees only: refuse to run against a dirty original.
    match verify_tree(&staged) {
        Ok(rep) if rep.mismatch.is_empty() && rep.missing.is_empty() => {}
        Ok(rep) => {
            eprintln!(
                "error: staged tree {:?} fails verification ({} mismatch, {} missing) — refusing to run",
                name,
                rep.mismatch.len(),
                rep.missing.len()
            );
            return 1;
        }
        Err(e) => {
            eprintln!("error: cannot verify staged tree: {}", e);
            return 1;
        }
    }

    let ts = stamp(unix_now());
    // Pid suffix: the stamp alone has 1s resolution and fast successive
    // runs would collide on log + scratch names.
    let run_id = format!("{}-{}-{}", name, ts, std::process::id());
    let run_dir = scratch_root().join(&run_id);
    let work = run_dir.join("work");
    if let Err(e) = fs::create_dir_all(&work) {
        eprintln!("error: cannot create scratch: {}", e);
        return 1;
    }
    // Writable scratch copy of the payload tree (metadata files excluded:
    // they describe the staged original, not the payload).
    let copy_res = (|| -> std::io::Result<()> {
        for ent in fs::read_dir(&staged)? {
            let ent = ent?;
            let fname = ent.file_name().to_string_lossy().into_owned();
            if fname == "MANIFEST.sha256" || fname == "STAGE.json" {
                continue;
            }
            copy_tree(&ent.path(), &work.join(&fname))?;
        }
        Ok(())
    })();
    if let Err(e) = copy_res {
        eprintln!("error: scratch copy failed: {}", e);
        return 1;
    }

    let layer = select_layer();

    if let Err(e) = fs::create_dir_all(runs_dir()) {
        eprintln!("error: cannot create runs dir: {}", e);
        return 1;
    }
    let log_path = runs_dir().join(format!("{}.log", run_id));
    let mut log = match fs::File::create(&log_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: cannot create log: {}", e);
            return 1;
        }
    };
    let header = format!(
        "=== sandbox run ===\nname: {}\nstarted: {} (unix {})\nlayer: {}\nNETWORK: {}\nFS: {}\nENV: SCRUBBED (env -i + PATH + HOME only)\nTIMEOUT: {}s\nscratch: {}\nstaged original: PRISTINE (payload runs on a scratch copy)\ncommand: {}\n=== output ===\n",
        name,
        ts,
        unix_now(),
        layer.label(),
        if layer.network_isolated() { "ISOLATED" } else { "NOT ISOLATED" },
        if layer.fs_confined() {
            "CONFINED (scratch only, writable; system tree read-only)"
        } else {
            "NOT CONFINED (cwd is scratch; host paths reachable)"
        },
        timeout_secs,
        work.display(),
        payload.join(" "),
    );
    let _ = log.write_all(header.as_bytes());
    let _ = log.flush();

    // The payload is wrapped in GNU timeout INSIDE the layer: it is the
    // primary, reliable kill (exit 124). The outer watchdog in
    // run_with_timeout is only a backstop for a wedged layer wrapper.
    let timed_payload: Vec<String> = {
        let mut v = vec![
            "timeout".to_string(),
            "-k".to_string(),
            "2".to_string(),
            timeout_secs.to_string(),
        ];
        v.extend(payload.iter().cloned());
        v
    };

    let mut cmd = match layer {
        Layer::BwrapFull => Command::new("bwrap"),
        Layer::UnshareChroot => Command::new("unshare"),
        Layer::EnvOnly => Command::new("timeout"),
    };
    match layer {
        Layer::BwrapFull => {
            cmd.args([
                "--unshare-net",
                "--unshare-pid",
                "--ro-bind", "/usr", "/usr",
                "--ro-bind", "/lib64", "/lib64",
                "--symlink", "usr/bin", "/bin",
                "--symlink", "usr/lib", "/lib",
                "--proc", "/proc",
                "--dev", "/dev",
                "--bind",
            ]);
            cmd.arg(&work).arg(&work);
            cmd.arg("--chdir").arg(&work);
            cmd.args(["--clearenv", "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "HOME"]);
            cmd.arg(&work);
            cmd.arg("--");
            cmd.args(&timed_payload);
        }
        Layer::UnshareChroot => {
            let rootfs = run_dir.join("rootfs");
            if let Err(e) = fs::create_dir_all(&rootfs) {
                eprintln!("error: cannot create rootfs: {}", e);
                return 1;
            }
            let setup = match write_unshare_setup(&run_dir) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: cannot write setup script: {}", e);
                    return 1;
                }
            };
            cmd.args(["-n", "-r", "-m", "-p", "-f"])
                .arg("/bin/bash")
                .arg(&setup)
                .arg(&rootfs)
                .arg(&work)
                .args(&timed_payload);
        }
        Layer::EnvOnly => {
            cmd.args(&timed_payload[1..]); // already Command("timeout")
            cmd.current_dir(&work)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &work);
        }
    }

    let started = Instant::now();
    let outcome = run_with_timeout(
        cmd,
        Duration::from_secs(timeout_secs + 10),
        &mut log,
    );
    let elapsed = started.elapsed();
    let timed_out = match &outcome {
        // GNU timeout's 124 counts as a timeout only if the run actually
        // lasted ~the full budget (a payload can exit 124 on its own).
        RunOutcome::Exited(124) => elapsed + Duration::from_millis(500) >= Duration::from_secs(timeout_secs),
        RunOutcome::OuterTimeout => true,
        _ => false,
    };
    let (footer, code) = match outcome {
        RunOutcome::Exited(_) if timed_out => (
            format!("\n=== TIMEOUT: payload killed after {}s ===\n", timeout_secs),
            124,
        ),
        RunOutcome::Exited(c) => (format!("\n=== exit: {} ===\n", c), c),
        RunOutcome::OuterTimeout => (
            format!(
                "\n=== TIMEOUT: layer wrapper wedged; killed after {}s (outer watchdog) ===\n",
                timeout_secs + 10
            ),
            124,
        ),
        RunOutcome::SpawnError(e) => (format!("\n=== spawn error: {} ===\n", e), 1),
    };
    let _ = log.write_all(footer.as_bytes());
    println!(
        "RUN {} layer={} {} -> exit {}",
        run_id,
        layer.label(),
        if layer.network_isolated() {
            "NETWORK: ISOLATED"
        } else {
            "NETWORK: NOT ISOLATED"
        },
        code
    );
    println!("log: {}", log_path.display());
    println!("scratch: {}", work.display());
    code
}

// ---------------------------------------------------------------- main

fn usage() -> i32 {
    eprintln!(
        "usage:\n  sandbox stage <source-path> <name>\n  sandbox verify <name>\n  sandbox run [--timeout SECS] <name> -- <command> [args...]\n  sandbox list"
    );
    2
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        std::process::exit(usage());
    }
    let code = match args[0].as_str() {
        "stage" => {
            if args.len() == 3 {
                cmd_stage(&args[1], &args[2])
            } else {
                usage()
            }
        }
        "verify" => {
            if args.len() == 2 {
                cmd_verify(&args[1])
            } else {
                usage()
            }
        }
        "list" => {
            if args.len() == 1 {
                cmd_list()
            } else {
                usage()
            }
        }
        "run" => {
            let mut timeout = 60u64;
            let mut rest: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--timeout" && i + 1 < args.len() {
                    timeout = args[i + 1].parse().unwrap_or(60);
                    i += 2;
                } else {
                    rest.push(args[i].clone());
                    i += 1;
                }
            }
            if let Some(sep) = rest.iter().position(|a| a == "--") {
                if sep >= 1 {
                    let name = rest[0].clone();
                    let payload: Vec<String> = rest[sep + 1..].to_vec();
                    cmd_run(&name, timeout, &payload)
                } else {
                    usage()
                }
            } else {
                usage()
            }
        }
        _ => usage(),
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_epoch() {
        assert_eq!(stamp(0), "19700101-000000");
    }

    #[test]
    fn stamp_known() {
        // 2026-12-05T06:00:00Z
        assert_eq!(stamp(1796450400), "20261205-060000");
    }

    #[test]
    fn manifest_roundtrip() {
        let mut m = Manifest::new();
        m.insert("a/b.txt".into(), Entry::File("ab12".into()));
        m.insert("link".into(), Entry::Link("../x".into()));
        m.insert("dir".into(), Entry::Dir);
        let text: String = m
            .iter()
            .map(|(r, e)| manifest_line(r, e) + "\n")
            .collect();
        let back = parse_manifest(&text).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn json_helpers() {
        assert_eq!(json_escape("a\"b\\c"), "a\\\"b\\\\c");
        let stage = "{\"files\": 42, \"bytes\": 1007, \"name\": \"x\"}";
        assert_eq!(json_num(stage, "files"), Some(42));
        assert_eq!(json_num(stage, "bytes"), Some(1007));
        assert_eq!(json_str(stage, "name"), Some("x".to_string()));
    }

    #[test]
    fn name_validation() {
        assert!(valid_name("greenpak-v1"));
        assert!(!valid_name("../evil"));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(""));
    }
}
