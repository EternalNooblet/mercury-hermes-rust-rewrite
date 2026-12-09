#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: this is the binary entry point, before any worker threads start.
    unsafe { hermes_desktop::capture_launch_environment() };
    hermes_cliproxyapi_plugin::register();
    Ok(hermes_desktop::run()?)
}
