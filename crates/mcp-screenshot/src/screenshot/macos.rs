use super::{ScreenshotData, ScreenshotError, ScreenshotProvider, ScreenshotResult};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(120);

pub struct MacScreenshotProvider {
    dispatcher: Sender<UiCommand>,
    busy: Arc<AtomicBool>,
}

impl MacScreenshotProvider {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(false));
        spawn_ui_thread(rx, busy.clone());

        Self {
            dispatcher: tx,
            busy,
        }
    }
}

impl ScreenshotProvider for MacScreenshotProvider {
    fn request_screenshot(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ScreenshotResult> + Send>> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Box::pin(async {
                Err(ScreenshotError::Failed {
                    reason: "another screenshot capture is already running".to_string(),
                })
            });
        }

        let (tx, rx) = oneshot::channel();
        if let Err(err) = self.dispatcher.send(UiCommand::Capture { responder: tx }) {
            self.busy.store(false, Ordering::SeqCst);
            return Box::pin(async move {
                Err(ScreenshotError::Failed {
                    reason: format!("failed to dispatch capture request: {err}"),
                })
            });
        }

        let busy_flag = self.busy.clone();
        Box::pin(async move {
            let _guard = BusyGuard::new(busy_flag);
            match rx.await {
                Ok(result) => result,
                Err(_) => Err(ScreenshotError::Failed {
                    reason: "screenshot UI thread stopped unexpectedly".to_string(),
                }),
            }
        })
    }
}

struct BusyGuard {
    flag: Arc<AtomicBool>,
}

impl BusyGuard {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self { flag }
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

enum UiCommand {
    Capture {
        responder: oneshot::Sender<ScreenshotResult>,
    },
}

fn spawn_ui_thread(rx: Receiver<UiCommand>, busy: Arc<AtomicBool>) {
    std::thread::Builder::new()
        .name("macos-screenshot-ui".to_string())
        .spawn(move || ui_main(rx, busy))
        .expect("failed to spawn macOS screenshot thread");
}

fn ui_main(rx: Receiver<UiCommand>, busy: Arc<AtomicBool>) {
    for command in rx {
        match command {
            UiCommand::Capture { responder } => {
                let result = perform_capture();
                if responder.send(result).is_err() {
                    busy.store(false, Ordering::SeqCst);
                }
            }
        }
    }
}

fn perform_capture() -> ScreenshotResult {
    if !prompt_user()? {
        return Err(ScreenshotError::Cancelled);
    }

    let png_bytes = run_screencapture()?;
    let encoded = BASE64_STANDARD.encode(&png_bytes);

    let mut data = ScreenshotData::new(encoded, "image/png");
    if let Some((width, height)) = extract_png_dimensions(&png_bytes) {
        data = data.with_dimensions(width, height);
    }

    Ok(data)
}

fn prompt_user() -> Result<bool, ScreenshotError> {
    let script = r#"tell application "System Events"
        activate
        display dialog "An agent is requesting a screenshot. Click Capture to continue or Cancel to decline." buttons {"Cancel", "Capture"} default button "Capture"
    end tell"#;

    let status = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|err| ScreenshotError::Failed {
            reason: format!("failed to present confirmation dialog: {err}"),
        })?;

    Ok(status.success())
}

fn run_screencapture() -> Result<Vec<u8>, ScreenshotError> {
    let target_file = temp_png_path();

    let mut command = Command::new("/usr/sbin/screencapture");
    command
        .arg("-i")
        .arg("-t")
        .arg("png")
        .arg("-x")
        .arg(&target_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let start = std::time::Instant::now();
    let mut child = command.spawn().map_err(|err| ScreenshotError::Failed {
        reason: format!("failed to launch screencapture: {err}"),
    })?;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    break;
                }

                cleanup_file(&target_file);

                return if let Some(code) = status.code() {
                    match code {
                        1 => Err(ScreenshotError::Cancelled),
                        2 => Err(ScreenshotError::PermissionDenied),
                        other => Err(ScreenshotError::Failed {
                            reason: format!("screencapture exited with code {other}"),
                        }),
                    }
                } else {
                    Err(ScreenshotError::Failed {
                        reason: "screencapture terminated by signal".to_string(),
                    })
                };
            }
            Ok(None) => {
                if start.elapsed() > SCREENSHOT_TIMEOUT {
                    let _ = child.kill();
                    cleanup_file(&target_file);
                    return Err(ScreenshotError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                let _ = child.kill();
                cleanup_file(&target_file);
                return Err(ScreenshotError::Failed {
                    reason: format!("failed to monitor screencapture: {err}"),
                });
            }
        }
    }

    let data = std::fs::read(&target_file).map_err(|err| ScreenshotError::Failed {
        reason: format!("failed to read screenshot file: {err}"),
    })?;
    cleanup_file(&target_file);

    if data.is_empty() {
        return Err(ScreenshotError::Failed {
            reason: "captured screenshot file was empty".to_string(),
        });
    }

    Ok(data)
}

fn temp_png_path() -> PathBuf {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let file_name = format!("mcp_screenshot_{}.png", now.as_millis());
    std::env::temp_dir().join(file_name)
}

fn cleanup_file(path: &PathBuf) {
    if let Err(err) = std::fs::remove_file(path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                "failed to remove temporary screenshot file {}: {err}",
                path.display()
            );
        }
    }
}

fn extract_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_HEADER: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.len() < 24 || bytes[..8] != PNG_HEADER {
        return None;
    }

    // Ensure the first chunk is IHDR before reading dimensions.
    if &bytes[12..16] != b"IHDR" {
        return None;
    }

    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((width, height))
}
