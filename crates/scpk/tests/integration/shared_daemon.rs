//! One warm compile daemon shared by the integration tests that don't test the daemon or the
//! worker itself, so they don't each start a cold worker JVM.
//!
//! Sharing works across processes (nextest runs every test in its own process): every test
//! points `SCPK_DAEMON_DIR` at the same short directory per checkout, and the daemon's own
//! start lock makes the first client start it and the others connect (see
//! `parallel_cold_starts_share_one_daemon`). Nothing stops it explicitly: it exits after
//! `IDLE_SECS` without compiles. A daemon left by an earlier run is reused if it serves the
//! same scpk binary, worker jar and JDK (the daemon key); after a rebuild the new binary gets a
//! new key and the old daemon idles out.
//!
//! `SCPK_TEST_SHARED_DAEMON=0` turns sharing off: every test then starts its own worker.

#![allow(dead_code)]

use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// How long the shared daemon outlives the last compile.
const IDLE_SECS: &str = "45";

/// Heap limit shared across test compile daemons and non-daemon workers so they converge on one
/// Leyden AOT cache key instead of minting separate `.aot` files.
pub const HEAP: &str = "768m";

/// Whether tests use the shared daemon.
pub fn enabled() -> bool {
    scpk_jvm::daemon::SUPPORTED && std::env::var_os("SCPK_TEST_SHARED_DAEMON").is_none_or(|v| v != "0")
}

/// The shared daemon directory: short enough for socket paths wherever the checkout is, and
/// one per checkout (its `CARGO_TARGET_TMPDIR`), so worktrees don't stop each other's.
pub fn dir() -> PathBuf {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    env!("CARGO_TARGET_TMPDIR").hash(&mut h);
    Path::new("/tmp").join(format!("scpk-it-{:08x}", h.finish() as u32))
}

/// Environment for a command that should use the shared daemon (or no daemon, when sharing is
/// off). Apply after the defaults: it overrides `SCPK_NO_DAEMON`.
pub fn env() -> Vec<(&'static str, OsString)> {
    let aot_dir = crate::test_cache::aot_dir().into_os_string();
    if !enabled() {
        return vec![("SCPK_NO_DAEMON", "1".into()), ("SCPK_WORKER_HEAP", HEAP.into()), ("SCPK_AOT_DIR", aot_dir)];
    }
    let dir = dir().into_os_string();
    let mut env = vec![
        ("SCPK_NO_DAEMON", "0".into()),
        ("SCPK_DAEMON_DIR", dir.clone()),
        // Never the user's own `/tmp/scpk-<uid>`.
        ("SCPK_DAEMON_FALLBACK_DIR", dir),
        ("SCPK_DAEMON_IDLE_SECS", IDLE_SECS.into()),
        ("SCPK_DAEMON_HEAP", HEAP.into()),
        ("SCPK_WORKER_HEAP", HEAP.into()),
        ("SCPK_AOT_DIR", aot_dir),
    ];
    // The worker jar's path is part of the daemon key (and of compile fingerprints): spell it
    // the same way in every test (an `scpk` that looks for the jar itself may spell it
    // differently and get a second daemon). Not canonicalized: sbt links it into its cache.
    if let Ok(jar) = scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker) {
        env.push(("SCPK_WORKER_JAR", jar.into_os_string()));
    }
    env
}
