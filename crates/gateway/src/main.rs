fn main() -> anyhow::Result<()> {
    // SAFETY: this is the binary entry point, before any runtime, plugin or worker starts.
    unsafe { hermes_gateway::capture_report_environment(true) };
    hermes_gateway::run()
}
