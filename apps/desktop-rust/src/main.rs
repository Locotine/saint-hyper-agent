// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = saint_desktop_lib::maybe_run_ssh_askpass_helper() {
        std::process::exit(code);
    }
    saint_desktop_lib::run();
}
