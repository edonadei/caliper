fn main() -> std::process::ExitCode {
    caliper_cli::run_from(std::env::args_os()).into()
}
