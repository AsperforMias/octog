// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Data-directory lease (RFC 0269 §4a).
//!
//! Two Runtime instances must not share a data directory: the SQLite file, the outbox and the
//! approval tickets assume a single writer. On startup the process claims `<data_dir>/octog.lock`;
//! the file records the owning `pid`, `boot_id` and acquisition time. A file owned by a running
//! process is a [`LeaseError::Conflict`] (exit code 3); a file whose process is gone, or an old
//! unreadable one, is stale and is taken over. The lease is released on clean shutdown, best
//! effort: a crashed process leaves a stale file behind, which is exactly the case handled here.
//!
//! The record is always written through one path: a complete temporary file, then an atomic
//! `hard_link` onto the lease path, which succeeds only when no lease exists (so a concurrent
//! reader never sees a half-written record and the loser of a concurrent start is told so). A
//! filesystem without hard links (FAT, exFAT) cannot publish a lease this way; the start is
//! refused with an I/O error rather than falling back to a rename two starters could both win.
//!
//! A stale lease is taken over by **claiming** it: `rename` moves it to a name only this start
//! uses, which the filesystem grants to exactly one starter; the moved bytes are then compared
//! with the record judged stale, and a live record that slipped in is restored and refused. Only
//! after the claim does the start retry the atomic link. After publishing, the owner re-reads and
//! confirms the record is its own; on release it removes the file only if the record still is.
//!
//! The claim itself is serialized by a **takeover guard**: an operating-system lock on
//! `octog.lock.takeover`. A stale judgement made before another starter published its fresh
//! record would otherwise rename that live record away, and a third starter could link its own
//! while the second already believes it owns the lease. Under the guard the record is re-read
//! and re-judged, so only a record that is still stale is ever claimed. The lock, not the file,
//! is the guard: the kernel releases it when the holder exits or crashes, and it is never
//! reclaimed by a path operation, so a slow or dead holder cannot be "cleaned up" into a second
//! holder. The file itself stays behind, lock-free, once every start is over.
//!
//! The check is advisory, not a lock: a pid can be reused by an unrelated process (then the start
//! is refused conservatively). The Supervisor's port probe (RFC 0269 §2) is the second,
//! independent line of defence against two instances.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use thiserror::Error;

/// Name of the lease file inside the data directory.
pub const LEASE_FILE_NAME: &str = "octog.lock";

/// How often a start re-reads the lease when the file changes underneath it before giving up;
/// also the number of attempts to obtain a held takeover guard.
const TAKEOVER_ATTEMPTS: usize = 6;

/// Pause between two attempts to obtain a held takeover guard.
const TAKEOVER_WAIT: Duration = Duration::from_millis(20);

/// Name of the takeover guard next to the lease file.
const TAKEOVER_GUARD_NAME: &str = "octog.lock.takeover";

/// A record that cannot be parsed is treated as a live lease for this long: the format is owned
/// by this crate, so a fresh unparsable file is foreign or being written by an older build, and
/// only an old one is taken over.
pub const UNPARSABLE_STALE_AFTER: Duration = Duration::from_secs(60);

/// Why the data-directory lease could not be claimed.
#[derive(Debug, Error)]
pub enum LeaseError {
    /// Another instance holds the lease; `pid` is `None` when the file names no readable owner.
    #[error("the data directory is leased by another octog instance")]
    Conflict {
        /// Process id recorded in the lease file, when it could be read.
        pid: Option<u32>,
    },
    /// The lease file could not be created, read or replaced.
    #[error("the data-directory lease could not be claimed: {source}")]
    Io {
        /// Underlying filesystem failure.
        #[from]
        source: io::Error,
    },
}

/// Lease record stored as JSON in the lease file.
#[derive(Serialize)]
struct LeaseRecord {
    pid: u32,
    boot_id: String,
    acquired_at_millis: u128,
}

/// A parsed lease record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
struct ParsedRecord {
    pid: u32,
    boot_id: String,
}

/// A claimed data-directory lease; dropping it removes the lease file.
#[derive(Debug)]
pub struct DataDirLease {
    path: PathBuf,
    pid: u32,
    boot_id: String,
}

impl DataDirLease {
    /// Claims the lease for `data_dir`, taking over a stale one. The directory is created when
    /// absent, as the composition root would do later anyway.
    pub fn acquire(data_dir: &Path, boot_id: &str) -> Result<Self, LeaseError> {
        Self::acquire_with(data_dir, boot_id, UNPARSABLE_STALE_AFTER)
    }

    fn acquire_with(
        data_dir: &Path,
        boot_id: &str,
        unparsable_stale_after: Duration,
    ) -> Result<Self, LeaseError> {
        fs::create_dir_all(data_dir)?;
        let path = data_dir.join(LEASE_FILE_NAME);
        let pid = std::process::id();
        let mine = ParsedRecord {
            pid,
            boot_id: boot_id.to_string(),
        };
        let temporary = data_dir.join(format!("{LEASE_FILE_NAME}.{pid}.{boot_id}.tmp"));
        let _ = fs::remove_file(&temporary);
        fs::write(&temporary, record(pid, boot_id))?;
        let claimed = publish_with(
            &path,
            &temporary,
            &mine,
            unparsable_stale_after,
            |from, to| fs::hard_link(from, to),
        );
        let _ = fs::remove_file(&temporary);
        claimed.map(|()| Self {
            path,
            pid,
            boot_id: boot_id.to_string(),
        })
    }

    /// Whether the lease file currently records this process as the owner.
    fn still_ours(&self) -> bool {
        matches!(
            read_record(&self.path),
            Ok(Some((_, ReadRecord::Recorded(parsed)))) if parsed == ParsedRecord {
                pid: self.pid,
                boot_id: self.boot_id.clone(),
            }
        )
    }

    /// Path of the lease file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DataDirLease {
    fn drop(&mut self) {
        // A later start may have taken the lease over; its file must survive this drop.
        if !self.still_ours() {
            return;
        }
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::debug!(error = %error, "the data-directory lease was not removed");
        }
    }
}

fn record(pid: u32, boot_id: &str) -> String {
    let acquired_at_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    serde_json::to_string(&LeaseRecord {
        pid,
        boot_id: boot_id.to_string(),
        acquired_at_millis,
    })
    .unwrap_or_else(|error| panic!("a lease record is always serializable: {error}"))
}

/// What a lease file says about its owner.
#[derive(Debug, PartialEq, Eq)]
enum ReadRecord {
    /// The file holds this record.
    Recorded(ParsedRecord),
    /// The file is not a lease record: malformed text, invalid UTF-8 or foreign content.
    Unparsable,
}

/// Publishes `temporary` as the lease at `path` through `hard_link` and confirms the record is
/// `mine`. The link operation is injected so a filesystem without hard links is testable.
fn publish_with(
    path: &Path,
    temporary: &Path,
    mine: &ParsedRecord,
    unparsable_stale_after: Duration,
    hard_link: fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), LeaseError> {
    for _ in 0..TAKEOVER_ATTEMPTS {
        match hard_link(temporary, path) {
            // The link is the atomic create: it fails when any lease exists and never exposes a
            // partial record.
            Ok(()) => return confirm(path, mine),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                // No unconditional rename here: on a filesystem that cannot create the link it is
                // exactly what lets two starters both win.
                return Err(LeaseError::Io {
                    source: io::Error::new(
                        error.kind(),
                        format!(
                            "the data directory filesystem does not support hard links \
                             ({error}); the lease cannot be published safely"
                        ),
                    ),
                });
            }
        }

        // A lease exists: every later step runs under the takeover guard, so the judgement, the
        // claim, the link and the confirmation of one starter never interleave with another's.
        // Without it a stale judgement made before a fresh record was published could rename
        // that live record away and hand the lease to a third starter.
        let _guard = TakeoverGuard::acquire(&path.with_file_name(TAKEOVER_GUARD_NAME))?;
        let Some((bytes, record)) = read_record(path)? else {
            // The lease vanished between the failed link and the read: try to create it again.
            continue;
        };
        match &record {
            ReadRecord::Recorded(owner) if process_is_running(owner.pid) => {
                return Err(LeaseError::Conflict {
                    pid: Some(owner.pid),
                });
            }
            ReadRecord::Recorded(owner) => {
                tracing::warn!(pid = owner.pid, "taking over a stale data-directory lease");
            }
            ReadRecord::Unparsable => {
                // A partly valid record (a `pid` without the other fields) still names an
                // owner: a live pid is honoured before the record's age is considered.
                if let Some(pid) = partial_pid(&bytes)
                    && process_is_running(pid)
                {
                    return Err(LeaseError::Conflict { pid: Some(pid) });
                }
                if unparsable_age(path) < unparsable_stale_after {
                    return Err(LeaseError::Conflict { pid: None });
                }
                tracing::warn!("taking over an old unreadable data-directory lease");
            }
        }
        claim_stale(path, &bytes, &mine.boot_id)?;
    }
    // The lease kept changing underneath this start: refuse rather than guess.
    Err(LeaseError::Conflict { pid: None })
}

/// Exclusive right to claim a stale lease: the operating-system lock on `octog.lock.takeover`,
/// held until dropped. A guard that stays held by another starter is a conflict (fail-closed),
/// never a bypass; a holder that exited released its lock with its process.
#[derive(Debug)]
struct TakeoverGuard {
    _file: fs::File,
}

impl TakeoverGuard {
    fn acquire(path: &Path) -> Result<Self, LeaseError> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        for _ in 0..TAKEOVER_ATTEMPTS {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(TAKEOVER_WAIT),
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Err(LeaseError::Conflict { pid: None })
    }
}

/// Moves the stale lease at `path` — whose bytes were just judged stale — to a name only this
/// start uses, and verifies that what moved is exactly those bytes. A different record means a
/// live owner published between the judgement and the claim: it is restored (unless a newer lease
/// already occupies `path`) and the start is refused. A proven-stale claim is deleted.
fn claim_stale(path: &Path, judged: &[u8], boot_id: &str) -> Result<(), LeaseError> {
    let claim = path.with_file_name(format!(
        "{LEASE_FILE_NAME}.stale-{}-{boot_id}",
        std::process::id()
    ));
    match fs::rename(path, &claim) {
        Ok(()) => {}
        // Another starter claimed the same stale record: the loop re-reads the new state.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let moved = fs::read(&claim).unwrap_or_default();
    if moved == judged {
        let _ = fs::remove_file(&claim);
        return Ok(());
    }
    let owner = serde_json::from_slice::<ParsedRecord>(&moved).ok();
    if !path.exists() {
        if let Err(error) = fs::rename(&claim, path) {
            tracing::warn!(error = %error, "a claimed lease could not be restored");
        }
    } else {
        tracing::warn!("a lease claimed during takeover was superseded; the claimed copy is left");
    }
    Err(LeaseError::Conflict {
        pid: owner.map(|owner| owner.pid),
    })
}

/// Re-reads the lease; it is `mine` or this start lost the race to a live owner.
fn confirm(path: &Path, mine: &ParsedRecord) -> Result<(), LeaseError> {
    match read_record(path)? {
        Some((_, ReadRecord::Recorded(parsed))) if &parsed == mine => Ok(()),
        Some((_, ReadRecord::Recorded(parsed))) => Err(LeaseError::Conflict {
            pid: Some(parsed.pid),
        }),
        _ => Err(LeaseError::Conflict { pid: None }),
    }
}

/// The lease file's bytes and what they say, `None` when no file exists. Content that is not a
/// record — malformed text or invalid UTF-8 — is `Unparsable`, never an I/O error; only filesystem
/// access failures propagate.
fn read_record(path: &Path) -> Result<Option<(Vec<u8>, ReadRecord)>, io::Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let record = match serde_json::from_slice::<ParsedRecord>(&bytes) {
        Ok(parsed) => ReadRecord::Recorded(parsed),
        Err(_) => ReadRecord::Unparsable,
    };
    Ok(Some((bytes, record)))
}

/// The `pid` field of a record that failed full validation, when it is a `u32`.
fn partial_pid(bytes: &[u8]) -> Option<u32> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("pid")?
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
}

/// Age of the lease file; `Duration::ZERO` when the platform reports no modification time, so an
/// undatable file counts as fresh.
fn unparsable_age(path: &Path) -> Duration {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .unwrap_or_default()
}

/// Whether `pid` names a live process (any user). A live-but-foreign process is reported as
/// running on purpose: refusing is the conservative outcome for a lease.
#[cfg(unix)]
fn process_is_running(pid: u32) -> bool {
    // `kill(pid, 0)`: ESRCH means no such process; success or EPERM means it exists.
    let raw = i32::try_from(pid).unwrap_or(i32::MAX);
    let Some(pid) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// `tasklist` is the only std-only Windows way to ask about another process.
#[cfg(windows)]
fn process_is_running(pid: u32) -> bool {
    liveness_from_query(tasklist_query(pid), pid)
}

/// Runs `tasklist /FI "PID eq N" /FO CSV /NH` with an empty environment plus the platform
/// allow-list (AGENTS.md invariant 8); `SystemRoot` locates the tool itself.
#[cfg(windows)]
fn tasklist_query(pid: u32) -> io::Result<std::process::Output> {
    let Some(system_root) = std::env::var_os("SystemRoot") else {
        return Err(io::Error::other(
            "SystemRoot is not set; tasklist cannot be located",
        ));
    };
    let program = PathBuf::from(&system_root)
        .join("System32")
        .join("tasklist.exe");
    let mut command = std::process::Command::new(program);
    command
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .env_clear();
    for name in [
        "SystemRoot",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.output()
}

/// Turns a `tasklist` query into liveness. Fail-closed: a pid counts as dead only when the
/// query succeeded and its output does not list the pid; a failed query keeps the lease.
#[cfg(windows)]
fn liveness_from_query(query: io::Result<std::process::Output>, pid: u32) -> bool {
    match query {
        Ok(output) if output.status.success() => {
            tasklist_reports_pid(&String::from_utf8_lossy(&output.stdout), pid)
        }
        Ok(output) => {
            tracing::debug!(
                status = %output.status,
                "the process liveness query failed; treating the lease owner as running"
            );
            true
        }
        Err(error) => {
            tracing::debug!(
                error = %error,
                "the process liveness query could not run; treating the lease owner as running"
            );
            true
        }
    }
}

/// Whether the CSV (`/FO CSV /NH`) output of `tasklist /FI "PID eq N"` lists `pid`. A match is a
/// data row whose second field is the pid, so the localized `INFO:` line of an empty result and
/// the data rows are told apart by shape rather than by message text.
#[cfg(windows)]
fn tasklist_reports_pid(stdout: &str, pid: u32) -> bool {
    stdout
        .lines()
        .filter_map(|line| line.split(',').nth(1))
        .any(|field| field.trim_matches('"') == pid.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT_ID: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_BOOT_ID: &str = "ffffffffffffffffffffffffffffffff";

    fn write_record(path: &Path, pid: u32, boot_id: &str) {
        fs::write(path, record(pid, boot_id)).expect("lease record");
    }

    /// A pid that has exited: spawn a short-lived child and reap it.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn helper");
        let pid = child.id();
        child.wait().expect("reap helper");
        assert!(!process_is_running(pid), "a reaped pid is not running");
        pid
    }

    #[test]
    fn lease_is_created_released_and_conflicts_with_a_live_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease = DataDirLease::acquire(dir.path(), BOOT_ID).expect("first claim");
        let path = dir.path().join(LEASE_FILE_NAME);
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("lease file")).expect("json");
        assert_eq!(value["pid"], std::process::id());
        assert_eq!(value["boot_id"], BOOT_ID);
        assert!(value["acquired_at_millis"].is_u64());

        // This process is a live owner: a second claim in the same directory conflicts.
        let error = DataDirLease::acquire(dir.path(), BOOT_ID).expect_err("second claim");
        assert!(
            matches!(error, LeaseError::Conflict { pid: Some(pid) } if pid == std::process::id()),
            "{error:?}"
        );
        assert_eq!(lease.path(), path);

        drop(lease);
        assert!(!path.exists(), "drop releases the lease");
        assert!(
            !dir.path()
                .join(format!(
                    "{LEASE_FILE_NAME}.{}.{BOOT_ID}.tmp",
                    std::process::id()
                ))
                .exists()
        );
    }

    #[test]
    fn concurrent_acquisition_admits_exactly_one_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let owners = race_acquirers(dir.path(), 8);
        assert_eq!(owners, 1, "exactly one acquirer owns the lease");
    }

    #[test]
    fn concurrent_takeover_of_one_stale_record_admits_exactly_one_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_record(&dir.path().join(LEASE_FILE_NAME), dead_pid(), OTHER_BOOT_ID);
        let owners = race_acquirers(dir.path(), 8);
        assert_eq!(owners, 1, "exactly one acquirer takes the stale lease over");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("data dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                // The guard file outlives every start; only its lock is held and released.
                name.contains("stale") || name.ends_with(".tmp")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "claims and temporaries are cleaned up: {leftovers:?}"
        );
    }

    /// How long a winner waits for the other acquirers to give up before releasing anyway.
    const GIVE_UP_TIMEOUT: Duration = Duration::from_secs(30);

    /// Starts `count` acquirers at a barrier; returns how many obtained the lease.
    ///
    /// The winner holds the lease until every other acquirer has answered. A fixed pause
    /// instead let a slow loser — one still waiting on the takeover guard, or on a slow
    /// liveness query — outlive the winner's hold and take the released lease legitimately,
    /// which the test then misreported as two owners.
    fn race_acquirers(root: &Path, count: usize) -> usize {
        let start = std::sync::Arc::new(std::sync::Barrier::new(count));
        let given_up =
            std::sync::Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
        let handles: Vec<_> = (0..count)
            .map(|index| {
                let root = root.to_path_buf();
                let start = start.clone();
                let given_up = given_up.clone();
                std::thread::spawn(move || {
                    let boot_id = format!("{index:032x}");
                    start.wait();
                    let claimed = DataDirLease::acquire(&root, &boot_id);
                    if claimed.is_err() {
                        let (losers, signal) = &*given_up;
                        *losers.lock().expect("losers") += 1;
                        signal.notify_all();
                    } else {
                        // Hold the lease until every other acquirer has given up.
                        let (losers, signal) = &*given_up;
                        let mut losers = losers.lock().expect("losers");
                        let deadline = std::time::Instant::now() + GIVE_UP_TIMEOUT;
                        while *losers < count - 1 {
                            let remaining =
                                deadline.saturating_duration_since(std::time::Instant::now());
                            if remaining.is_zero() {
                                break;
                            }
                            let (waited, _) =
                                signal.wait_timeout(losers, remaining).expect("losers");
                            losers = waited;
                        }
                    }
                    match claimed {
                        Ok(_) => true,
                        Err(LeaseError::Conflict { .. }) => false,
                        Err(error) => {
                            panic!("a loser must be told about the conflict, got {error:?}")
                        }
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("acquirer thread"))
            .filter(|won| *won)
            .count()
    }

    #[test]
    fn a_held_takeover_guard_is_honoured_and_released_with_its_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard_path = dir.path().join(TAKEOVER_GUARD_NAME);
        let held = TakeoverGuard::acquire(&guard_path).expect("first guard");
        let refused =
            TakeoverGuard::acquire(&guard_path).expect_err("a held guard is never bypassed");
        assert!(
            matches!(refused, LeaseError::Conflict { pid: None }),
            "{refused:?}"
        );
        assert!(guard_path.exists(), "the guard file survives the refusal");
        drop(held);
        let again = TakeoverGuard::acquire(&guard_path).expect("released on drop");
        drop(again);

        // A holder that exited — crashed or not — released its lock with its process: nothing
        // is left to reclaim, so no start can mistake a live holder for a dead one.
        let marker = dir.path().join("helper-held");
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--ignored",
                "bootstrap::data_dir_lease::tests::lease_guard_helper_child",
                "--nocapture",
            ])
            .env("OCTOG_LEASE_GUARD_HELPER_PATH", &guard_path)
            .env("OCTOG_LEASE_GUARD_HELPER_MARKER", &marker)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run the helper");
        assert!(status.success(), "the helper held the guard: {status}");
        assert!(
            marker.exists(),
            "the helper acquired the guard before exiting"
        );
        let after_exit = TakeoverGuard::acquire(&guard_path)
            .expect("the lock of an exited holder is released by the operating system");
        drop(after_exit);
    }

    /// Child of `a_held_takeover_guard_is_honoured_and_released_with_its_process`: acquires the
    /// guard at the path the parent names and exits, so the parent observes the release.
    /// Ignored by default: on its own it has nothing to hold and would pass vacuously, so only
    /// the parent runs it, with `--ignored`.
    #[test]
    #[ignore = "spawned only by a_held_takeover_guard_is_honoured_and_released_with_its_process"]
    fn lease_guard_helper_child() {
        let Some(path) = std::env::var_os("OCTOG_LEASE_GUARD_HELPER_PATH") else {
            // Selected by a bare `--ignored` run: nothing to hold. The parent detects a skipped
            // child through the marker it expects afterwards.
            return;
        };
        let guard =
            TakeoverGuard::acquire(Path::new(&path)).expect("the helper obtains a free guard");
        let marker = std::env::var_os("OCTOG_LEASE_GUARD_HELPER_MARKER").expect("marker path");
        fs::write(Path::new(&marker), b"held").expect("marker");
        drop(guard);
    }

    #[test]
    fn a_claimed_live_record_is_restored_and_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        // The judgement saw a dead owner, but a live record took the path before the claim.
        let judged = record(dead_pid(), OTHER_BOOT_ID).into_bytes();
        write_record(&path, std::process::id(), OTHER_BOOT_ID);
        let error = claim_stale(&path, &judged, BOOT_ID).expect_err("a live record is refused");
        assert!(
            matches!(error, LeaseError::Conflict { pid: Some(pid) } if pid == std::process::id()),
            "{error:?}"
        );
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("restored")).expect("json");
        assert_eq!(
            value["pid"],
            std::process::id(),
            "the live record is back in place"
        );
        assert!(
            !dir.path()
                .join(format!(
                    "{LEASE_FILE_NAME}.stale-{}-{BOOT_ID}",
                    std::process::id()
                ))
                .exists()
        );
    }

    #[test]
    fn a_claimed_stale_record_is_deleted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        let dead = dead_pid();
        write_record(&path, dead, OTHER_BOOT_ID);
        let judged = fs::read(&path).expect("judged bytes");
        claim_stale(&path, &judged, BOOT_ID).expect("the stale record is claimed");
        assert!(!path.exists());
        assert!(
            !dir.path()
                .join(format!(
                    "{LEASE_FILE_NAME}.stale-{}-{BOOT_ID}",
                    std::process::id()
                ))
                .exists()
        );
    }

    #[test]
    fn drop_does_not_remove_a_lease_taken_over_by_another_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        let lease = DataDirLease::acquire(dir.path(), BOOT_ID).expect("first claim");
        // A later start took the lease over. One process cannot host two starts, so the foreign
        // owner is modelled by its boot identity.
        write_record(&path, std::process::id(), OTHER_BOOT_ID);
        drop(lease);
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("lease file")).expect("json");
        assert_eq!(
            value["boot_id"], OTHER_BOOT_ID,
            "the foreign lease survives"
        );
        fs::remove_file(&path).expect("clean up");
    }

    #[test]
    fn a_fresh_unparsable_record_is_a_conflict_and_an_old_one_is_taken_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        fs::write(&path, "not a lease").expect("malformed lease");
        let error = DataDirLease::acquire(dir.path(), BOOT_ID).expect_err("fresh malformed");
        assert!(
            matches!(error, LeaseError::Conflict { pid: None }),
            "{error:?}"
        );
        assert_eq!(fs::read_to_string(&path).expect("unchanged"), "not a lease");

        let lease = DataDirLease::acquire_with(dir.path(), BOOT_ID, Duration::ZERO)
            .expect("an old malformed record is stale");
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("lease file")).expect("json");
        assert_eq!(value["boot_id"], BOOT_ID);
        drop(lease);
        assert!(!path.exists());
    }

    /// A record missing `boot_id` is unparsable, but its live `pid` is still honoured even
    /// when the record is old enough to be taken over.
    #[test]
    fn a_partly_valid_record_with_a_live_pid_is_a_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        fs::write(&path, format!("{{\"pid\":{}}}", std::process::id())).expect("partial lease");
        let error = DataDirLease::acquire_with(dir.path(), BOOT_ID, Duration::ZERO)
            .expect_err("the live pid must be honoured");
        assert!(
            matches!(
                error,
                LeaseError::Conflict {
                    pid: Some(pid)
                } if pid == std::process::id()
            ),
            "{error:?}"
        );
        assert!(path.is_file(), "the record is left in place");
    }

    #[test]
    fn invalid_utf8_content_is_malformed_not_an_io_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        let mut bytes = record(std::process::id(), BOOT_ID).into_bytes();
        bytes.push(0xFF);
        fs::write(&path, &bytes).expect("invalid utf-8 lease");
        assert_eq!(
            read_record(&path).expect("reading never fails on content"),
            Some((bytes.clone(), ReadRecord::Unparsable))
        );
        let error = DataDirLease::acquire(dir.path(), BOOT_ID).expect_err("fresh malformed bytes");
        assert!(
            matches!(error, LeaseError::Conflict { pid: None }),
            "{error:?}"
        );
        let lease = DataDirLease::acquire_with(dir.path(), BOOT_ID, Duration::ZERO)
            .expect("old malformed bytes are stale");
        drop(lease);
        assert!(!path.exists());
    }

    #[test]
    fn stale_lease_of_a_dead_process_is_taken_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        assert!(
            process_is_running(std::process::id()),
            "this process is running"
        );
        // A live process owned by another user / session: `kill(pid, 0)` answers EPERM, not ESRCH.
        #[cfg(unix)]
        assert!(process_is_running(1), "pid 1 is always running");
        write_record(&path, dead_pid(), OTHER_BOOT_ID);
        let lease = DataDirLease::acquire(dir.path(), BOOT_ID).expect("stale is replaced");
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("lease file")).expect("json");
        assert_eq!(value["boot_id"], BOOT_ID);
        drop(lease);
        assert!(!path.exists());
    }

    #[test]
    fn a_filesystem_without_hard_links_cannot_publish_a_lease() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LEASE_FILE_NAME);
        let temporary = dir.path().join("octog.lock.tmp");
        fs::write(&temporary, record(std::process::id(), BOOT_ID)).expect("temporary record");
        let mine = ParsedRecord {
            pid: std::process::id(),
            boot_id: BOOT_ID.to_string(),
        };
        let unsupported = |_: &Path, _: &Path| Err(io::Error::other("Operation not supported"));
        let error = publish_with(
            &path,
            &temporary,
            &mine,
            UNPARSABLE_STALE_AFTER,
            unsupported,
        )
        .expect_err("no link, no lease");
        let LeaseError::Io { source } = &error else {
            panic!("expected an I/O refusal, got {error:?}");
        };
        assert!(
            source.to_string().contains("does not support hard links"),
            "{source}"
        );
        assert!(!path.exists(), "nothing may be published without the link");
        assert!(
            temporary.exists(),
            "the temporary record is not renamed into place"
        );
    }

    #[cfg(windows)]
    #[test]
    fn tasklist_output_is_judged_by_row_shape_not_by_message_text() {
        let running = "\"octog.exe\",\"4321\",\"Console\",\"1\",\"12,345 K\"\r\n";
        assert!(tasklist_reports_pid(running, 4321));
        assert!(!tasklist_reports_pid(running, 432));
        assert!(!tasklist_reports_pid(running, 321));
        // An empty answer: the `INFO:` line is localized and never names a pid.
        for info in [
            "INFO: No tasks are running which match the specified criteria.\r\n",
            "INFO: Aucune t\u{00e2}che ne correspond aux crit\u{00e8}res sp\u{00e9}cifi\u{00e9}s.\r\n",
            "INFO: Es werden keine Aufgaben ausgef\u{00fc}hrt.\r\n",
        ] {
            assert!(!tasklist_reports_pid(info, 4321), "{info:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_liveness_query_keeps_the_lease() {
        use std::os::windows::process::ExitStatusExt;

        let absent = std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: b"INFO: No tasks are running which match the specified criteria.\r\n".to_vec(),
            stderr: Vec::new(),
        };
        assert!(
            !liveness_from_query(Ok(absent), 4321),
            "a successful empty answer proves the pid is gone"
        );
        let failed = std::process::Output {
            status: std::process::ExitStatus::from_raw(1),
            stdout: Vec::new(),
            stderr: b"ERROR: Invalid query".to_vec(),
        };
        assert!(
            liveness_from_query(Ok(failed), 4321),
            "a failed query is fail-closed"
        );
        assert!(
            liveness_from_query(Err(io::Error::other("not started")), 4321),
            "a query that could not run is fail-closed"
        );
    }
}
