#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use bluefeather_translator::app;
use bluefeather_translator::core::updater::cleanup_stale_update_files;
use bluefeather_translator::core::PRODUCT_NAME;
use bluefeather_translator::platform::lifecycle::{
    install_crash_hook, SingleInstance, StartupRegistration,
};
use bluefeather_translator::ui::dialogs::show_error;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

fn main() {
    install_crash_hook();

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let has_flag = |flag: &str| args.iter().any(|a| a.eq_ignore_ascii_case(flag));

    if has_flag("--migrate-startup") {
        let _ = StartupRegistration::current().migrate_legacy(true);
        return;
    }
    if has_flag("--remove-startup") {
        let _ = StartupRegistration::current().set_enabled(false);
        return;
    }

    let background = has_flag("--background");
    let after_update = has_flag("--after-update");

    let instance = match SingleInstance::acquire_with_wait(if after_update { 6000 } else { 0 }) {
        Ok(inst) => inst,
        Err(err) => {
            show_error(HWND::default(), PRODUCT_NAME, &err);
            std::process::exit(1);
        }
    };
    if !instance.is_primary {
        if !background {
            instance.notify_primary();
        }
        return;
    }

    if let Ok(exe) = std::env::current_exe() {
        cleanup_stale_update_files(&exe);
    }

    if let Err(err) = app::run(instance, background) {
        show_error(HWND::default(), PRODUCT_NAME, &err);
        std::process::exit(1);
    }
}
