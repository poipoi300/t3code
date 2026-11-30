//! A helper process for `tests/isolated.rs`. Request byte 0 picks what it does.

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::io::Result<()> {
    use std::{hint::black_box, time::Duration};

    let memory_bytes = std::env::var("FIXTURE_MEMORY_MIB")
        .ok()
        .and_then(|mib| mib.parse::<u64>().ok())
        .map(|mib| mib * 1024 * 1024);
    let mut flag = 0_u8;
    t3_platform::isolated::serve(
        t3_platform::isolated::Limits { memory_bytes },
        move |request, _deadline| match request.first() {
            // Echo the rest.
            Some(0) => request[1..].to_vec(),
            // Spin on the CPU until killed.
            Some(1) => loop {
                black_box(0_u64.wrapping_add(1));
            },
            // Touch that many MiB.
            Some(2) => {
                let mib = usize::from(request[1]) * 16;
                let mut memory = vec![0_u8; mib * 1024 * 1024];
                for byte in memory.iter_mut().step_by(4096) {
                    *byte = 1;
                }
                black_box(&memory);
                b"ok".to_vec()
            }
            // Sleep until killed.
            Some(3) => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            // Remember a fact.
            Some(4) => {
                flag = request[1];
                Vec::new()
            }
            // Say it.
            Some(5) => vec![flag],
            // Reply with 16 * n KiB.
            Some(6) => vec![7; usize::from(request[1]) * 16 * 1024],
            // Say this process's id.
            Some(7) => std::process::id().to_le_bytes().to_vec(),
            // Take a while, then answer.
            Some(8) => {
                std::thread::sleep(Duration::from_millis(300));
                b"slow".to_vec()
            }
            _ => Vec::new(),
        },
    )
}

#[cfg(target_arch = "wasm32")]
fn main() {}
