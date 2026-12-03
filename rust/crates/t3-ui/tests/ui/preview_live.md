# Live preview annotation tests

`prv_2::annotation_highlights_live_viewer_at_{desktop,phone}_width` are `#[ignore]`d: they need a
real `t3-server`, its preview worker and Node. `preview_live.py` starts a private server (own base
directory, port 0, no browser, a whitelisted environment without `DISPLAY` or `WAYLAND_DISPLAY`),
swaps Chromium for the worker fixture's CDP stub, writes the pairing URL to a mode-0600 file, runs
the two tests, and stops the server.

Build the server and the `ui` test binary, then from `rust/crates/t3-ui`:

```sh
. <build root>/env.sh <lane>
cargo build -p t3-server --features local-services --bin t3   # from rust/
cargo test --test ui --no-run     # prints the path of the ui-<hash> binary
bash <build root>/access/secret-service.sh \
  python3 tests/ui/preview_live.py \
    --server <target>/debug/t3 --tests <target>/debug/deps/ui-<hash> --scratch <private tmp dir>
```

The server's home is the private directory too (`HOME` and `--home-dir`), so nothing reads the
account's own. A failed test prints the end of the server's log, which goes with the directory.
The exit code is the larger of the two test exit codes. The script seeds one row in
`orchestration_v2_projection_threads` from the exported `OrchestrationV2AppThread.jsonl` contract
sample. Each test waits for the server to load that projection before opening the preview.
