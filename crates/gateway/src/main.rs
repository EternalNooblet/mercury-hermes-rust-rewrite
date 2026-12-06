use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    match hermes_gateway::run() {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) => {
            let Some(report) = hermes_gateway::owner::operator_error_json(&error) else {
                return Err(error);
            };
            eprintln!("{report}");
            Ok(ExitCode::FAILURE)
        }
    }
}
