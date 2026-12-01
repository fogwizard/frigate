//! On-demand phone publish.
//!
//! The long-lived ingest process records and detects. This module starts a
//! second ffmpeg only after the miniprogram asks for a picture, scales it to
//! the phone's player box, and stops it once go2rtc has no viewers.

use anyhow::Context;
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{info, warn};
use vigil_common::Config;

const MAX_W: u32 = 1280;
const MAX_H: u32 = 720;
const IDLE_SECS: u64 = 20;

struct Slot {
    width: u32,
    height: u32,
    ffmpeg: String,
    args: Vec<String>,
    child: Child,
    idle: Option<Instant>,
}

static SLOTS: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);
static API: OnceLock<String> = OnceLock::new();
static SUPER: Once = Once::new();

/// Fit a requested player box inside 1280×720 and keep both sides even.
/// A missing or tiny measurement becomes 640×360.
pub fn phone_frame(width: u32, height: u32) -> (u32, u32) {
    let (mut w, mut h) = if width < 160 || height < 90 {
        (640, 360)
    } else {
        (width, height)
    };
    if w > MAX_W || h > MAX_H {
        let scale = (MAX_W as f64 / w as f64).min(MAX_H as f64 / h as f64);
        w = (w as f64 * scale).floor() as u32;
        h = (h as f64 * scale).floor() as u32;
    }
    (even(w), even(h))
}

fn even(n: u32) -> u32 {
    let n = n.max(2);
    n - n % 2
}

fn same_box(a: u32, b: u32) -> bool {
    a.abs_diff(b) <= 48
}

fn scale_filter(w: u32, h: u32) -> String {
    format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease,scale=trunc(iw/2)*2:trunc(ih/2)*2,setpts=PTS-STARTPTS"
    )
}

fn maxrate_k(w: u32, h: u32) -> u32 {
    let bps = (w as u64) * (h as u64) * 25 * 15 / 100;
    (bps / 1000).clamp(400, 1500) as u32
}

fn api_base(api: &str) -> String {
    let api = api.trim().trim_end_matches('/');
    if api.starts_with("http://") || api.starts_with("https://") {
        api.to_string()
    } else {
        format!("http://{api}")
    }
}

/// Start or keep the phone publisher. `true` means a new ffmpeg replaced the previous one.
pub async fn ensure(
    cfg: &Config,
    camera: &str,
    source: &str,
    width: u32,
    height: u32,
) -> anyhow::Result<bool> {
    if !cfg.stream.enabled || !cfg.stream.restream {
        anyhow::bail!("restream disabled");
    }
    if !source.starts_with("rtsp://") {
        anyhow::bail!("phone publish needs an rtsp camera");
    }
    let (width, height) = phone_frame(width, height);
    let publish = cfg.stream.publish_url(camera);
    if publish.is_empty() {
        anyhow::bail!("publish url is empty");
    }
    API.get_or_init(|| cfg.go2rtc.api.clone());
    SUPER.call_once(|| {
        tokio::spawn(supervise());
    });

    let args = phone_args(source, &publish, width, height);
    let ffmpeg = cfg.ffmpeg.binary.clone();
    let restarted = {
        let mut guard = SLOTS.lock().expect("phone slots");
        let slots = guard.get_or_insert_with(HashMap::new);
        let replace = if let Some(slot) = slots.get_mut(camera) {
            let alive = slot
                .child
                .try_wait()
                .map(|status| status.is_none())
                .unwrap_or(false);
            if alive && same_box(slot.width, width) && same_box(slot.height, height) {
                slot.idle = None;
                false
            } else {
                true
            }
        } else {
            true
        };
        if replace {
            if let Some(old) = slots.remove(camera) {
                reap(old.child);
            }
            let child = spawn_ffmpeg(&ffmpeg, &args).context("spawn phone ffmpeg")?;
            slots.insert(
                camera.to_string(),
                Slot {
                    width,
                    height,
                    ffmpeg,
                    args,
                    child,
                    idle: None,
                },
            );
        }
        replace
    };
    if restarted {
        info!(camera, width, height, "phone publish started");
        wait_for_producer(camera).await;
    }
    Ok(restarted)
}

fn phone_args(source: &str, publish: &str, width: u32, height: u32) -> Vec<String> {
    let rate = maxrate_k(width, height);
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
        "-rtsp_transport".into(),
        "tcp".into(),
        "-rtsp_flags".into(),
        "prefer_tcp".into(),
        "-timeout".into(),
        "5000000".into(),
        "-user_agent".into(),
        "Dahua Rtsp Client".into(),
        "-allowed_media_types".into(),
        "video".into(),
        "-fflags".into(),
        "+genpts+discardcorrupt".into(),
        "-i".into(),
        source.into(),
        "-thread_queue_size".into(),
        "64".into(),
        "-re".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "anullsrc=channel_layout=mono:sample_rate=8000".into(),
        "-map".into(),
        "0:v:0".into(),
        "-vf".into(),
        scale_filter(width, height),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-tune".into(),
        "zerolatency".into(),
        "-crf".into(),
        "28".into(),
        "-maxrate".into(),
        format!("{rate}k"),
        "-bufsize".into(),
        format!("{rate}k"),
        "-g".into(),
        "25".into(),
        "-bf".into(),
        "0".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-map".into(),
        "1:a:0".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "32k".into(),
        "-ar".into(),
        "8000".into(),
        "-ac".into(),
        "1".into(),
        "-shortest".into(),
        "-muxdelay".into(),
        "0".into(),
        "-muxpreload".into(),
        "0".into(),
        "-f".into(),
        "rtsp".into(),
        "-rtsp_transport".into(),
        "tcp".into(),
        publish.into(),
    ]
}

fn spawn_ffmpeg(binary: &str, args: &[String]) -> anyhow::Result<Child> {
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::proc_guard::apply_spawn_hooks(&mut cmd);
    let mut child = cmd.spawn().context("spawn ffmpeg")?;
    crate::proc_guard::track_child(&child);
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("://") {
                    continue;
                }
                let line = line.trim();
                if !line.is_empty() {
                    warn!(target: "phone_publish", "{line}");
                }
            }
        });
    }
    Ok(child)
}

fn reap(mut child: Child) {
    let pid = child.id();
    let _ = child.start_kill();
    tokio::spawn(async move {
        let _ = child.wait().await;
        if let Some(pid) = pid {
            crate::proc_guard::untrack_pid(pid);
        }
    });
}

async fn wait_for_producer(camera: &str) {
    let Some(api) = API.get() else {
        return;
    };
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(_) => return,
    };
    for _ in 0..20 {
        if has_producer(&client, api, camera).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    warn!(camera, "phone publish not visible on go2rtc yet");
}

async fn has_producer(client: &reqwest::Client, api: &str, camera: &str) -> bool {
    let url = format!("{}/api/streams", api_base(api));
    let Ok(resp) = client.get(url).send().await else {
        return false;
    };
    let Ok(value) = resp.json::<Value>().await else {
        return false;
    };
    value
        .get(camera)
        .and_then(|stream| stream.get("producers"))
        .and_then(|producers| producers.as_array())
        .map(|producers| !producers.is_empty())
        .unwrap_or(false)
}

async fn consumer_counts(
    client: &reqwest::Client,
    api: &str,
) -> anyhow::Result<HashMap<String, usize>> {
    let url = format!("{}/api/streams", api_base(api));
    let value: Value = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut out = HashMap::new();
    if let Some(streams) = value.as_object() {
        for (name, stream) in streams {
            let n = stream
                .get("consumers")
                .and_then(|consumers| consumers.as_array())
                .map(|consumers| consumers.len())
                .unwrap_or(0);
            out.insert(name.clone(), n);
        }
    }
    Ok(out)
}

async fn supervise() {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            warn!(error = %e, "phone publish supervisor stopped");
            return;
        }
    };
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let Some(api) = API.get() else {
            continue;
        };
        let busy = {
            let guard = SLOTS.lock().expect("phone slots");
            guard.as_ref().is_some_and(|slots| !slots.is_empty())
        };
        if !busy {
            continue;
        }
        let Ok(counts) = consumer_counts(&client, api).await else {
            continue;
        };
        let mut stop = Vec::new();
        let mut dead = Vec::new();
        {
            let mut guard = SLOTS.lock().expect("phone slots");
            let Some(slots) = guard.as_mut() else {
                continue;
            };
            for (name, slot) in slots.iter_mut() {
                let viewers = counts.get(name).copied().unwrap_or(0);
                let exited = slot
                    .child
                    .try_wait()
                    .map(|status| status.is_some())
                    .unwrap_or(true);
                if viewers > 0 {
                    slot.idle = None;
                } else {
                    let since = slot.idle.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(IDLE_SECS) {
                        stop.push(name.clone());
                        continue;
                    }
                }
                if exited {
                    dead.push(name.clone());
                }
            }
            for name in &stop {
                if let Some(slot) = slots.remove(name) {
                    reap(slot.child);
                    info!(camera = %name, "phone publish stopped");
                    let camera = name.clone();
                    tokio::spawn(async move {
                        crate::mp_api::forget_hls(&camera).await;
                    });
                }
            }
            for name in &dead {
                if stop.iter().any(|stopped| stopped == name) {
                    continue;
                }
                let Some(slot) = slots.get_mut(name) else {
                    continue;
                };
                match spawn_ffmpeg(&slot.ffmpeg, &slot.args) {
                    Ok(child) => {
                        slot.child = child;
                        info!(camera = %name, "phone publish restarted");
                    }
                    Err(e) => warn!(camera = %name, error = %e, "phone publish restart failed"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_frame_defaults_and_caps() {
        assert_eq!(phone_frame(0, 0), (640, 360));
        assert_eq!(phone_frame(100, 100), (640, 360));
        assert_eq!(phone_frame(2560, 1440), (1280, 720));
        assert_eq!(phone_frame(1075, 601), (1074, 600));
        assert_eq!(phone_frame(640, 360), (640, 360));
    }

    #[test]
    fn phone_rate_stays_under_the_main_stream() {
        assert!(maxrate_k(640, 360) <= 1500);
        assert_eq!(maxrate_k(1280, 720), 1500);
        assert!(scale_filter(640, 360).contains("force_original_aspect_ratio=decrease"));
    }
}
