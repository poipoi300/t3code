use std::io::{Read, Write};

/// Reports "ready" to the test listener and blocks until it sends one byte.
fn barrier(address: &str) -> std::io::Result<()> {
    let mut socket = std::net::TcpStream::connect(address)?;
    socket.write_all(b"ready")?;
    let mut release = [0];
    socket.read_exact(&mut release)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Ok(address) = std::env::var("T3_GIT_COMMAND_ADDRESS") {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        // A comma-separated list of Git subcommands to hold before they run. Without it,
        // the barrier follows a successful write-tree.
        let before = std::env::var("T3_GIT_COMMAND_BEFORE").ok();
        if let Some(before) = &before
            && args
                .iter()
                .any(|arg| before.split(',').any(|name| arg == name))
        {
            barrier(&address)?;
        }
        let output =
            std::process::Command::new(std::env::var_os("T3_REAL_GIT").ok_or("real Git missing")?)
                .args(&args)
                .stdin(std::process::Stdio::inherit())
                .output()?;
        if before.is_none() && output.status.success() && args.iter().any(|arg| arg == "write-tree")
        {
            barrier(&address)?;
        }
        std::io::stdout().write_all(&output.stdout)?;
        std::io::stderr().write_all(&output.stderr)?;
        std::process::exit(output.status.code().unwrap_or(1));
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let mut socket = std::net::TcpStream::connect(std::env::var("T3_GIT_FILTER_ADDRESS")?)?;
    socket.write_all(b"ready")?;
    let mut byte = [0];
    socket.read_exact(&mut byte)?;
    std::io::stdout().write_all(&input)?;
    Ok(())
}
