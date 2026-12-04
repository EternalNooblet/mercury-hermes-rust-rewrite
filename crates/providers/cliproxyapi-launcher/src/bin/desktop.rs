#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    hermes_cliproxyapi_plugin::register();
    Ok(hermes_desktop::run()?)
}
