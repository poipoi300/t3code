# t3-server

The native composition root (Tokio and axum) and the Effect RPC WebSocket transport: the Rust
`t3` server. It does not compile for Wasm. The library never opens a default home: callers pass
`adapters::config::ConfigInputs`, and only the `t3` binary discovers the account home. Tests use
temporary homes and port zero.

## Start-up and shutdown

`runtime::start(inputs)` (and `start_with(inputs, StartOptions)` for injected provider adapters
and Replay (dev)) returns once the server is ready, in TypeScript's order (`server.ts`,
`serverRuntimeStartup.ts`):

1. Load the managed policy and decide the bind address (`checkServerReachability`): loopback
   when no host is given, never a host the organisation's policy forbids.
2. Bind the listener, so cookies and the runtime file use the real port.
3. Open local services (`LocalServices::open`): ownership of the home before the database
   migrates, settings, keybindings, environment identity, auth.
4. Start the domain services (`runtime::start_domains`), each after its own recovery, and put
   them in `Domains`.
5. Build the handler table (`handlers::registry_with`), mark HTTP listening.
6. Publish `welcome`, activate domains, write the runtime file, open the command gate, publish
   `ready`.

`RunningServer` exposes `address`, `pairing_credential`, `rpc_methods_served`,
`unserved_methods`, `phase`, `wait_ready`, `shutdown`, `wait`, `run_until_signal`. Shutdown
closes the command gate, stops accepting, ends HTTP connections at once (TypeScript's grace is
0), joins every WebSocket, shuts domains down in reverse start order while the database is
open, closes the database and releases the home last. HTTP requests must send their headers
within 60 s and keep their body moving within 300 s (Node's defaults).

Stack budget: start-up is call depth, not one large future (the futures are about 29 KB). In a
debug build, start plus shutdown passes on an 832 KB stack and overflows at 768 KB (measured
2026-11-14). The OS main thread has 1 MiB on Windows, so the `t3` binary never polls the server
there: `entry::run` drives its CLI future from an 8 MiB thread (the Linux and macOS default),
and Tokio's workers keep their 2 MiB, so request paths are unchanged. A host that embeds the
server and calls `runtime::start` must give the polling thread the same stack; none does today.

## Adding a domain group

1. **Adapter** (`src/adapters/<group>.rs`): builds the crate's services once from a
   `services::DomainContext` (local services, the shared `Database`, the shutdown token, the
   account home, the captured environment) and holds what the handlers need. If it has a
   shutdown or activation step, implement `services::DomainRuntime`.
2. **Start it** in `runtime::start_domains`, behind its feature, with
   `domains.insert(...)` or `domains.insert_runtime(...)`. Dependencies come from `Domains`
   (`domains.get::<T>()`) or from the context; never build a second copy of another domain's
   service. Present order: telemetry, host, workspace authority, git, devices, workspace
   services, terminal, usage, orchestration, scheduler, projects.
3. **Handlers** (`src/handlers/<group>.rs`): `register_with(registry, domains)` registers each
   method with `registry.register::<Rpc, _, _>` or `register_stream`, decoding nothing itself:
   the registry decodes the payload and the RPC guard checks the method's scope (from
   `t3-auth`'s table) before the handler runs. A handler calls one service method and maps the
   error to the contract's typed failure (`Failure::Typed`); anything else is a defect. When the
   adapter is absent, register `registry.unimplemented::<Rpc>()`: the client receives Effect's
   unknown-request-tag defect and treats the method as unsupported. Add the call to
   `handlers/mod.rs` and remove the methods from `handlers/unsupported.rs`.
4. **Tests**: drive a started server over a real socket (`tests/composition_domains.rs` has a
   `Server` helper with `call`, `chunk` and `reconnect_with(scopes)`). `tests/scope_sweep.rs`
   checks every served method against a session missing one required scope, with the contract's
   sample payloads; new methods are included automatically.

Paths a client names (cwd, files, clone destinations) are checked against the workspace
authority (`workspaces.rs`, port of `KnownWorkspaces.ts`: managed worktree folders, live project
roots, live thread worktrees under a managed folder or listed by `git worktree list`). Device
`open` takes the thread's workspace from the authority, never from the client.

Clone destinations (`sourceControl.cloneRepository`, `projectClone.start`; `adapters/forge.rs`)
cannot be workspaces yet, so a deny rule applies (TypeScript accepts any folder). Refused: text
that is not a local-disk path, or has a device name, `:` or a trailing dot or space; remote drives
and links to network paths (`t3_workspace::paths::canonicalize`); anything inside a known
workspace (project roots, thread worktrees, managed worktree folders); the state directory and
secrets; at the top of the T3 base, T3's own entries (`userdata`, `dev`, `caches`, `runtime`,
`tools`, `service.env`, `usage-host-id`, `source-staging`) and dot entries; directly below the
account home, `HOME` and `USERPROFILE`, a first folder starting with `.`, `AppData` (Windows) or
`Library` (macOS); PowerShell profile folders (`Documents\PowerShell`, `WindowsPowerShell`, also
under the Documents known folder), Git configuration folders (`XDG_CONFIG_HOME`, `~/.config/git`,
`%PROGRAMDATA%\Git`), application data, autostart and shell start-up folders, `~/bin` and
`~/.local/bin`, inside or as an ancestor; every PATH folder (existing or not), the folders of
`GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM` and the homes, themselves or as an ancestor. The server
then creates the folder, resolves it again and requires the same path before Git clones into it,
so a link planted after the check cannot redirect it. A source folder below a home dot folder
(`~/.local/src/x`) stays refused, because the rule looks only at the first level below the home.

## Transport

`ws.rs` upgrades `GET /ws`: the `orchestrationProtocol=2` check (426) runs before any credential
is read, then cookie, bearer, one-use RPC ticket or DPoP query proof; a foreign Origin cannot use
the cookie. Scopes are fixed at upgrade; revocation, expiry and shutdown close the socket and
end its streams. Messages and joined parts are capped at 100 MiB (close 1009); responses are
split only for `frameParts`. A panicking handler fails its call; a malformed frame gets a
`Defect` reply. Calls are polled in rotation so a busy stream cannot starve the others.

`http/` serves the auth routes, MCP OAuth, orchestration reads (protocol header, then
`orchestration:read`), the transcript export, workspace assets and uploads, scheduler webhooks,
the device hub and static files. CORS: production wildcard without credentials; in dev mode only
the dev URL's origin, the desktop renderer origins and `T3CODE_DEV_ALLOWED_ORIGINS`, with
credentials (TypeScript `layerBrowserApiCors`).

## Dev mode

`t3 serve --dev-url <url>` or `VITE_DEV_SERVER_URL` (as in TypeScript, an ambient variable turns
it on): the Replay (dev) provider is registered and seeded in settings, loopback page requests
redirect to the dev URL, and CORS allows the dev origin. With an implicit home, state lives in
`<base>/dev`; with an explicit one, in `userdata`. `t3 serve` prints a pairing URL on the
server's own origin; `t3 pair` prints TypeScript's link on the dev URL and a
`Server pairing URL:` for apps that pair with the server directly (desktop, mobile). Without
`serve`, dev mode needs the project auto-bootstrap, which is not ported yet.

## Differences from TypeScript

- Managed policy: read as TypeScript reads it, from the Group Policy registry key on Windows, the
  configuration profile on macOS and the policy file (`t3_config::policy_sources`; its README
  lists the sources and the stricter refusals). The `T3CODE_DEV_MANAGED_*` overrides need the
  non-default `dev-policy-overrides` feature in a debug build. Policy-locked settings are not
  applied.
- Not ported or refused at start: LAN fencing (`--lan`), Tailscale Serve, project auto-bootstrap
  from the working directory.
- The desktop bootstrap descriptor (`--bootstrap-fd`) is read on Unix and on Windows MSVC builds;
  other targets, `windows-gnu` included, refuse it at start. For the Windows reader's status, see
  [Unsafe code](#unsafe-code).
- A checkpoint file restore refuses while the thread has a live terminal (setup scripts run in
  terminals), naming it; terminal opens, input and setup scripts for the thread wait until the
  restore returns (`adapters/terminal.rs`, t3-git H-2). TypeScript restores under live writers.
- Request bodies time out per read (300 s idle) rather than over the whole request.
- WebSocket permessage-deflate is absent (an optional extension no client requires).
- MCP access tokens carry an audience the Rust endpoint verifies; agents re-authorise once after
  switching from a TypeScript server (pending the owner's decision).
- `t3 doctor`'s compact command is printed in its plain form; the install-launcher resolution of
  `resolveHostCliCommand` is not ported.
- Served methods and the blockers of the rest: `briefs/server-unserved.md` in the notes, and
  `RunningServer::unserved_methods`.

## Unsafe code

The workspace denies `unsafe_code`. The maintainer approved one exception in this crate, for this
adapter only: `src/cli/bootstrap/windows.rs` (MSVC targets), which reads the desktop's
`--bootstrap-fd` envelope from an inherited CRT descriptor (Electron: 3, the Rust desktop shell: 0)
under the same one-line, one-second rule as `apps/server/src/bootstrap.ts`. Its module doc says why
`unsafe` is needed and lists the invariants every `// SAFETY:` comment relies on. The Unix reader
uses safe APIs.

- `rg -n -t rust 'allow\(unsafe_code\)' rust/crates/t3-server` lists only that module's
  declaration. A new `extern` declaration or `unsafe` block in the module needs its own sign-off;
  the approval does not extend to it.
- The workspace does not turn on `clippy::undocumented_unsafe_blocks`. On Windows, run
  `cargo clippy -p t3-server --manifest-path rust/Cargo.toml --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks`.
  Checking the whole crate for `x86_64-pc-windows-msvc` elsewhere needs MSVC (`ring`). Instead,
  copy the module into an edition-2024 scratch crate with this crate's `windows-sys` entry and a
  caller of `read_first_line`, then run the same clippy flags with `--target x86_64-pc-windows-msvc`.
- Not yet validated on Windows: the crate has never been built or run there. Do not rely on the
  adapter until the Windows test-run checklist in
  [poipoi300/t3code#1](https://github.com/poipoi300/t3code/issues/1) passes.

## Run and verify

```powershell
$env:CARGO_TARGET_DIR='<your target directory>'
cargo run -p t3-server --manifest-path rust/Cargo.toml --bin t3 -- serve --base-dir <disposable-directory> --port 0
cargo test -p t3-server --manifest-path rust/Cargo.toml --test composition_domains
cargo clippy -p t3-server --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo clippy -p t3-server --manifest-path rust/Cargo.toml --no-default-features --all-targets -- -D warnings
```

The binary prints a secret pairing URL; show it only on a private console. `tests/coverage.rs`
checks that all 220 contract methods have exactly one disposition; `tests/composition_web_boot.rs`
runs the web client's start-up sequence and prints the served count.
