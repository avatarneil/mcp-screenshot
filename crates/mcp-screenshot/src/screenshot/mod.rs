use std::future::Future;
use std::pin::Pin;

/// Successful screenshot capture payload that can be returned to an MCP caller.
#[derive(Debug, Clone)]
pub struct ScreenshotData {
    pub image_base64: String,
    pub mime: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl ScreenshotData {
    pub fn new(image_base64: String, mime: impl Into<String>) -> Self {
        Self {
            image_base64,
            mime: mime.into(),
            width: None,
            height: None,
        }
    }

    pub fn with_dimensions(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }
}

/// Result alias for the screenshot capture flow.
pub type ScreenshotResult = Result<ScreenshotData, ScreenshotError>;

/// Unified error type for the screenshot provider.
#[derive(Debug, thiserror::Error)]
pub enum ScreenshotError {
    #[error("screenshot capture was cancelled by the user")]
    Cancelled,
    #[error("screenshot capture timed out")]
    Timeout,
    #[error("screenshot capture failed: {reason}")]
    Failed { reason: String },
    #[error("screenshot capture is not available on this platform")]
    NotAvailable,
    #[error("screen recording permission not granted")]
    PermissionDenied,
}

/// Trait describing the interface a screenshot provider must implement.
pub trait ScreenshotProvider: Send + Sync {
    fn request_screenshot(&self) -> Pin<Box<dyn Future<Output = ScreenshotResult> + Send>>;
}

/// Default provider used on unsupported platforms (or before the platform-specific
/// implementation is fully wired). Always returns a `NotAvailable` error.
#[derive(Debug, Default)]
pub struct UnavailableProvider;

impl ScreenshotProvider for UnavailableProvider {
    fn request_screenshot(&self) -> Pin<Box<dyn Future<Output = ScreenshotResult> + Send>> {
        Box::pin(async { Err(ScreenshotError::NotAvailable) })
    }
}
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::MacScreenshotProvider;
