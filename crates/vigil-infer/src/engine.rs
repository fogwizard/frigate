//! YOLO inference via ONNX Runtime (compatible with YOLO11n / YOLOv8n exports).

use crate::yolo;
use anyhow::{Context, Result};
use ndarray::ArrayD;
use ort::session::Session;
use ort::value::TensorRef;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use vigil_common::Detection;

pub struct InferEngine {
    device: String,
    labels: Vec<String>,
    threshold: f32,
    stub: bool,
    session: Option<Mutex<Session>>,
}

impl InferEngine {
    pub fn load(
        model: &str,
        preferred_device: &str,
        labels: Vec<String>,
        threshold: f32,
    ) -> Result<Self> {
        let mut model_path = resolve_model_path(model);
        if !model_path.exists() {
            if let Some(pt) = find_weights_pt() {
                tracing::info!(
                    pt = %pt.display(),
                    onnx = %model_path.display(),
                    "YOLO weights found; preparing the ONNX runtime file"
                );
                if let Err(e) = prepare_onnx_from_pt(&pt, &model_path) {
                    tracing::warn!(error = %e, "could not prepare ONNX from yolo11n.pt — stub mode");
                    return Ok(Self::stub(labels, threshold));
                }
                model_path = resolve_model_path(model);
            }
        }
        let path_str = model_path.to_string_lossy().to_string();

        if !model_path.exists() {
            if std::env::var("VIGIL_AUTO_MODEL").ok().as_deref() == Some("1") {
                if let Err(e) = download_demo_model(&model_path) {
                    tracing::warn!(error = %e, "auto model download failed — stub mode");
                    return Ok(Self::stub(labels, threshold));
                }
            } else {
                tracing::warn!(
                    model = %path_str,
                    "ONNX model not found — stub mode. Run scripts/export_model.py or scripts/download_demo_model.ps1"
                );
                return Ok(Self::stub(labels, threshold));
            }
        }

        match build_session(&model_path, preferred_device) {
            Ok((session, device)) => {
                tracing::info!(model = %path_str, %device, "YOLO ONNX session ready");
                Ok(Self {
                    device,
                    labels,
                    threshold,
                    stub: false,
                    session: Some(Mutex::new(session)),
                })
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to load ONNX session — stub mode");
                Ok(Self::stub(labels, threshold))
            }
        }
    }

    fn stub(labels: Vec<String>, threshold: f32) -> Self {
        Self {
            device: "STUB".into(),
            labels,
            threshold,
            stub: true,
            session: None,
        }
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn is_stub(&self) -> bool {
        self.stub
    }

    pub fn infer_frame(
        &self,
        format: &str,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<Vec<Detection>> {
        if self.stub {
            return self.stub_infer(format, width, height, data);
        }
        let img = decode_image(format, width, height, data)?;
        let (input, lb) = yolo::preprocess(&img);

        let Some(ref session_mu) = self.session else {
            return self.stub_infer(format, width, height, data);
        };
        let mut session = session_mu
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;

        let input_name = session
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .unwrap_or_else(|| "images".into());
        let outputs = session
            .run(ort::inputs![input_name.as_str() => TensorRef::from_array_view(input.view())?])
            .context("ort run")?;

        let (_name, value) = outputs.iter().next().context("no model outputs")?;
        let cow = value.try_extract_array::<f32>().context("extract output")?;
        let arr: ArrayD<f32> = cow.into_owned();

        let raw = yolo::normalize_output(arr);
        Ok(yolo::postprocess(raw, &lb, &self.labels, self.threshold))
    }

    fn stub_infer(
        &self,
        format: &str,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<Vec<Detection>> {
        let _img = decode_image(format, width, height, data)?;
        if std::env::var("VIGIL_INFER_MOCK").ok().as_deref() == Some("1")
            && self.labels.iter().any(|l| l == "person")
        {
            return Ok(vec![Detection {
                label: "person".into(),
                score: 0.9,
                xyxy: [0.35, 0.2, 0.65, 0.9],
            }]);
        }
        Ok(vec![])
    }
}

fn decode_image(
    format: &str,
    width: u32,
    height: u32,
    data: &[u8],
) -> Result<image::DynamicImage> {
    match format {
        "rgb8" => {
            let expect = width as usize * height as usize * 3;
            if data.len() != expect {
                anyhow::bail!("rgb8 size {} != {}x{}x3={}", data.len(), width, height, expect);
            }
            let img = image::RgbImage::from_raw(width, height, data.to_vec())
                .context("RgbImage::from_raw")?;
            Ok(image::DynamicImage::ImageRgb8(img))
        }
        "jpeg" | "jpg" => image::load_from_memory(data).context("decode jpeg"),
        other => anyhow::bail!("unsupported format {other}"),
    }
}

fn resolve_model_path(model: &str) -> PathBuf {
    let p = PathBuf::from(model);
    if p.extension().and_then(|e| e.to_str()) == Some("xml") {
        let onnx = p.with_extension("onnx");
        if onnx.exists() || !p.exists() {
            return onnx;
        }
    }
    if p.extension().and_then(|e| e.to_str()) == Some("bin") {
        return p.with_extension("onnx");
    }
    if !p.exists() {
        for name in [
            "models/yolo11n.onnx",
            "models/yolov8n.onnx",
            "models/yolov8m.onnx",
            "yolo11n.onnx",
        ] {
            let c = PathBuf::from(name);
            if c.exists() {
                return c;
            }
        }
    }
    p
}

fn find_weights_pt() -> Option<PathBuf> {
    for name in ["yolo11n.pt", "models/yolo11n.pt"] {
        let path = PathBuf::from(name);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// The runtime loads ONNX. Prefer a local export of the project weights, then the
/// official YOLO11n ONNX that matches the checked-in `yolo11n.pt`.
fn prepare_onnx_from_pt(pt: &Path, dest: &Path) -> Result<()> {
    if dest.exists() {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let script = Path::new("scripts/export_model.py");
    if script.is_file() {
        match std::process::Command::new("python3").arg(script).status() {
            Ok(status) if status.success() && dest.exists() => return Ok(()),
            Ok(status) => tracing::info!(?status, "python export did not write the ONNX"),
            Err(e) => tracing::info!(error = %e, "python export could not start"),
        }
    }
    let _ = pt;
    const URL: &str = "https://github.com/ultralytics/assets/releases/download/v8.4.0/yolo11n.onnx";
    download_file(URL, dest)
}

fn build_session(path: &Path, preferred: &str) -> Result<(Session, String)> {
    let env = ort::init().with_name("vigil").build()?;
    let device = preferred.trim().to_ascii_uppercase();

    if device.is_empty() || device == "CPU" {
        let session = commit_cpu(&env, path)?;
        return Ok((session, "CPU".into()));
    }

    // MacBook port keeps CoreML. N100 (Alder Lake-N) uses OpenVINO on the Intel iGPU.
    #[cfg(target_os = "macos")]
    {
        let session = commit_coreml(&env, path)?;
        return Ok((session, "COREML".into()));
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        match commit_openvino(&env, path) {
            Ok(session) => return Ok((session, "OPENVINO".into())),
            Err(err) => {
                tracing::warn!(
                    %err,
                    "OpenVINO GPU unavailable; falling back to CPU"
                );
                let session = commit_cpu(&env, path)?;
                return Ok((session, "CPU".into()));
            }
        }
    }
    #[cfg(not(any(
        target_os = "macos",
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        tracing::warn!(
            requested = %preferred,
            "no accelerated execution provider for this host; falling back to CPU"
        );
        let session = commit_cpu(&env, path)?;
        return Ok((session, "CPU".into()));
    }
}

fn commit_cpu(env: &ort::environment::Environment, path: &Path) -> Result<Session> {
    Session::builder(env)
        .context("ort session builder")?
        .with_execution_providers([ort::ep::CPU::default().build()])
        .map_err(|e| anyhow::anyhow!("set CPU execution provider: {e}"))?
        .commit_from_file(path)
        .with_context(|| format!("load onnx {}", path.display()))
}

#[cfg(target_os = "macos")]
fn commit_coreml(env: &ort::environment::Environment, path: &Path) -> Result<Session> {
    let cache = PathBuf::from("data/coreml-cache");
    let _ = std::fs::create_dir_all(&cache);
    let coreml = ort::ep::CoreML::default()
        .with_compute_units(ort::ep::coreml::ComputeUnits::CPUAndNeuralEngine)
        .with_model_format(ort::ep::coreml::ModelFormat::MLProgram)
        .with_specialization_strategy(ort::ep::coreml::SpecializationStrategy::FastPrediction)
        .with_model_cache_dir(cache.to_string_lossy());
    Session::builder(env)
        .context("ort session builder")?
        .with_execution_providers([coreml.build(), ort::ep::CPU::default().build()])
        .map_err(|e| anyhow::anyhow!("set CoreML execution provider: {e}"))?
        .commit_from_file(path)
        .with_context(|| format!("load onnx {}", path.display()))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn commit_openvino(env: &ort::environment::Environment, path: &Path) -> Result<Session> {
    let cache = PathBuf::from("data/openvino-cache");
    let _ = std::fs::create_dir_all(&cache);
    // N100 exposes one Intel iGPU. OpenVINO's GPU device is that UHD Graphics adapter.
    let openvino = ort::ep::OpenVINO::default()
        .with_device_type("GPU")
        .with_cache_dir(cache.to_string_lossy())
        .with_opencl_throttling(true);
    Session::builder(env)
        .context("ort session builder")?
        .with_execution_providers([openvino.build(), ort::ep::CPU::default().build()])
        .map_err(|e| anyhow::anyhow!("set OpenVINO execution provider: {e}"))?
        .commit_from_file(path)
        .with_context(|| format!("load onnx {} with OpenVINO", path.display()))
}

fn download_demo_model(dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    const URL: &str = "https://cdn.pyke.io/0/pyke:ort-rs/example-models@0.0.0/yolov8m.onnx";
    tracing::info!(%URL, dest = %dest.display(), "downloading demo YOLO ONNX");
    download_file(URL, dest)
}

fn download_file(url: &str, dest: &Path) -> Result<()> {
    let mut urls = vec![url.to_string()];
    if let Some(rest) = url.strip_prefix("https://github.com/") {
        // GitHub releases time out from this network. The mirror serves the same file.
        urls.push(format!("https://ghfast.top/https://github.com/{rest}"));
    }
    for candidate in &urls {
        tracing::info!(url = %candidate, dest = %dest.display(), "downloading ONNX");
        if curl_to(candidate, dest) && onnx_ready(dest) {
            return Ok(());
        }
        let _ = std::fs::remove_file(dest);
    }
    anyhow::bail!("download failed")
}

fn curl_to(url: &str, dest: &Path) -> bool {
    #[cfg(windows)]
    {
        let script = format!(
            "Invoke-WebRequest -Uri '{}' -OutFile '{}'",
            url.replace('\'', "''"),
            dest.to_string_lossy().replace('\'', "''")
        );
        return std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("curl")
            .args([
                "-fsSL",
                "--connect-timeout",
                "15",
                "--max-time",
                "180",
                url,
                "-o",
                &dest.to_string_lossy(),
            ])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

fn onnx_ready(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() > 1_000_000)
}
