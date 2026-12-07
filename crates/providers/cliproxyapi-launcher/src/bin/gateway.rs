fn main() -> anyhow::Result<()> {
    // SAFETY: this is the binary entry point, before any worker threads start.
    unsafe { hermes_gateway::capture_report_environment(true) };
    hermes_cliproxyapi_plugin::register();
    hermes_gateway::run()
}
