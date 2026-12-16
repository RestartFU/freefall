//! Shared session and desktop support for freefall.
mod actions;
pub mod auth;
pub mod backend;
pub mod bar;
mod brand;
pub mod browser;
mod cursor;
pub mod demo;
pub mod discord;
pub mod gnome_overlay;
mod ink;
mod memory;
pub mod native;
pub mod opencode;
pub mod options;
mod overlay;
mod process;
pub mod protocol;
mod readback;
mod renderer;
mod sandbox;
pub mod session;
pub mod wake;

#[cfg(unix)]
async fn interrupt() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn interrupt() -> anyhow::Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}
