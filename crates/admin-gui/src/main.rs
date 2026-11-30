//! The graphical client of the administration server of the Obstacle API.
//!
//! The user logs in with the key file an admin gave them, then manages the events and the maps
//! of their editions. Every change goes through the administration server (see `admin-server`),
//! which checks the permissions of the user and applies the change entirely or not at all.

mod app;
mod client;
mod task;
mod text;
mod time;
mod ui;

fn main() -> eframe::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    // The requests run on this runtime, so that the interface never waits for the network.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("cannot start the Tokio runtime");

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Obstacle administration")
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([800.0, 500.0]),
        ..Default::default()
    };

    let handle = runtime.handle().clone();
    eframe::run_native(
        "obstacle-admin",
        options,
        Box::new(move |cc| Ok(Box::new(app::AdminApp::new(cc, handle)))),
    )
}
