//! EffectCraft on Android — the same desktop app, hosted by eframe's wgpu
//! Android backend (winit android-activity + Vulkan/GLES).
//!
//! All UI, engine, effects and automation code is shared with the desktop
//! build; this crate is only the OS shell.
#![cfg(target_os = "android")]

use android_activity::AndroidApp;
use serde_json::json;

mod audio_out;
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

    let mut session = effectcraft_host::session();

    // Goal 1 & 2: RAM-aware cache budgets & bounded H.264 decoder cap
    session.footage_cap = Some(usize::try_from(effectcraft_engine::prefs::HEADLESS_MEDIA_CACHE).unwrap_or(usize::MAX));
    session.apply_cache_budgets();
    session.take_memory_reading(effectcraft_engine::sysinfo::memory());

    // Goal 4: Profile directory, fonts and settings parity
    if let Some(ref dir) = data_dir {
        let profile_dir = dir.join("profile");
        let _ = std::fs::create_dir_all(&profile_dir);
        let _ = effectcraft_host::app_dirs::set_profile_root(profile_dir.clone());
        let _ = effectcraft_engine::render::disk_cache::set_profile_root(profile_dir.clone());

        session.config = Some(std::sync::Arc::new(effectcraft_engine::config::DirConfig::new(profile_dir.clone())));
        session.check_footage_on_open = true;
        session.autosave.background = true;
        session.load_settings();

        let renders_dir = dir.join("renders");
        let _ = std::fs::create_dir_all(&renders_dir);
        if session.prefs.export.default_output_folder.is_empty() {
            session.prefs.export.default_output_folder = renders_dir.to_string_lossy().into_owned();
        }

        let plugins_dir = profile_dir.join(effectcraft_engine::commands::PLUGINS_DIR);
        if plugins_dir.is_dir() {
            let _ = session.execute("effect.plugins.load", json!({"folder": plugins_dir.to_string_lossy()}));
            if let Err(e) = session.execute("library.loadInstalled", json!({})) {
                log::warn!("plug-in library: {e}");
            }
        }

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

    // Goal 3: Vulkan memory hints, low latency surface & device limits
    let mut options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(),
        ..Default::default()
    };
    
    // Prevent screen sleep during long renders and playback
    app.set_window_flags(
        android_activity::WindowManagerFlags::KEEP_SCREEN_ON,
        android_activity::WindowManagerFlags::empty(),
    );

    options.android_app = Some(app);

    // Goal 4: Generic Project Auto-Recovery
    if let Some(ref dir) = data_dir {
        let active_ptr = dir.join("active_project.txt");
        let project_to_open = if let Ok(p_str) = std::fs::read_to_string(&active_ptr) {
            let p = std::path::PathBuf::from(p_str.trim());
            if p.exists() { Some(p) } else { None }
        } else {
            let default_p = dir.join("LOTM_PROJECT.ec");
            if default_p.exists() { Some(default_p) } else { None }
        };

        if let Some(p) = project_to_open {
            log::info!("auto-recovery: restoring project from {}", p.display());
            let _ = session.execute("file.open", json!({ "path": p }));
        }
    }

    // Always-on agent control channel (loopback JSON-lines, fixed port) so the
    // relay — or adb forward — can drive the app. Requests run on the UI thread
    // between frames, exactly like the desktop `--control` server.
    let result = eframe::run_native(
        "EffectCraft",
        options,
        Box::new(move |cc| {
            effectcraft_ui_egui::framework::install(&cc.egui_ctx)?;
            effectcraft_ui_egui::EffectcraftApp::install_ime_reset_hooks(&cc.egui_ctx);

            // Goal 3: GpuFailureBridge
            let gpu_failures = effectcraft_ui_egui::gpu_failure::GpuFailureBridge::new(&cc.egui_ctx);
            if let Some(rs) = &cc.wgpu_render_state {
                let errors = gpu_failures.clone();
                rs.device.on_uncaptured_error(std::sync::Arc::new(move |error| {
                    let message = format!("uncaptured GPU error: {error}");
                    if errors.report(&message, false) {
                        log::error!("{message}");
                    }
                }));
                let lost = gpu_failures.clone();
                rs.device.set_device_lost_callback(move |reason, message| {
                    lost.report(&format!("GPU device lost ({reason:?}): {message}"), true);
                });
            }

            let rx = control_server::start(9877, cc.egui_ctx.clone());

            // Persistent background pump: keep egui & control channel responsive in split-screen / background
            let bg_ctx = cc.egui_ctx.clone();
            std::thread::Builder::new()
                .name("ec-bg-pump".into())
                .spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    bg_ctx.request_repaint();
                })
                .ok();

            let mut app = effectcraft_ui_egui::EffectcraftApp::new(session);
            app.set_gpu_failure_bridge(gpu_failures);

            // Goal 5: Live timeline audio preview via cpal
            app.hooks.audio_device = Some(Box::new(audio_out::open));
            app.hooks.audio_devices = Some(Box::new(audio_out::devices));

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

/// Vulkan/GLES surface & device configuration with low latency and immediate memory usage hints.
fn wgpu_options() -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::WgpuSetup;
    let mut config = eframe::WgpuConfiguration::default().with_surface_config(eframe::SurfaceConfig::LOW_LATENCY);
    if let WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
        setup.instance_descriptor.backends = eframe::wgpu::Backends::VULKAN | eframe::wgpu::Backends::GL;
        setup.instance_descriptor.flags = setup
            .instance_descriptor
            .flags
            .difference(eframe::wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL)
            .with_env();
        setup.device_descriptor = std::sync::Arc::new(|adapter| eframe::wgpu::DeviceDescriptor {
            label: Some("EffectCraft Android device"),
            required_limits: eframe::wgpu::Limits {
                max_texture_dimension_2d: adapter.limits().max_texture_dimension_2d.min(16384),
                ..adapter.limits()
            },
            memory_hints: eframe::wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        });
    }
    config
}
