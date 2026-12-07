#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use bluefeather_translator::app;
use bluefeather_translator::core::PRODUCT_NAME;
use bluefeather_translator::platform::lifecycle::{SingleInstance, StartupRegistration};
use bluefeather_translator::ui::dialogs::show_error;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

fn main() {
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

    let instance = match SingleInstance::acquire() {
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

    if let Err(err) = app::run(instance, background) {
        show_error(HWND::default(), PRODUCT_NAME, &err);
        std::process::exit(1);
    }
}
