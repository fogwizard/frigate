//! Pack finished per-day recording directories onto a NAS.

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{info, warn};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};
use vigil_common::Config;

const README_NAME: &str = "README";
const STATE_NAME: &str = "nas-backup.json";

#[derive(Debug, Clone, PartialEq, Eq)]
struct DayDir {
    camera: String,
    date: String,
    path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupState {
    last_run: DateTime<Utc>,
}

struct BackupLive {
    enabled: AtomicBool,
    running: AtomicBool,
    next_unix: AtomicU64,
}

static LIVE: BackupLive = BackupLive {
    enabled: AtomicBool::new(false),
    running: AtomicBool::new(false),
    next_unix: AtomicU64::new(0),
};

pub struct BackupUi {
    pub enabled: bool,
    pub running: bool,
    pub in_secs: u64,
}

pub fn ui_status(now: DateTime<Utc>) -> BackupUi {
    let enabled = LIVE.enabled.load(Ordering::Relaxed);
    let running = LIVE.running.load(Ordering::Relaxed);
    if !enabled || running {
        return BackupUi {
            enabled,
            running,
            in_secs: 0,
        };
    }
    let next = LIVE.next_unix.load(Ordering::Relaxed);
    let now_unix = now.timestamp().max(0) as u64;
    BackupUi {
        enabled,
        running: false,
        in_secs: next.saturating_sub(now_unix),
    }
}

/// Own OS thread, outside the async runtime and the shared blocking pool.
/// CPU and disk priority stay below recording, detection, and the API.
pub fn spawn(cfg: Arc<Config>) {
    if let Err(err) = std::thread::Builder::new()
        .name("vigil-backup".into())
        .spawn(move || {
            lower_priority();
            publish_schedule(&cfg, Utc::now());
            info!("nas backup thread started");
            loop {
                if let Err(e) = run_once(&cfg) {
                    warn!(error = %e, "nas backup");
                }
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        })
    {
        warn!(error = %err, "nas backup thread did not start");
    }
}

fn lower_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // who must be this thread's tid. Passing 0 would retarget the whole process.
        let tid = libc::syscall(libc::SYS_gettid);
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 19);
        // Idle IO class so recording writes win the disk. who 0 is this thread.
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_IDLE: libc::c_int = 3;
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0,
            IOPRIO_CLASS_IDLE << 13,
        );
    }
}

fn run_once(cfg: &Config) -> Result<()> {
    if !cfg.backup.enabled() {
        return Ok(());
    }
    let now = Utc::now();
    let state_path = cfg.paths.data_dir.join(STATE_NAME);
    let last = read_state(&state_path);
    if !pass_due(last, cfg.backup.every_days, now) {
        return Ok(());
    }
    let nas = &cfg.backup.nas_dir;
    if !nas.is_dir() {
        warn!(dir = %nas.display(), "nas backup dir is missing");
        return Ok(());
    }
    if !dir_writable(nas) {
        warn!(dir = %nas.display(), "nas backup dir is not writable");
        return Ok(());
    }

    clear_partials(nas);
    let today = Local::now().date_naive();
    let days = pending_date_dirs(&cfg.recordings_dir(), today);
    if days.is_empty() {
        write_state(&state_path, now)?;
        publish_schedule(cfg, now);
        info!(dir = %nas.display(), "nas backup pass finished");
        return Ok(());
    }

    LIVE.running.store(true, Ordering::Relaxed);
    let mut failed = 0u32;
    for day in &days {
        if let Err(e) = archive_day(nas, day) {
            failed += 1;
            warn!(
                camera = %day.camera,
                date = %day.date,
                error = %e,
                "nas backup failed"
            );
        }
    }
    LIVE.running.store(false, Ordering::Relaxed);
    if failed == 0 {
        let finished = Utc::now();
        write_state(&state_path, finished)?;
        publish_schedule(cfg, finished);
        info!(days = days.len(), dir = %nas.display(), "nas backup pass finished");
    } else {
        // The thread retries on its hourly wake. The countdown matches that wake.
        let retry = Utc::now() + Duration::hours(1);
        LIVE.next_unix.store(retry.timestamp().max(0) as u64, Ordering::Relaxed);
    }
    Ok(())
}

fn publish_schedule(cfg: &Config, now: DateTime<Utc>) {
    let enabled = cfg.backup.enabled();
    LIVE.enabled.store(enabled, Ordering::Relaxed);
    if !enabled {
        LIVE.next_unix.store(0, Ordering::Relaxed);
        return;
    }
    let last = read_state(&cfg.paths.data_dir.join(STATE_NAME));
    let next = match last {
        Some(at) => at + Duration::days(cfg.backup.every_days as i64),
        None => now,
    };
    let when = if next <= now { now } else { next };
    LIVE.next_unix.store(when.timestamp().max(0) as u64, Ordering::Relaxed);
}

fn archive_day(nas: &Path, day: &DayDir) -> Result<()> {
    let dest = archive_path(nas, &day.camera, &day.date);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    // A finished name without a README is an interrupted copy. Replace it.
    if dest.is_file() {
        fs::remove_file(&dest)?;
    }
    compress_dir(&day.path, &dest)?;
    let note = backup_note(Local::now());
    fs::write(day.path.join(README_NAME), note).with_context(|| {
        format!("write README in {}", day.path.display())
    })?;
    info!(camera = %day.camera, date = %day.date, archive = %dest.display(), "backed up recording day");
    Ok(())
}

/// Write a zip from this process. The final name appears only after the
/// central directory is on disk, so a crash cannot look like a finished backup.
fn compress_dir(src: &Path, dest: &Path) -> Result<()> {
    let name = src.file_name().context("recording day has no name")?;
    let partial = partial_path(dest);
    let written = (|| -> Result<()> {
        let file = File::create(&partial)?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1))
            .large_file(true);
        write_tree(&mut zip, src, Path::new(name), options)?;
        zip.finish().context("finish zip")?;
        Ok(())
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    fs::rename(&partial, dest).with_context(|| format!("rename {}", partial.display()))?;
    let len = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        let _ = fs::remove_file(dest);
        anyhow::bail!("archive is empty");
    }
    Ok(())
}

fn write_tree<W: Write + io::Seek>(
    zip: &mut ZipWriter<W>,
    dir: &Path,
    prefix: &Path,
    options: SimpleFileOptions,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(|entry| entry.ok()).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let name = prefix.join(entry.file_name());
        if path.is_dir() {
            write_tree(zip, &path, &name, options)?;
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let zip_name = name.to_string_lossy().replace('\\', "/");
        zip.start_file(zip_name, options)
            .with_context(|| format!("start {}", path.display()))?;
        let mut input = File::open(&path)?;
        io::copy(&mut input, zip).with_context(|| format!("copy {}", path.display()))?;
    }
    Ok(())
}

fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".partial");
    PathBuf::from(name)
}

fn clear_partials(nas: &Path) {
    let Ok(cams) = fs::read_dir(nas) else {
        return;
    };
    for cam in cams.flatten() {
        let path = cam.path();
        if path.is_file() && is_partial(&path) {
            let _ = fs::remove_file(path);
            continue;
        }
        let Ok(files) = fs::read_dir(&path) else {
            continue;
        };
        for file in files.flatten() {
            let file = file.path();
            if file.is_file() && is_partial(&file) {
                let _ = fs::remove_file(file);
            }
        }
    }
}

fn is_partial(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".zip.partial") || n.ends_with(".tar.gz.partial"))
}

fn backup_note(when: DateTime<Local>) -> String {
    format!(
        "{}年{}点{}分，已备份\n",
        when.year(),
        when.hour(),
        when.minute()
    )
}

fn pass_due(last: Option<DateTime<Utc>>, every_days: u64, now: DateTime<Utc>) -> bool {
    let Some(last) = last else {
        return every_days > 0;
    };
    if every_days == 0 {
        return false;
    }
    now.signed_duration_since(last) >= Duration::days(every_days as i64)
}

fn pending_date_dirs(recordings: &Path, today: NaiveDate) -> Vec<DayDir> {
    let mut out = Vec::new();
    let cameras = match fs::read_dir(recordings) {
        Ok(entries) => entries,
        Err(_) => return out,
    };
    for camera in cameras.flatten() {
        let cam_path = camera.path();
        if !cam_path.is_dir() {
            continue;
        }
        let Some(camera_name) = camera.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let days = match fs::read_dir(&cam_path) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for day in days.flatten() {
            let path = day.path();
            if !path.is_dir() {
                continue;
            }
            let Some(date) = day.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_err() {
                continue;
            }
            if date == today.format("%Y-%m-%d").to_string() {
                continue;
            }
            if already_backed_up(&path) {
                continue;
            }
            out.push(DayDir {
                camera: camera_name.clone(),
                date,
                path,
            });
        }
    }
    out.sort_by(|a, b| (&a.camera, &a.date).cmp(&(&b.camera, &b.date)));
    out
}

fn already_backed_up(dir: &Path) -> bool {
    fs::read_to_string(dir.join(README_NAME))
        .map(|text| text.contains("已备份"))
        .unwrap_or(false)
}

fn archive_path(nas: &Path, camera: &str, date: &str) -> PathBuf {
    nas.join(camera).join(format!("{date}.zip"))
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(".vigil-backup-write");
    match fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(probe);
            true
        }
        Err(_) => false,
    }
}

fn read_state(path: &Path) -> Option<DateTime<Utc>> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<BackupState>(&text)
        .ok()
        .map(|s| s.last_run)
}

fn write_state(path: &Path, when: DateTime<Utc>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string(&BackupState { last_run: when })?;
    fs::write(path, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn note_uses_local_year_hour_and_minute() {
        let when = Local.with_ymd_and_hms(2026, 12, 6, 0, 30, 5).unwrap();
        assert_eq!(backup_note(when), "2026年0点30分，已备份\n");
    }

    #[test]
    fn first_pass_is_due_and_later_passes_wait() {
        let now = Utc.with_ymd_and_hms(2026, 12, 6, 0, 0, 0).unwrap();
        assert!(pass_due(None, 1, now));
        assert!(!pass_due(None, 0, now));
        let recent = now - Duration::hours(20);
        assert!(!pass_due(Some(recent), 1, now));
        let old = now - Duration::days(1);
        assert!(pass_due(Some(old), 1, now));
    }

    #[test]
    fn pending_skips_today_and_a_finished_readme() {
        let root = std::env::temp_dir().join(format!("vigil-backup-{}", uuid::Uuid::new_v4()));
        let recordings = root.join("recordings");
        let done = recordings.join("cam1").join("2026-12-01");
        let open = recordings.join("cam1").join("2026-12-02");
        let today = recordings.join("cam2").join("2026-12-06");
        fs::create_dir_all(&done).unwrap();
        fs::create_dir_all(&open).unwrap();
        fs::create_dir_all(&today).unwrap();
        fs::write(done.join("12-00-00.mp4"), b"old").unwrap();
        fs::write(done.join(README_NAME), "2026年1点2分，已备份\n").unwrap();
        fs::write(open.join("08-00-00.mp4"), b"open").unwrap();
        fs::write(today.join("00-00-00.mp4"), b"today").unwrap();

        let found = pending_date_dirs(&recordings, NaiveDate::from_ymd_opt(2026, 12, 6).unwrap());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].camera, "cam1");
        assert_eq!(found[0].date, "2026-12-02");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn archive_writes_zip_and_readme() {
        let root = std::env::temp_dir().join(format!("vigil-backup-zip-{}", uuid::Uuid::new_v4()));
        let day_path = root.join("recordings").join("cam5").join("2026-12-01");
        let nas = root.join("nas");
        fs::create_dir_all(&day_path).unwrap();
        fs::create_dir_all(&nas).unwrap();
        fs::write(day_path.join("12-00-00.mp4"), b"video").unwrap();
        let day = DayDir {
            camera: "cam5".into(),
            date: "2026-12-01".into(),
            path: day_path.clone(),
        };
        archive_day(&nas, &day).unwrap();
        let archive = nas.join("cam5").join("2026-12-01.zip");
        let file = File::open(&archive).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        assert!(zip.by_name("2026-12-01/12-00-00.mp4").is_ok());
        assert!(!partial_path(&archive).exists());
        let note = fs::read_to_string(day_path.join(README_NAME)).unwrap();
        assert!(note.contains("已备份"));
        assert!(note.starts_with("2026年"));
        let _ = fs::remove_dir_all(root);
    }
}
