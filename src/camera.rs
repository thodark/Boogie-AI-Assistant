use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use crate::config::ApiConfig;
use crate::{AppEvent, ChimeKind};

const PREVIEW_MAX_DIM: u32 = 320;
const LIVE_GEMINI_MAX_DIM: u32 = 512;
const LIVE_GEMINI_JPEG_QUALITY: u8 = 65;
const LIVE_GEMINI_MIN_INTERVAL: Duration = Duration::from_millis(4000);
const LIVE_GEMINI_MAX_IDLE_SPEECH_INTERVAL: Duration = Duration::from_millis(10000);
const SPEECH_ACTIVE_WINDOW_MS: u64 = 2500;
const MOTION_DIFF_THRESHOLD: f32 = 6.0;
const STUDY_CAMERA_MAX_DIM: u32 = 1440;
const STUDY_CAMERA_JPEG_QUALITY: u8 = 88;

pub fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug)]
pub struct CameraPreviewFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub type CameraPreviewSlot = Arc<StdMutex<Option<CameraPreviewFrame>>>;

#[derive(Clone, Debug)]
pub struct CameraSnapshot {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub device_name: String,
}

enum CameraCmd {
    ListDevices {
        reply: std::sync::mpsc::Sender<Vec<String>>,
    },
    CaptureSnapshot {
        device: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<CameraSnapshot, String>>,
    },
    SetLive {
        enabled: bool,
        device: Option<String>,
    },
    UpdateConfig {
        camera_enabled: bool,
        device: Option<String>,
    },
    Shutdown,
}

/// Thread-safe handle to the dedicated Windows Media Foundation camera worker thread.
/// Keeps all COM / `!Send` Media Foundation interfaces strictly confined to the worker thread
/// so opening, streaming, and closing the webcam releases the hardware LED deterministically.
#[derive(Clone)]
pub struct CameraHandle {
    cmd_tx: std::sync::mpsc::Sender<CameraCmd>,
    live_flag: Arc<AtomicBool>,
    preview_slot: CameraPreviewSlot,
}

impl CameraHandle {
    pub fn is_live(&self) -> bool {
        self.live_flag.load(Ordering::Acquire)
    }

    pub fn preview_slot(&self) -> CameraPreviewSlot {
        Arc::clone(&self.preview_slot)
    }

    pub fn list_devices(&self) -> Vec<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        if self
            .cmd_tx
            .send(CameraCmd::ListDevices { reply: tx })
            .is_err()
        {
            return Vec::new();
        }
        rx.recv_timeout(Duration::from_millis(1500))
            .unwrap_or_default()
    }

    pub fn set_live(&self, enabled: bool, device: Option<String>) {
        let _ = self.cmd_tx.send(CameraCmd::SetLive { enabled, device });
    }

    pub fn update_config(&self, camera_enabled: bool, device: Option<String>) {
        let _ = self.cmd_tx.send(CameraCmd::UpdateConfig {
            camera_enabled,
            device,
        });
    }

    pub async fn capture_snapshot(&self, device: Option<String>) -> Result<CameraSnapshot, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(CameraCmd::CaptureSnapshot { device, reply: tx })
            .map_err(|_| "Camera worker is unavailable.".to_string())?;
        match tokio::time::timeout(Duration::from_secs(8), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Camera worker cancelled the capture.".to_string()),
            Err(_) => Err("Camera capture timed out after 8s.".to_string()),
        }
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(CameraCmd::Shutdown);
    }

    #[cfg(test)]
    pub fn new_noop_for_test() -> Self {
        let (cmd_tx, _rx) = std::sync::mpsc::channel();
        Self {
            cmd_tx,
            live_flag: Arc::new(AtomicBool::new(false)),
            preview_slot: Arc::new(StdMutex::new(None)),
        }
    }
}

/// Shared camera capture helper for `study_solve` and `study_board` when `source="camera"`.
pub(crate) async fn capture_camera_for_study(
    camera: &CameraHandle,
    event_tx: &broadcast::Sender<AppEvent>,
) -> Result<crate::actions::study::CapturedImage, String> {
    let cfg_opt = ApiConfig::load().ok();
    if cfg_opt.as_ref().is_some_and(|c| !c.camera_enabled()) {
        return Err(
            "Camera access is disabled in Settings. Tell the user they can enable 'Allow Camera / Webcam access' in Settings."
                .to_string(),
        );
    }
    let device = cfg_opt.and_then(|c| c.camera_device);
    let snap = camera.capture_snapshot(device).await?;
    let _ = event_tx.send(AppEvent::PlayChime(ChimeKind::ScreenCaptured));

    let dev_name = snap.device_name.clone();
    let (bytes, width, height) = tokio::task::spawn_blocking(move || {
        crate::util::encode_rgba_to_jpeg(
            &snap.rgba,
            snap.width,
            snap.height,
            STUDY_CAMERA_MAX_DIM,
            STUDY_CAMERA_JPEG_QUALITY,
        )
    })
    .await
    .map_err(|e| format!("camera encode task failed: {e}"))??;

    Ok(crate::actions::study::CapturedImage {
        bytes,
        mime_type: "image/jpeg",
        width,
        height,
        source_desc: format!("Webcam camera ({dev_name}, {width}x{height})"),
    })
}

pub fn spawn_camera_manager(
    initial_enabled: bool,
    initial_device: Option<String>,
    live_video_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    last_speech_epoch_ms: Arc<AtomicU64>,
    event_tx: broadcast::Sender<AppEvent>,
) -> CameraHandle {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<CameraCmd>();
    let live_flag = Arc::new(AtomicBool::new(false));
    let preview_slot: CameraPreviewSlot = Arc::new(StdMutex::new(None));

    let live_flag_worker = Arc::clone(&live_flag);
    let preview_worker = Arc::clone(&preview_slot);

    std::thread::Builder::new()
        .name("boogie-camera".to_string())
        .spawn(move || {
            run_camera_worker(
                initial_enabled,
                initial_device,
                cmd_rx,
                live_flag_worker,
                preview_worker,
                live_video_tx,
                last_speech_epoch_ms,
                event_tx,
            );
        })
        .expect("failed to spawn camera worker thread");

    CameraHandle {
        cmd_tx,
        live_flag,
        preview_slot,
    }
}

fn preview_luma_thumb(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    const TW: u32 = 32;
    const TH: u32 = 24;
    if width == 0 || height == 0 || rgba.len() < (width as usize) * (height as usize) * 4 {
        return Vec::new();
    }
    let mut thumb = Vec::with_capacity((TW * TH) as usize);
    for ty in 0..TH {
        let sy = ((ty * height) / TH).min(height - 1) as usize;
        for tx in 0..TW {
            let sx = ((tx * width) / TW).min(width - 1) as usize;
            let idx = (sy * (width as usize) + sx) * 4;
            let luma =
                ((rgba[idx] as u16 * 77 + rgba[idx + 1] as u16 * 150 + rgba[idx + 2] as u16 * 29)
                    >> 8) as u8;
            thumb.push(luma);
        }
    }
    thumb
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 255.0;
    }
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| x.abs_diff(y) as u64)
        .sum();
    sum as f32 / a.len() as f32
}

fn build_preview_frame(
    seq: u64,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Option<CameraPreviewFrame> {
    let img = image::RgbaImage::from_raw(width, height, rgba.to_vec())?;
    let dyn_img = image::DynamicImage::ImageRgba8(img);
    let resized = if width > PREVIEW_MAX_DIM || height > PREVIEW_MAX_DIM {
        dyn_img.resize(
            PREVIEW_MAX_DIM,
            PREVIEW_MAX_DIM,
            image::imageops::FilterType::Triangle,
        )
    } else {
        dyn_img
    };
    let mut out_rgba = resized.to_rgba8();
    let (pw, ph) = out_rgba.dimensions();
    mirror_rgba_horizontal(out_rgba.as_mut(), pw, ph);
    Some(CameraPreviewFrame {
        seq,
        width: pw,
        height: ph,
        rgba: out_rgba.into_raw(),
    })
}

fn set_live_state(
    live_flag: &AtomicBool,
    preview_slot: &CameraPreviewSlot,
    event_tx: &broadcast::Sender<AppEvent>,
    live: bool,
) {
    let prev = live_flag.swap(live, Ordering::AcqRel);
    if !live && let Ok(mut guard) = preview_slot.lock() {
        *guard = None;
    }
    if prev != live {
        let _ = event_tx.send(AppEvent::CameraLiveState(live));
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn run_camera_worker(
    initial_enabled: bool,
    initial_device: Option<String>,
    cmd_rx: std::sync::mpsc::Receiver<CameraCmd>,
    live_flag: Arc<AtomicBool>,
    preview_slot: CameraPreviewSlot,
    live_video_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    last_speech_epoch_ms: Arc<AtomicU64>,
    event_tx: broadcast::Sender<AppEvent>,
) {
    // Declare COM + MF guards BEFORE `active_session` so Rust drops `active_session` first
    // and shuts down the hardware stream cleanly prior to `MFShutdown()` / `CoUninitialize()`.
    let _com_guard = match mf_impl::ComMtaGuard::new() {
        Ok(g) => Some(g),
        Err(e) => {
            tracing::error!("camera COM init failed: {e}");
            None
        }
    };
    let _mf_guard = match mf_impl::MfSessionGuard::new() {
        Ok(g) => Some(g),
        Err(e) => {
            tracing::error!("Media Foundation startup failed: {e}");
            None
        }
    };

    let mut camera_enabled = initial_enabled;
    let mut selected_device = initial_device;
    let mut active_session: Option<mf_impl::CameraSession> = None;
    let mut preview_seq: u64 = 1;
    let mut last_gemini_send = Instant::now() - LIVE_GEMINI_MIN_INTERVAL;
    let mut sent_anchor_frame = false;
    let mut last_sent_thumb: Option<Vec<u8>> = None;

    loop {
        // When idle, block with 0% CPU and hardware LED OFF.
        // When streaming live, poll ~15 FPS so commands stay responsive and PiP feels fluid.
        let first_cmd = if active_session.is_some() {
            match cmd_rx.recv_timeout(Duration::from_millis(66)) {
                Ok(cmd) => Some(cmd),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match cmd_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        };

        let mut pending = Vec::new();
        if let Some(cmd) = first_cmd {
            pending.push(cmd);
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            pending.push(cmd);
        }

        let mut should_exit = false;
        for cmd in pending {
            match cmd {
                CameraCmd::ListDevices { reply } => {
                    let list = mf_impl::list_video_devices().unwrap_or_default();
                    let _ = reply.send(list);
                }
                CameraCmd::CaptureSnapshot { device, reply } => {
                    if !camera_enabled {
                        let _ = reply.send(Err(
                            "Camera access is disabled in Settings. Enable 'Allow Camera / Webcam access' first."
                                .to_string(),
                        ));
                        continue;
                    }
                    let target_dev = device.or_else(|| selected_device.clone());
                    let res = capture_one_frame(active_session.as_mut(), target_dev.as_deref());
                    let _ = reply.send(res);
                }
                CameraCmd::SetLive { enabled, device } => {
                    if let Some(d) = device {
                        selected_device = Some(d);
                    }
                    if !enabled || !camera_enabled {
                        if enabled && !camera_enabled {
                            let _ = event_tx.send(AppEvent::BannerError(Some(
                                "Camera is disabled in Settings — enable 'Allow Camera / Webcam access' first."
                                    .to_string(),
                            )));
                        }
                        if active_session.take().is_some() {
                            tracing::info!("live camera stopped (LED off)");
                        }
                        sent_anchor_frame = false;
                        last_sent_thumb = None;
                        set_live_state(&live_flag, &preview_slot, &event_tx, false);
                    } else if active_session.is_none() {
                        match mf_impl::CameraSession::open(selected_device.as_deref()) {
                            Ok(sess) => {
                                tracing::info!("live camera started on '{}'", sess.device_name());
                                active_session = Some(sess);
                                last_gemini_send = Instant::now() - LIVE_GEMINI_MIN_INTERVAL;
                                sent_anchor_frame = false;
                                last_sent_thumb = None;
                                set_live_state(&live_flag, &preview_slot, &event_tx, true);
                                let _ = event_tx.send(AppEvent::BannerError(None));
                            }
                            Err(e) => {
                                tracing::warn!("failed to start live camera: {e}");
                                sent_anchor_frame = false;
                                last_sent_thumb = None;
                                set_live_state(&live_flag, &preview_slot, &event_tx, false);
                                let _ = event_tx.send(AppEvent::BannerError(Some(e)));
                            }
                        }
                    }
                }
                CameraCmd::UpdateConfig {
                    camera_enabled: next_enabled,
                    device: next_device,
                } => {
                    let device_changed = selected_device != next_device;
                    camera_enabled = next_enabled;
                    selected_device = next_device;
                    if !camera_enabled {
                        if active_session.take().is_some() {
                            tracing::info!("live camera stopped via Settings");
                        }
                        sent_anchor_frame = false;
                        last_sent_thumb = None;
                        set_live_state(&live_flag, &preview_slot, &event_tx, false);
                    } else if device_changed && active_session.is_some() {
                        drop(active_session.take());
                        match mf_impl::CameraSession::open(selected_device.as_deref()) {
                            Ok(sess) => {
                                tracing::info!("live camera switched to '{}'", sess.device_name());
                                active_session = Some(sess);
                                last_gemini_send = Instant::now() - LIVE_GEMINI_MIN_INTERVAL;
                                sent_anchor_frame = false;
                                last_sent_thumb = None;
                                set_live_state(&live_flag, &preview_slot, &event_tx, true);
                            }
                            Err(e) => {
                                tracing::warn!("camera device switch failed: {e}");
                                sent_anchor_frame = false;
                                last_sent_thumb = None;
                                set_live_state(&live_flag, &preview_slot, &event_tx, false);
                                let _ = event_tx.send(AppEvent::BannerError(Some(e)));
                            }
                        }
                    }
                }
                CameraCmd::Shutdown => {
                    should_exit = true;
                    break;
                }
            }
        }

        if should_exit {
            break;
        }

        if let Some(sess) = active_session.as_mut() {
            match sess.read_rgba_frame() {
                Ok((rgba, width, height)) => {
                    preview_seq = preview_seq.wrapping_add(1);
                    let mut thumb_opt = None;
                    if let Some(frame) = build_preview_frame(preview_seq, &rgba, width, height) {
                        thumb_opt =
                            Some(preview_luma_thumb(&frame.rgba, frame.width, frame.height));
                        if let Ok(mut guard) = preview_slot.lock() {
                            *guard = Some(frame);
                        }
                    }

                    let elapsed = last_gemini_send.elapsed();
                    let recent_speech = current_epoch_ms()
                        .saturating_sub(last_speech_epoch_ms.load(Ordering::Relaxed))
                        <= SPEECH_ACTIVE_WINDOW_MS;
                    let thumb =
                        thumb_opt.unwrap_or_else(|| preview_luma_thumb(&rgba, width, height));
                    let motion_diff = last_sent_thumb
                        .as_deref()
                        .map(|prev| mean_abs_diff(prev, &thumb))
                        .unwrap_or(255.0);

                    let should_send = !sent_anchor_frame
                        || (recent_speech
                            && elapsed >= LIVE_GEMINI_MIN_INTERVAL
                            && (motion_diff >= MOTION_DIFF_THRESHOLD
                                || elapsed >= LIVE_GEMINI_MAX_IDLE_SPEECH_INTERVAL));

                    if should_send
                        && let Ok((jpeg, _, _)) = crate::util::encode_rgba_to_jpeg(
                            &rgba,
                            width,
                            height,
                            LIVE_GEMINI_MAX_DIM,
                            LIVE_GEMINI_JPEG_QUALITY,
                        )
                    {
                        let _ = live_video_tx.try_send(jpeg);
                        sent_anchor_frame = true;
                        last_gemini_send = Instant::now();
                        last_sent_thumb = Some(thumb);
                    }
                }
                Err(e) => {
                    tracing::error!("live camera stream error: {e}");
                    drop(active_session.take());
                    set_live_state(&live_flag, &preview_slot, &event_tx, false);
                    let _ =
                        event_tx.send(AppEvent::BannerError(Some(format!("Camera stopped: {e}"))));
                }
            }
        }
    }

    drop(active_session.take());
    set_live_state(&live_flag, &preview_slot, &event_tx, false);
}

#[cfg(windows)]
fn capture_one_frame(
    active_session: Option<&mut mf_impl::CameraSession>,
    device_pref: Option<&str>,
) -> Result<CameraSnapshot, String> {
    if let Some(sess) = active_session {
        let (rgba, width, height) = sess.read_rgba_frame()?;
        return Ok(CameraSnapshot {
            rgba,
            width,
            height,
            device_name: sess.device_name().to_string(),
        });
    }

    let mut temp_sess = mf_impl::CameraSession::open(device_pref)?;
    let dev_name = temp_sess.device_name().to_string();
    let started = Instant::now();
    let mut latest_frame: Option<(Vec<u8>, u32, u32)> = None;

    // Warm up up to 4 frames (~300ms) so hardware auto-exposure & white-balance settle.
    for idx in 0..4 {
        match temp_sess.read_rgba_frame() {
            Ok(frame) => {
                latest_frame = Some(frame);
                if idx >= 1 && started.elapsed() >= Duration::from_millis(300) {
                    break;
                }
            }
            Err(e) => {
                if latest_frame.is_some() {
                    break;
                }
                return Err(e);
            }
        }
    }

    drop(temp_sess);

    let (rgba, width, height) =
        latest_frame.ok_or_else(|| "Camera returned no usable video frame.".to_string())?;
    Ok(CameraSnapshot {
        rgba,
        width,
        height,
        device_name: dev_name,
    })
}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn run_camera_worker(
    _initial_enabled: bool,
    _initial_device: Option<String>,
    cmd_rx: std::sync::mpsc::Receiver<CameraCmd>,
    live_flag: Arc<AtomicBool>,
    preview_slot: CameraPreviewSlot,
    _live_video_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    _last_speech_epoch_ms: Arc<AtomicU64>,
    event_tx: broadcast::Sender<AppEvent>,
) {
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            CameraCmd::ListDevices { reply } => {
                let _ = reply.send(Vec::new());
            }
            CameraCmd::CaptureSnapshot { reply, .. } => {
                let _ = reply.send(Err(
                    "Camera capture is only supported on Windows.".to_string()
                ));
            }
            CameraCmd::SetLive { .. } | CameraCmd::UpdateConfig { .. } => {
                set_live_state(&live_flag, &preview_slot, &event_tx, false);
            }
            CameraCmd::Shutdown => break,
        }
    }
}

#[cfg(windows)]
mod mf_impl {
    use super::{
        bgra_buffer_to_rgba, nv12_buffer_to_rgba, rgb24_buffer_to_rgba, yuy2_buffer_to_rgba,
    };
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::time::{Duration, Instant};
    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaSource, IMFMediaType,
        IMFSample, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
        MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
        MFEnumDeviceSources, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
        MFVideoFormat_ARGB32, MFVideoFormat_NV12, MFVideoFormat_RGB24, MFVideoFormat_RGB32,
        MFVideoFormat_YUY2,
    };
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::core::{GUID, HRESULT, Interface, PWSTR};

    const E_ACCESSDENIED_CODE: HRESULT = HRESULT(0x80070005_u32 as i32);
    const MF_E_VIDEO_RECORDING_DEVICE_IN_USE: i32 = 0xC00D3E87_u32 as i32;
    const MF_E_HW_MFT_FAILED_START_STREAMING: i32 = 0xC00D3704_u32 as i32;
    const ERROR_GEN_FAILURE_CODE: i32 = 0x8007001F_u32 as i32;

    pub struct ComMtaGuard {
        should_uninit: bool,
    }

    impl ComMtaGuard {
        pub fn new() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // S_OK or S_FALSE both require a balanced CoUninitialize call
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr.0 == 0x80010106_u32 as i32 {
                // RPC_E_CHANGED_MODE: COM already initialized on thread in another mode
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(format!("CoInitializeEx failed: 0x{:08X}", hr.0 as u32))
            }
        }
    }

    impl Drop for ComMtaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub struct MfSessionGuard;

    impl MfSessionGuard {
        pub fn new() -> Result<Self, String> {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|e| format!("MFStartup failed: {e}"))?;
            Ok(Self)
        }
    }

    impl Drop for MfSessionGuard {
        fn drop(&mut self) {
            let _ = unsafe { MFShutdown() };
        }
    }

    struct CoTaskStrGuard(PWSTR);

    impl Drop for CoTaskStrGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(Some(self.0.0 as *const c_void)) };
            }
        }
    }

    struct BufferUnlockGuard<'a>(&'a IMFMediaBuffer);

    impl Drop for BufferUnlockGuard<'_> {
        fn drop(&mut self) {
            let _ = unsafe { self.0.Unlock() };
        }
    }

    struct Buffer2DUnlockGuard<'a>(&'a IMF2DBuffer);

    impl Drop for Buffer2DUnlockGuard<'_> {
        fn drop(&mut self) {
            let _ = unsafe { self.0.Unlock2D() };
        }
    }

    fn format_mf_error(prefix: &str, err: &windows::core::Error) -> String {
        let code = err.code();
        if code == E_ACCESSDENIED_CODE {
            return format!(
                "{prefix}: Windows denied camera access. Check Windows Settings -> Privacy & security -> Camera and allow desktop apps."
            );
        }
        if matches!(
            code.0,
            MF_E_VIDEO_RECORDING_DEVICE_IN_USE
                | MF_E_HW_MFT_FAILED_START_STREAMING
                | ERROR_GEN_FAILURE_CODE
        ) {
            return format!(
                "{prefix}: Camera may be busy in another app (Zoom, Discord, OBS, Teams) or disconnected (0x{:08X}).",
                code.0 as u32
            );
        }
        format!("{prefix}: {err}")
    }

    fn enum_video_devices_mf() -> Result<Vec<(String, IMFActivate)>, String> {
        let mut attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs, 1) }
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
        unsafe {
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
        }
        .map_err(|e| format!("SetGUID(VIDCAP) failed: {e}"))?;

        let mut pp_devices: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe { MFEnumDeviceSources(&attrs, &mut pp_devices, &mut count) }
            .map_err(|e| format!("MFEnumDeviceSources failed: {e}"))?;

        if count == 0 || pp_devices.is_null() {
            if !pp_devices.is_null() {
                unsafe { CoTaskMemFree(Some(pp_devices as *const c_void)) };
            }
            return Ok(Vec::new());
        }

        let mut raw_activates = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let act_opt = unsafe { std::ptr::read(pp_devices.add(i)) };
            if let Some(act) = act_opt {
                raw_activates.push(act);
            }
        }
        unsafe { CoTaskMemFree(Some(pp_devices as *const c_void)) };

        let mut seen_counts: HashMap<String, usize> = HashMap::new();
        let mut out = Vec::with_capacity(raw_activates.len());
        for (idx, act) in raw_activates.into_iter().enumerate() {
            let base_name =
                read_friendly_name(&act).unwrap_or_else(|| format!("Camera {}", idx + 1));
            let entry_count = seen_counts.entry(base_name.clone()).or_insert(0);
            *entry_count += 1;
            let unique_name = if *entry_count == 1 {
                base_name
            } else {
                format!("{base_name} (#{})", *entry_count)
            };
            out.push((unique_name, act));
        }
        Ok(out)
    }

    fn read_friendly_name(act: &IMFActivate) -> Option<String> {
        let mut ptr = PWSTR::null();
        let mut len: u32 = 0;
        unsafe {
            act.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut ptr, &mut len)
        }
        .ok()?;
        let _guard = CoTaskStrGuard(ptr);
        if ptr.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr.0, len as usize) };
        let name = String::from_utf16_lossy(slice).trim().to_string();
        if name.is_empty() { None } else { Some(name) }
    }

    pub fn list_video_devices() -> Result<Vec<String>, String> {
        Ok(enum_video_devices_mf()?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    fn pick_device(
        devices: Vec<(String, IMFActivate)>,
        pref: Option<&str>,
    ) -> Result<(String, IMFActivate), String> {
        if devices.is_empty() {
            return Err("No webcam or camera detected on this computer.".to_string());
        }
        let target = pref.map(str::trim).filter(|s| !s.is_empty());
        if let Some(t) = target {
            let t_lower = t.to_lowercase();
            if let Some(pos) = devices
                .iter()
                .position(|(n, _)| n.to_lowercase() == t_lower)
            {
                return Ok(devices.into_iter().nth(pos).unwrap());
            }
            if let Some(pos) = devices
                .iter()
                .position(|(n, _)| n.to_lowercase().contains(&t_lower))
            {
                return Ok(devices.into_iter().nth(pos).unwrap());
            }
        }
        Ok(devices.into_iter().next().unwrap())
    }

    #[derive(Clone, Copy)]
    struct StreamFormat {
        width: u32,
        height: u32,
        subtype: GUID,
        default_stride: i32,
    }

    fn read_stream_format(
        reader: &IMFSourceReader,
        stream_idx: u32,
    ) -> Result<StreamFormat, String> {
        let mt: IMFMediaType = unsafe { reader.GetCurrentMediaType(stream_idx) }
            .map_err(|e| format!("GetCurrentMediaType failed: {e}"))?;
        let frame_size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|e| format!("MF_MT_FRAME_SIZE failed: {e}"))?;
        let width = (frame_size >> 32) as u32;
        let height = (frame_size & 0xFFFF_FFFF) as u32;
        if width == 0 || height == 0 {
            return Err(format!("Invalid camera frame dimensions: {width}x{height}"));
        }
        let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }
            .map_err(|e| format!("MF_MT_SUBTYPE failed: {e}"))?;
        let default_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| v as i32)
            .unwrap_or((width * 4) as i32);
        Ok(StreamFormat {
            width,
            height,
            subtype,
            default_stride,
        })
    }

    pub struct CameraSession {
        device_name: String,
        reader: Option<IMFSourceReader>,
        source: IMFMediaSource,
        activate: IMFActivate,
        stream_idx: u32,
        format: StreamFormat,
    }

    impl CameraSession {
        pub fn open(device_pref: Option<&str>) -> Result<Self, String> {
            let devices = enum_video_devices_mf()?;
            let (device_name, activate) = pick_device(devices, device_pref)?;

            let source: IMFMediaSource = unsafe { activate.ActivateObject() }
                .map_err(|e| format_mf_error(&format!("Cannot open '{device_name}'"), &e))?;

            let mut reader_attrs: Option<IMFAttributes> = None;
            unsafe { MFCreateAttributes(&mut reader_attrs, 1) }
                .map_err(|e| format!("MFCreateAttributes(reader) failed: {e}"))?;
            let reader_attrs =
                reader_attrs.ok_or_else(|| "MFCreateAttributes(reader) null".to_string())?;
            unsafe { reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }
                .map_err(|e| format!("SetUINT32(VIDEO_PROCESSING) failed: {e}"))?;

            let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source, &reader_attrs) }
                .map_err(|e| {
                    let _ = unsafe { source.Shutdown() };
                    let _ = unsafe { activate.ShutdownObject() };
                    format_mf_error(&format!("Cannot start stream for '{device_name}'"), &e)
                })?;

            let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let _ = unsafe { reader.SetStreamSelection(stream_idx, true) };

            let mut negotiated = false;
            for candidate_subtype in [
                MFVideoFormat_RGB32,
                MFVideoFormat_ARGB32,
                MFVideoFormat_RGB24,
                MFVideoFormat_YUY2,
                MFVideoFormat_NV12,
            ] {
                if let Ok(req_type) = unsafe { MFCreateMediaType() } {
                    let _ = unsafe { req_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) };
                    let _ = unsafe { req_type.SetGUID(&MF_MT_SUBTYPE, &candidate_subtype) };
                    if unsafe { reader.SetCurrentMediaType(stream_idx, None, &req_type) }.is_ok() {
                        negotiated = true;
                        break;
                    }
                }
            }

            if !negotiated {
                tracing::warn!(
                    "camera '{device_name}' could not switch to RGB/YUV subtype; keeping device default"
                );
            }

            let format = match read_stream_format(&reader, stream_idx) {
                Ok(f) => f,
                Err(e) => {
                    drop(reader);
                    let _ = unsafe { source.Shutdown() };
                    let _ = unsafe { activate.ShutdownObject() };
                    return Err(e);
                }
            };

            tracing::debug!(
                "camera opened '{}' ({}x{}, subtype={:?}, stride={})",
                device_name,
                format.width,
                format.height,
                format.subtype,
                format.default_stride
            );

            Ok(Self {
                device_name,
                reader: Some(reader),
                source,
                activate,
                stream_idx,
                format,
            })
        }

        pub fn device_name(&self) -> &str {
            &self.device_name
        }

        pub fn read_rgba_frame(&mut self) -> Result<(Vec<u8>, u32, u32), String> {
            let reader = self
                .reader
                .as_ref()
                .ok_or_else(|| "Camera session is closed.".to_string())?;
            let deadline = Instant::now() + Duration::from_millis(2500);
            let mut sample_opt: Option<IMFSample> = None;

            for _ in 0..45 {
                let mut actual_idx: u32 = 0;
                let mut flags: u32 = 0;
                let mut timestamp: i64 = 0;
                let mut sample: Option<IMFSample> = None;

                unsafe {
                    reader.ReadSample(
                        self.stream_idx,
                        0,
                        Some(&mut actual_idx),
                        Some(&mut flags),
                        Some(&mut timestamp),
                        Some(&mut sample),
                    )
                }
                .map_err(|e| format_mf_error("Camera ReadSample failed", &e))?;

                if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                    self.format = read_stream_format(reader, self.stream_idx)?;
                }
                if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    return Err("Camera stream ended unexpectedly.".to_string());
                }
                if let Some(s) = sample {
                    sample_opt = Some(s);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }

            let sample = sample_opt
                .ok_or_else(|| "Timed out waiting for a frame from the camera.".to_string())?;
            let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?;

            let w = self.format.width;
            let h = self.format.height;
            let subtype = self.format.subtype;

            if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                let mut scanline0: *mut u8 = std::ptr::null_mut();
                let mut pitch: i32 = 0;
                unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }
                    .map_err(|e| format!("Lock2D failed: {e}"))?;
                let _unlock = Buffer2DUnlockGuard(&buf2d);
                if scanline0.is_null() {
                    return Err("Camera returned null 2D scanline pointer.".to_string());
                }
                return convert_strided_pixels(scanline0, pitch, w, h, subtype, None);
            }

            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len: u32 = 0;
            unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
                .map_err(|e| format!("Buffer Lock failed: {e}"))?;
            let _unlock = BufferUnlockGuard(&buffer);
            if ptr.is_null() || cur_len == 0 {
                return Err("Camera returned an empty video buffer.".to_string());
            }

            let stride = self.format.default_stride;
            let row0 = if stride < 0 {
                let abs_stride = stride.unsigned_abs() as usize;
                let needed = abs_stride * (h as usize);
                if (cur_len as usize) < needed {
                    return Err(
                        "Camera buffer smaller than bottom-up stride dimensions.".to_string()
                    );
                }
                unsafe { ptr.add(abs_stride * ((h as usize).saturating_sub(1))) }
            } else {
                ptr
            };

            let slice = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
            convert_strided_pixels(row0, stride, w, h, subtype, Some(slice))
        }
    }

    impl Drop for CameraSession {
        fn drop(&mut self) {
            drop(self.reader.take());
            let _ = unsafe { self.source.Shutdown() };
            let _ = unsafe { self.activate.ShutdownObject() };
        }
    }

    fn convert_strided_pixels(
        row0: *mut u8,
        stride: i32,
        width: u32,
        height: u32,
        subtype: GUID,
        contiguous_opt: Option<&[u8]>,
    ) -> Result<(Vec<u8>, u32, u32), String> {
        let w = width as usize;
        let h = height as usize;
        let is_rgb32 = subtype == MFVideoFormat_RGB32;
        let is_argb32 = subtype == MFVideoFormat_ARGB32;

        if is_rgb32 || is_argb32 {
            let mut out = Vec::with_capacity(w * h * 4);
            let row_bytes = w * 4;
            for y in 0..h {
                let row_ptr = unsafe { row0.offset((y as isize) * (stride as isize)) };
                let row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                bgra_buffer_to_rgba(row, width, 1, row_bytes as i32, is_rgb32, &mut out);
            }
            return Ok((out, width, height));
        }

        if subtype == MFVideoFormat_RGB24 {
            let mut out = Vec::with_capacity(w * h * 4);
            let row_bytes = w * 3;
            for y in 0..h {
                let row_ptr = unsafe { row0.offset((y as isize) * (stride as isize)) };
                let row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                rgb24_buffer_to_rgba(row, width, 1, row_bytes as i32, &mut out);
            }
            return Ok((out, width, height));
        }

        if subtype == MFVideoFormat_YUY2 {
            let mut out = Vec::with_capacity(w * h * 4);
            let row_bytes = w * 2;
            for y in 0..h {
                let row_ptr = unsafe { row0.offset((y as isize) * (stride as isize)) };
                let row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                yuy2_buffer_to_rgba(row, width, 1, row_bytes as i32, &mut out);
            }
            return Ok((out, width, height));
        }

        if subtype == MFVideoFormat_NV12 {
            let buf = match contiguous_opt {
                Some(b) => b,
                None => {
                    let y_stride = stride.unsigned_abs() as usize;
                    let total = y_stride * h + y_stride * h.div_ceil(2);
                    unsafe { std::slice::from_raw_parts(row0, total) }
                }
            };
            let y_stride = stride.unsigned_abs();
            let mut out = Vec::with_capacity(w * h * 4);
            nv12_buffer_to_rgba(buf, width, height, y_stride, &mut out)?;
            return Ok((out, width, height));
        }

        Err(format!("Unsupported camera pixel subtype: {subtype:?}"))
    }
}

pub fn mirror_rgba_horizontal(rgba: &mut [u8], width: u32, height: u32) {
    let w = width as usize;
    let h = height as usize;
    if w <= 1 || h == 0 || rgba.len() < w * h * 4 {
        return;
    }
    let row_bytes = w * 4;
    for y in 0..h {
        let row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..(w / 2) {
            let left = x * 4;
            let right = (w - 1 - x) * 4;
            for c in 0..4 {
                row.swap(left + c, right + c);
            }
        }
    }
}

pub fn bgra_buffer_to_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    opaque_alpha: bool,
    out: &mut Vec<u8>,
) {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let abs_stride = stride.unsigned_abs() as usize;
    out.reserve(w * h * 4);

    for y in 0..h {
        let row_idx = if stride < 0 { h - 1 - y } else { y };
        let start = row_idx * abs_stride;
        if start + row_bytes > src.len() {
            break;
        }
        let row = &src[start..start + row_bytes];
        for px in row.as_chunks::<4>().0 {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(if opaque_alpha { 255 } else { px[3] });
        }
    }
}

pub fn rgb24_buffer_to_rgba(src: &[u8], width: u32, height: u32, stride: i32, out: &mut Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 3;
    let abs_stride = stride.unsigned_abs() as usize;
    out.reserve(w * h * 4);

    for y in 0..h {
        let row_idx = if stride < 0 { h - 1 - y } else { y };
        let start = row_idx * abs_stride;
        if start + row_bytes > src.len() {
            break;
        }
        let row = &src[start..start + row_bytes];
        for px in row.as_chunks::<3>().0 {
            // Windows RGB24 is BGR byte order in memory
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(255);
        }
    }
}

#[inline]
fn yuv_to_rgb(y: i32, u: i32, v: i32) -> [u8; 3] {
    let c = y - 16;
    let d = u - 128;
    let e = v - 128;
    let r = (298 * c + 409 * e + 128) >> 8;
    let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    let b = (298 * c + 516 * d + 128) >> 8;
    [
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    ]
}

pub fn yuy2_buffer_to_rgba(src: &[u8], width: u32, height: u32, stride: i32, out: &mut Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let abs_stride = stride.unsigned_abs() as usize;
    out.reserve(w * h * 4);

    for y in 0..h {
        let row_idx = if stride < 0 { h - 1 - y } else { y };
        let start = row_idx * abs_stride;
        let row_bytes = w * 2;
        if start + row_bytes > src.len() {
            break;
        }
        let row = &src[start..start + row_bytes];
        let mut x = 0usize;
        for chunk in row.as_chunks::<4>().0 {
            let y0 = chunk[0] as i32;
            let u = chunk[1] as i32;
            let y1 = chunk[2] as i32;
            let v = chunk[3] as i32;
            if x < w {
                let rgb0 = yuv_to_rgb(y0, u, v);
                out.extend_from_slice(&[rgb0[0], rgb0[1], rgb0[2], 255]);
                x += 1;
            }
            if x < w {
                let rgb1 = yuv_to_rgb(y1, u, v);
                out.extend_from_slice(&[rgb1[0], rgb1[1], rgb1[2], 255]);
                x += 1;
            }
        }
    }
}

pub fn nv12_buffer_to_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    y_stride: u32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let w = width as usize;
    let h = height as usize;
    let stride = (y_stride as usize).max(w);
    let y_plane_size = stride * h;
    let uv_rows = h.div_ceil(2);
    let min_required = y_plane_size + uv_rows.saturating_sub(1) * stride + w.div_ceil(2) * 2;
    if src.len() < min_required {
        return Err("NV12 buffer smaller than expected dimensions.".to_string());
    }

    let (y_plane, uv_plane) = src.split_at(y_plane_size);
    out.reserve(w * h * 4);

    for row in 0..h {
        let y_row_off = row * stride;
        let uv_row_off = (row / 2) * stride;
        for col in 0..w {
            let y_val = y_plane[y_row_off + col] as i32;
            let uv_idx = uv_row_off + (col & !1);
            let u_val = uv_plane[uv_idx] as i32;
            let v_val = uv_plane[uv_idx + 1] as i32;
            let rgb = yuv_to_rgb(y_val, u_val, v_val);
            out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba_handles_positive_and_negative_stride() {
        // 2x2 image in BGRA:
        // row 0: Red (B=0, G=0, R=255, X=0), Green (B=0, G=255, R=0, X=0)
        // row 1: Blue (B=255, G=0, R=0, X=0), White (B=255, G=255, R=255, X=0)
        let top_down = vec![
            0, 0, 255, 0, 0, 255, 0, 0, //
            255, 0, 0, 0, 255, 255, 255, 0,
        ];
        let mut out_pos = Vec::new();
        bgra_buffer_to_rgba(&top_down, 2, 2, 8, true, &mut out_pos);
        assert_eq!(
            out_pos,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, //
                0, 0, 255, 255, 255, 255, 255, 255,
            ]
        );

        let bottom_up = vec![
            255, 0, 0, 128, 255, 255, 255, 128, //
            0, 0, 255, 128, 0, 255, 0, 128,
        ];
        let mut out_neg = Vec::new();
        bgra_buffer_to_rgba(&bottom_up, 2, 2, -8, true, &mut out_neg);
        assert_eq!(out_neg, out_pos);
    }

    #[test]
    fn mirror_rgba_horizontal_flips_pixels_without_corrupting_channels() {
        let mut buf = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, // row 0 (3 px)
            1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, // row 1 (3 px)
        ];
        mirror_rgba_horizontal(&mut buf, 3, 2);
        assert_eq!(
            buf,
            vec![
                70, 80, 90, 255, 40, 50, 60, 255, 10, 20, 30, 255, //
                7, 8, 9, 255, 4, 5, 6, 255, 1, 2, 3, 255,
            ]
        );
    }

    #[test]
    fn yuy2_and_nv12_converters_produce_valid_rgba() {
        // Y=235, U=128, V=128 -> near white
        let yuy2 = vec![235, 128, 16, 128];
        let mut out_yuy2 = Vec::new();
        yuy2_buffer_to_rgba(&yuy2, 2, 1, 4, &mut out_yuy2);
        assert_eq!(out_yuy2.len(), 8);
        assert!(out_yuy2[0] > 240 && out_yuy2[1] > 240 && out_yuy2[2] > 240);
        assert!(out_yuy2[4] < 15 && out_yuy2[5] < 15 && out_yuy2[6] < 15);
        assert_eq!(out_yuy2[3], 255);
        assert_eq!(out_yuy2[7], 255);

        // NV12 2x2: Y plane (4 bytes) + UV plane (2 bytes)
        let nv12 = vec![
            235, 16, //
            16, 235, //
            128, 128,
        ];
        let mut out_nv12 = Vec::new();
        nv12_buffer_to_rgba(&nv12, 2, 2, 2, &mut out_nv12).unwrap();
        assert_eq!(out_nv12.len(), 16);
        assert!(out_nv12[0] > 240);
        assert!(out_nv12[4] < 15);
        assert!(out_nv12[12] > 240);
    }

    #[test]
    fn luma_thumb_and_motion_diff_detects_scene_change() {
        let dark = vec![20u8; 64 * 48 * 4];
        let mut bright = vec![210u8; 64 * 48 * 4];
        for px in bright.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let t1 = preview_luma_thumb(&dark, 64, 48);
        let t2 = preview_luma_thumb(&dark, 64, 48);
        let t3 = preview_luma_thumb(&bright, 64, 48);
        assert_eq!(t1.len(), 32 * 24);
        assert!(mean_abs_diff(&t1, &t2) < 0.01);
        assert!(mean_abs_diff(&t1, &t3) > 100.0);
    }
}
