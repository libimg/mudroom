#![forbid(unsafe_code)]

//! Thin Tauri 2 desktop shell running `mudroom_server::MudroomRuntime` in-process
//! (zero HTTP server / zero TCP port) over the embedded shared `web/` UI.

#[cfg(feature = "native-webview")]
mod app;
pub mod desktop;

pub fn run() -> anyhow::Result<()> {
    #[cfg(feature = "native-webview")]
    {
        app::run_app()
    }
    #[cfg(not(feature = "native-webview"))]
    {
        anyhow::bail!("mudroom-desktop was built without the `native-webview` feature")
    }
}
