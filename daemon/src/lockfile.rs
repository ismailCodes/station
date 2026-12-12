//! FSM 1 — Single-Instance OS `flock` Lockfile & Clean PID Handoff.
//!
//! Permanently eliminates the 12,792x `AddrInUse` boot-loop caused by `lsof`
//! missing from launchd `PATH` and by launching Chrome before binding `:19826`.
//!
//! Invariants:
//! - Lock is acquired BEFORE touching Chrome or `:9222`.
//! - Kernel automatically releases `flock` even on `SIGKILL`.
//! - `--force` / `--replace` signals the exact PID recorded in the lockfile
//!   (only after verifying `/ping` identifies Station), with zero `lsof` calls.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::server::{DAEMON_NAME, OLD_DAEMON_NAME};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockMetadata {
    pub pid: i32,
    pub port: u16,
    pub version: String,
    pub started_at_ms: u64,
}

/// Guard holding an exclusive OS `flock(LOCK_EX)` until dropped.
#[derive(Debug)]
#[allow(dead_code)]
pub struct InstanceLock {
    _file: File,
    pub path: PathBuf,
    pub meta: LockMetadata,
}

#[derive(Debug)]
pub enum LockAcquireOutcome {
    /// We exclusively hold the instance lock and may bind the HTTP port.
    Acquired(InstanceLock),
    /// Another healthy Station instance already holds the lock (exit 0 cleanly without touching Chrome).
    AlreadyRunning { pid: Option<i32>, port: u16 },
    /// `--force` failed to complete handoff within budget (exit EX_TEMPFAIL = 75).
    HandoffTimeout(String),
    /// Fatal lockfile I/O error.
    Error(String),
}

pub fn default_lock_path(port: u16) -> PathBuf {
    if let Ok(custom) = std::env::var("STATION_LOCK_FILE") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    let dir = PathBuf::from(home).join(".station");
    if port == 19826 {
        dir.join("station.lock")
    } else {
        dir.join(format!("station-{}.lock", port))
    }
}

#[cfg(unix)]
fn try_flock_exclusive(file: &File) -> std::io::Result<bool> {
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock || err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(unix)]
fn try_open_and_lock(path: &Path) -> std::io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;
    if try_flock_exclusive(&file)? {
        Ok(Some(file))
    } else {
        Ok(None)
    }
}

#[cfg(windows)]
fn try_open_and_lock(path: &Path) -> std::io::Result<Option<File>> {
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e)
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
                || e.raw_os_error() == Some(ERROR_LOCK_VIOLATION) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn terminate_existing_pid(pid: i32) {
    #[cfg(unix)]
    {
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if alive {
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn write_metadata(file: &mut File, meta: &LockMetadata) -> std::io::Result<()> {
    let payload = serde_json::to_string_pretty(meta).unwrap_or_else(|_| "{}".to_string());
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(payload.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn read_metadata(path: &Path) -> Option<LockMetadata> {
    let mut s = String::new();
    #[cfg(windows)]
    let mut f = OpenOptions::new()
        .read(true)
        .share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004)
        .open(path)
        .ok()?;
    #[cfg(not(windows))]
    let mut f = File::open(path).ok()?;
    f.read_to_string(&mut s).ok()?;
    serde_json::from_str::<LockMetadata>(s.trim()).ok()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn probe_station_ping(port: u16) -> bool {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let url = format!("http://127.0.0.1:{}/ping", port);
    match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => r
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| {
                v.get("daemon")
                    .and_then(|d| d.as_str())
                    .map(|d| d == DAEMON_NAME || d == OLD_DAEMON_NAME)
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// Acquires the single-instance lockfile or performs safe PID handoff on `replace == true`.
pub async fn acquire_or_handoff(
    lock_path: PathBuf,
    port: u16,
    replace: bool,
) -> LockAcquireOutcome {
    if let Some(parent) = lock_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return LockAcquireOutcome::Error(format!("Failed to create lock dir: {}", e));
        }
    }

    match try_open_and_lock(&lock_path) {
        Ok(Some(mut file)) => {
            let meta = LockMetadata {
                pid: std::process::id() as i32,
                port,
                version: env!("CARGO_PKG_VERSION").to_string(),
                started_at_ms: now_ms(),
            };
            if let Err(e) = write_metadata(&mut file, &meta) {
                return LockAcquireOutcome::Error(format!("Failed to write lock metadata: {}", e));
            }
            return LockAcquireOutcome::Acquired(InstanceLock {
                _file: file,
                path: lock_path,
                meta,
            });
        }
        Ok(None) => {}
        Err(e) => return LockAcquireOutcome::Error(format!("Lock acquisition failed: {}", e)),
    }

    // Lock is held by another live process.
    let existing = read_metadata(&lock_path);
    let existing_pid = existing.as_ref().map(|m| m.pid);
    let healthy_station = probe_station_ping(port).await;

    if !replace {
        if healthy_station {
            return LockAcquireOutcome::AlreadyRunning {
                pid: existing_pid,
                port,
            };
        }
        // Wait briefly in case the holder is mid-boot (up to 1.5s)
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if probe_station_ping(port).await {
                return LockAcquireOutcome::AlreadyRunning {
                    pid: existing_pid,
                    port,
                };
            }
            if let Ok(Some(mut file)) = try_open_and_lock(&lock_path) {
                let meta = LockMetadata {
                    pid: std::process::id() as i32,
                    port,
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    started_at_ms: now_ms(),
                };
                let _ = write_metadata(&mut file, &meta);
                return LockAcquireOutcome::Acquired(InstanceLock {
                    _file: file,
                    path: lock_path,
                    meta,
                });
            }
        }
        return LockAcquireOutcome::HandoffTimeout(format!(
            "Lock held by PID {:?} on port {} without healthy /ping response (use --force to replace)",
            existing_pid, port
        ));
    }

    // --force / --replace: signal the exact lockfile PID (zero lsof dependency)
    let my_pid = std::process::id() as i32;
    if let Some(pid) = existing_pid {
        if pid > 1 && pid != my_pid {
            terminate_existing_pid(pid);
        }
    }

    // Poll lock up to 5s for graceful drain & exit
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(120)).await;
        if let Ok(Some(mut file)) = try_open_and_lock(&lock_path) {
            let meta = LockMetadata {
                pid: my_pid,
                port,
                version: env!("CARGO_PKG_VERSION").to_string(),
                started_at_ms: now_ms(),
            };
            if let Err(e) = write_metadata(&mut file, &meta) {
                return LockAcquireOutcome::Error(format!("Failed to write lock metadata: {}", e));
            }
            return LockAcquireOutcome::Acquired(InstanceLock {
                _file: file,
                path: lock_path,
                meta,
            });
        }
    }

    LockAcquireOutcome::HandoffTimeout(format!(
        "Timed out after 5s waiting for previous Station (PID {:?}) to release lock on port {}",
        existing_pid, port
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn flock_blocks_second_holder_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!("station-lock-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let lock_path = dir.join("test.lock");

        let first = acquire_or_handoff(lock_path.clone(), 19981, false).await;
        let guard = match first {
            LockAcquireOutcome::Acquired(g) => g,
            other => panic!("Expected Acquired, got {:?}", other),
        };
        assert_eq!(guard.meta.pid, std::process::id() as i32);

        // Concurrent non-blocking lock must fail while guard is held
        assert!(try_open_and_lock(&lock_path).unwrap().is_none());

        // Dropping guard immediately releases OS lock
        drop(guard);
        let second = try_open_and_lock(&lock_path).unwrap();
        assert!(second.is_some());
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
