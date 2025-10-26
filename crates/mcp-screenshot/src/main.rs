mod mcp;
mod screenshot;

use crate::mcp::Server;
#[cfg(target_os = "macos")]
use crate::screenshot::MacScreenshotProvider;
use crate::screenshot::ScreenshotProvider;
#[cfg(not(target_os = "macos"))]
use crate::screenshot::UnavailableProvider;
use std::sync::Arc;
use tracing_subscriber::util::SubscriberInitExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(false)
        .finish()
        .init();

    let mut server = Server::new(build_provider());
    server.run().await
}

#[cfg(target_os = "macos")]
fn build_provider() -> Arc<dyn ScreenshotProvider> {
    Arc::new(MacScreenshotProvider::new())
}

#[cfg(not(target_os = "macos"))]
fn build_provider() -> Arc<dyn ScreenshotProvider> {
    Arc::new(UnavailableProvider::default())
}
