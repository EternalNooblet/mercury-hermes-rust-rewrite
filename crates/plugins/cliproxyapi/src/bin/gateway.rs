fn main() -> anyhow::Result<()> {
    hermes_cliproxyapi_plugin::register();
    hermes_gateway::run()
}
