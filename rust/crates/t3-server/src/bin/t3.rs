use std::io::Write;

/// Standard error that drops what it cannot write, as the TypeScript CLI does
/// (`apps/server/src/bin.ts`): a closed pipe must not change how a command ends.
struct Stderr;
impl Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The CLI and the server's start-up run on `entry`'s sized thread, never on the OS main thread
/// (1 MiB on Windows).
fn main() -> std::process::ExitCode {
    match t3_server::entry::run(cli) {
        Ok(exit) => exit,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "cannot start the runtime: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn cli() -> std::process::ExitCode {
    #[cfg(feature = "providers")]
    if let Some(exit) = t3_server::adapters::providers::managed_token_helper(
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
    )
    .await
    {
        return exit;
    }
    let result = match t3_server::cli::parse(std::env::args_os().skip(1)) {
        Ok(invocation) => {
            if !matches!(&invocation, t3_server::cli::Invocation::Serve(_)) {
                let filter = tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
                let _ = tracing_subscriber::fmt()
                    .with_writer(|| Stderr)
                    .with_env_filter(filter)
                    .try_init();
            }
            t3_server::cli::run(invocation).await
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "{error}");
            std::process::ExitCode::from(error.exit_code())
        }
    }
}
