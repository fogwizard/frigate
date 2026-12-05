//! Pack finished per-day recording directories onto a NAS.

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tracing::{info, warn};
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

pub async fn run(cfg: Arc<Config>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
    loop {
        tick.tick().await;
        let cfg = cfg.clone();
        let result = tokio::task::spawn_blocking(move || run_once(&cfg)).await;
        match result {
            Ok(Err(e)) => warn!(error = %e, "nas backup"),
            Err(e) => warn!(error = %e, "nas backup task"),
            Ok(Ok(())) => {}
        }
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

    let today = Local::now().date_naive();
    let days = pending_date_dirs(&cfg.recordings_dir(), today);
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
    if failed == 0 {
        write_state(&state_path, now)?;
        info!(days = days.len(), dir = %nas.display(), "nas backup pass finished");
    }
    Ok(())
}

fn archive_day(nas: &Path, day: &DayDir) -> Result<()> {
    let dest = archive_path(nas, &day.camera, &day.date);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    compress_dir(&day.path, &dest)?;
    let note = backup_note(Local::now());
    fs::write(day.path.join(README_NAME), note).with_context(|| {
        format!("write README in {}", day.path.display())
    })?;
    info!(camera = %day.camera, date = %day.date, archive = %dest.display(), "backed up recording day");
    Ok(())
}

fn compress_dir(src: &Path, dest: &Path) -> Result<()> {
    let parent = src.parent().context("recording day has no parent")?;
    let name = src.file_name().context("recording day has no name")?;
    let status = Command::new("tar")
        .arg("-czf")
        .arg(dest)
        .arg("-C")
        .arg(parent)
        .arg(name)
        .status()
        .context("start tar")?;
    if !status.success() {
        let _ = fs::remove_file(dest);
        anyhow::bail!("tar exited {status}");
    }
    let len = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        let _ = fs::remove_file(dest);
        anyhow::bail!("tar wrote an empty archive");
    }
    Ok(())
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
    nas.join(camera).join(format!("{date}.tar.gz"))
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
    fn archive_writes_tar_and_readme() {
        let root = std::env::temp_dir().join(format!("vigil-backup-tar-{}", uuid::Uuid::new_v4()));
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
        let archive = nas.join("cam5").join("2026-12-01.tar.gz");
        assert!(archive.metadata().unwrap().len() > 0);
        let note = fs::read_to_string(day_path.join(README_NAME)).unwrap();
        assert!(note.contains("已备份"));
        assert!(note.starts_with("2026年"));
        let _ = fs::remove_dir_all(root);
    }
}
