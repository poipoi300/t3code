#![cfg(not(target_arch = "wasm32"))]

use std::{io::ErrorKind, path::Path, process::Command};

#[test]
fn banner_reset_credits_oracle_matches_current_typescript() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let generator = crate_dir.join("tests/banner_reset_credits_oracle.ts");
    let expected = include_bytes!("../src/thread_views/composer/banner_reset_credits_oracle.txt");

    for (runtime, flags) in [("node", &["--experimental-strip-types"][..]), ("bun", &[])] {
        let output = match Command::new(runtime)
            .args(flags)
            .arg(&generator)
            .arg("--stdout")
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => panic!("could not run {runtime} for the reset-credit oracle: {error}"),
        };
        assert!(
            output.status.success(),
            "{runtime} could not generate the reset-credit oracle: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.as_slice() == expected,
            "reset-credit oracle differs from TypeScript. Regenerate with `{}`",
            [runtime]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["rust/crates/t3-client/tests/banner_reset_credits_oracle.ts"])
                .collect::<Vec<_>>()
                .join(" "),
        );
        return;
    }
    // libtest hides eprintln! output, so a skip would pass silently: fail unless asked to skip.
    assert!(
        std::env::var_os("T3_SKIP_TS_ORACLE").is_some(),
        "the reset-credit oracle freshness check needs node or bun (set T3_SKIP_TS_ORACLE=1 to skip it)"
    );
}
