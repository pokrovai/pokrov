use pokrov_runtime::bootstrap::{parse_args, run};
use pokrov_runtime::observability::log_fatal_error;

const USAGE: &str = "usage: cargo run -p pokrov-runtime -- --config <path>\n   or: cargo run -p pokrov-runtime -- --release-evidence-output <path> [--release-id <id>] [--artifact <path> ...]";

#[tokio::main]
async fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match parse_args(&args) {
        Ok(parsed) => {
            if let Err(error) = run(parsed).await {
                log_fatal_error(&error);
                std::process::exit(1);
            }
        }
        Err(error) => {
            log_fatal_error(&format!("{error}\n{USAGE}"));
            std::process::exit(2);
        }
    }
}
