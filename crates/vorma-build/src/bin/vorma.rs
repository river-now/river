//! Standalone Vorma application build, development, and TypeScript generation.
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
	match vorma_build::run_cli(std::env::args_os().skip(1)).await {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			eprintln!("vorma: {error}");
			ExitCode::FAILURE
		}
	}
}
