//! EffectCraft on Android — the same desktop app, hosted by eframe's wgpu
//! Android backend (winit android-activity + Vulkan/GLES).
//!
//! All UI, engine, effects and automation code is shared with the desktop
//! build; this crate is only the OS shell.
#![cfg(target_os = "android")]

use android_activity::AndroidApp;

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("effectcraft"),
    );
    log::info!("effectcraft android {}: starting", env!("CARGO_PKG_VERSION"));
    let session = effectcraft_host::session();
    let mut options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    // Vulkan first (all real devices), GLES as fallback (emulators with
    // broken Vulkan drivers).
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut cn) = options.wgpu_options.wgpu_setup {
        cn.instance_descriptor.backends =
            eframe::wgpu::Backends::VULKAN | eframe::wgpu::Backends::GL;
    }
    options.android_app = Some(app);
    let result = eframe::run_native(
        "EffectCraft",
        options,
        Box::new(move |cc| {
            effectcraft_ui_egui::framework::install(&cc.egui_ctx)?;
            Ok(Box::new(effectcraft_ui_egui::EffectcraftApp::new(session)))
        }),
    );
    match &result {
        Ok(()) => log::info!("eframe exited cleanly; ending process"),
        Err(e) => log::error!("eframe exited: {e}"),
    }
    // winit can only create one EventLoop per process, and Android may relaunch
    // the activity in the SAME process. Exit so the next launch starts fresh.
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}
