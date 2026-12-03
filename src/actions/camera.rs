use serde_json::Value;
use tokio::sync::broadcast;

use crate::AppEvent;
use crate::camera::CameraHandle;
use crate::config::ApiConfig;
use crate::tools::{ToolRegistry, ToolResult};
use crate::util::encode_rgba_to_jpeg;

use super::{param, tool};

const CAMERA_LOOK_MAX_DIM: u32 = 1024;
const CAMERA_LOOK_JPEG_QUALITY: u8 = 82;

pub fn register(
    registry: &mut ToolRegistry,
    event_tx: broadcast::Sender<AppEvent>,
    camera: CameraHandle,
) {
    registry.register(
        tool(
            "camera_look",
            "Look through the user's webcam/camera to see the user, their room, an object they \
             are holding, or physical paper/notes held in front of the camera. Briefly opens the \
             webcam, captures one sharp frame, and closes the camera immediately unless Live Camera \
             mode is already active. NEVER call this for content on the computer screen (use \
             screen_process or study_solve(source='screen') instead). For solving paper homework or \
             analyzing a physical drawing on the Study Visual board, use study_solve or \
             study_board with source='camera'.",
            vec![(
                "question",
                param(
                    "question",
                    "string",
                    "Optional short description of what the user wants Boogie to look at via the webcam",
                ),
            )],
            vec![],
        ),
        Box::new(move |args| {
            let tx = event_tx.clone();
            let cam = camera.clone();
            Box::pin(camera_look_handler(args, tx, cam))
        }),
    );
}

async fn camera_look_handler(
    args: Value,
    event_tx: broadcast::Sender<AppEvent>,
    camera: CameraHandle,
) -> ToolResult {
    let question = args
        .get("question")
        .and_then(|v| v.as_str())
        .unwrap_or("Describe or answer what is visible on the webcam.")
        .trim()
        .to_string();

    let cfg_opt = ApiConfig::load().ok();
    if cfg_opt.as_ref().is_some_and(|c| !c.camera_enabled()) {
        return ToolResult::err(
            "Camera access is disabled in Settings. Tell the user they can turn on 'Allow Camera / Webcam access' in Settings.",
        );
    }

    let device = cfg_opt.and_then(|c| c.camera_device);
    let snap = match camera.capture_snapshot(device).await {
        Ok(s) => s,
        Err(e) => return ToolResult::err(e),
    };

    let _ = event_tx.send(AppEvent::PlayChime(crate::ChimeKind::ScreenCaptured));
    let cap_id = crate::actions::study::next_capture_seq();
    let dev_name = snap.device_name.clone();

    let encoded = tokio::task::spawn_blocking(move || {
        encode_rgba_to_jpeg(
            &snap.rgba,
            snap.width,
            snap.height,
            CAMERA_LOOK_MAX_DIM,
            CAMERA_LOOK_JPEG_QUALITY,
        )
    })
    .await;

    match encoded {
        Ok(Ok((jpeg, out_w, out_h))) => {
            let kb = jpeg.len() / 1024;
            let _ = event_tx.send(AppEvent::Log(format!(
                "Camera [webcam #{cap_id}]: Captured {dev_name} ({out_w}x{out_h}, {kb} KB)"
            )));
            ToolResult::ok_with_image(
                format!(
                    "[WEBCAM FRAME #{cap_id} ({dev_name}, {out_w}x{out_h}, {kb} KB JPEG) — \
                     THIS IS FROM THE USER'S WEBCAM SHOWING THE USER / THEIR ROOM / WHAT THEY ARE HOLDING, \
                     NOT THEIR COMPUTER SCREEN. Ignore older frames. Request: '{question}'. \
                     Speak aloud naturally and concisely in the user's language (no markdown or LaTeX). \
                     DO NOT call camera_look, study_solve, screen_process, clipboard_read, or any other tool — this webcam frame is ALREADY attached right here; answer aloud directly from this image.]"
                ),
                jpeg,
            )
        }
        Ok(Err(e)) => ToolResult::err(format!("webcam jpeg encode: {e}")),
        Err(e) => ToolResult::err(format!("webcam encode task failed: {e}")),
    }
}
