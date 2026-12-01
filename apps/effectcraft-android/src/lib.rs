//! EffectCraft on Android — the same desktop app, hosted by eframe's wgpu
//! Android backend (winit android-activity + Vulkan/GLES).
//!
//! All UI, engine, effects and automation code is shared with the desktop
//! build; this crate is only the OS shell.
#![cfg(target_os = "android")]

use android_activity::AndroidApp;

mod control_server;
pub mod diagnostics;
mod relay;

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("effectcraft"),
    );
    let data_dir = app.internal_data_path();
    diagnostics::init(data_dir.clone());
    diagnostics::add_breadcrumb("EffectCraft Android engine starting");

    if let Some(ref dir) = data_dir {
        let profile_dir = dir.join("profile");
        let _ = effectcraft_host::app_dirs::set_profile_root(profile_dir.clone());
        let _ = effectcraft_engine::render::disk_cache::set_profile_root(profile_dir);

        let fonts_dir = dir.join("fonts");
        let _ = std::fs::create_dir_all(&fonts_dir);
        std::thread::spawn(move || {
            effectcraft_text::fonts::add_source(&effectcraft_text::fonts::DirectorySource {
                dirs: vec!["/system/fonts".into(), "/product/fonts".into(), fonts_dir],
            });
            log::info!("effectcraft: system & custom font sources initialized");
        });
    }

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
    
    // Prevent screen sleep during long renders and playback
    app.set_window_flags(
        android_activity::WindowManagerFlags::KEEP_SCREEN_ON,
        android_activity::WindowManagerFlags::empty(),
    );

    options.android_app = Some(app);
    // Always-on agent control channel (loopback JSON-lines, fixed port) so the
    // relay — or adb forward — can drive the app. Requests run on the UI thread
    // between frames, exactly like the desktop `--control` server.
    let result = eframe::run_native(
        "EffectCraft",
        options,
        Box::new(move |cc| {
            effectcraft_ui_egui::framework::install(&cc.egui_ctx)?;
            let rx = control_server::start(9877, cc.egui_ctx.clone());
            let mut app = effectcraft_ui_egui::EffectcraftApp::new(session);
            app = app.with_control(rx);
            relay::spawn(data_dir);
            Ok(Box::new(app))
        }),
    );
    match &result {
        Ok(()) => {
            diagnostics::add_breadcrumb("eframe exited cleanly");
            log::info!("eframe exited cleanly; ending process");
        }
        Err(e) => {
            diagnostics::add_breadcrumb(format!("eframe exited with error: {e}"));
            log::error!("eframe exited: {e}");
        }
    }
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}
