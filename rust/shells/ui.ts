import { spawn, spawnSync } from "node:child_process";
import { cpSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { constants, homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const shellRoot = fileURLToPath(new URL(".", import.meta.url));
const rustRoot = resolve(shellRoot, "..");
const uiManifest = join(shellRoot, "../crates/t3-ui/Cargo.toml");
const desktopManifest = join(shellRoot, "desktop/Cargo.toml");
const gpuiManifest = join(shellRoot, "gpui/Cargo.toml");
// As in ui.ps1: T3_SHELLS_TARGET or shells/target, never an ambient CARGO_TARGET_DIR, so the UI and
// shell workspaces stay independent of rust/target.
const target = resolve(process.env.T3_SHELLS_TARGET || join(shellRoot, "target"));
const serverBuildEnv = { ...process.env };
if (serverBuildEnv.CARGO_HOME) serverBuildEnv.CARGO_HOME = resolve(serverBuildEnv.CARGO_HOME);
if (serverBuildEnv.CARGO_TARGET_DIR) {
  serverBuildEnv.CARGO_TARGET_DIR = resolve(serverBuildEnv.CARGO_TARGET_DIR);
}
const env: NodeJS.ProcessEnv = {
  ...serverBuildEnv,
  CARGO_TARGET_DIR: target,
  RUST_MIN_STACK: process.env.RUST_MIN_STACK ?? "268435456",
};

function cargo(args: string[], capture = false): string {
  return run("cargo", args, capture);
}

type CommandOptions = { cwd: string; env: NodeJS.ProcessEnv };

function run(
  program: string,
  args: string[],
  capture = false,
  options: CommandOptions = { cwd: shellRoot, env },
): string {
  const result = spawnSync(program, args, {
    ...options,
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    stdio: ["inherit", capture ? "pipe" : "inherit", "inherit"],
  });
  if (result.error) throw result.error;
  if (result.signal) throw new Error(`${program} ${args[0]} terminated by ${result.signal}`);
  if (result.status !== 0) process.exit(result.status ?? 1);
  return result.stdout ?? "";
}

type Metadata = {
  packages: { name: string; dependencies: { name: string; source: string | null }[] }[];
};

function nshPin(): { url: string; revision: string } {
  const metadata: Metadata = JSON.parse(
    cargo(["metadata", "--manifest-path", uiManifest, "--no-deps", "--format-version", "1"], true),
  );
  const dependencies = metadata.packages.find((pkg) => pkg.name === "t3-ui")?.dependencies ?? [];
  const sources = new Set(
    dependencies.filter((dep) => dep.name.startsWith("nsh-")).map((dep) => dep.source),
  );
  const [source] = sources;
  const [, url, revision] = source?.match(/^git\+(.+)\?rev=([a-f0-9]{40})$/) ?? [];
  if (sources.size !== 1 || !url || !revision) {
    throw new Error(
      "All NSH dependencies must use the same exact Git revision in t3-ui/Cargo.toml",
    );
  }
  return { url, revision };
}

type CargoArtifact = {
  reason: string;
  target?: { name: string };
  executable?: string | null;
};

function buildBinary(name: string, args: string[], options?: CommandOptions): string {
  const output = run(
    "cargo",
    ["build", "--locked", "--bin", name, "--message-format=json-render-diagnostics", ...args],
    true,
    options,
  );
  for (const line of output.split("\n")) {
    if (!line.startsWith("{")) continue;
    const artifact: CargoArtifact = JSON.parse(line);
    if (
      artifact.reason === "compiler-artifact" &&
      artifact.target?.name === name &&
      artifact.executable
    ) {
      return artifact.executable;
    }
  }
  throw new Error(`Cargo did not report a path for ${name}`);
}

function buildServer(): string {
  // The default features include local-services, provider adapters and the desktop RPC services.
  return buildBinary("t3", ["-p", "t3-server"], { cwd: rustRoot, env: serverBuildEnv });
}

function buildDesktop(): string {
  const desktop = buildBinary("t3-desktop", ["--manifest-path", desktopManifest]);
  const assets = join(dirname(desktop), "assets", "@t3-ui");
  rmSync(assets, { recursive: true, force: true });
  cpSync(join(dirname(uiManifest), "assets"), assets, { recursive: true });
  return desktop;
}

function launch(program: string, args: string[], runtimeEnv: NodeJS.ProcessEnv): void {
  const child = spawn(program, args, { env: runtimeEnv, stdio: "inherit" });
  const interrupt = () => child.kill("SIGINT");
  const terminate = () => child.kill("SIGTERM");
  process.on("SIGINT", interrupt);
  process.on("SIGTERM", terminate);
  child.once("error", (error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
  child.once("close", (code, signal) => {
    process.off("SIGINT", interrupt);
    process.off("SIGTERM", terminate);
    process.exitCode ??= code ?? (signal ? 128 + constants.signals[signal] : 1);
  });
}

function devHome(): string {
  return process.env.T3CODE_HOME?.trim() || join(homedir(), ".t3-rust-dev");
}

function serverArguments(args: string[], home: string): string[] {
  let explicitHome = false;
  for (const [index, arg] of args.entries()) {
    if (arg === "--") break;
    const [, flag, inlineValue] = /^(--(?:home|base)-dir)(?:=(.*))?$/s.exec(arg) ?? [];
    if (!flag) continue;
    if (!(inlineValue ?? args[index + 1])?.trim()) {
      throw new Error(`${flag} requires a non-empty directory`);
    }
    explicitHome = true;
  }
  // The CLI gives its worktree home precedence over T3CODE_HOME. Pass the
  // launcher's selection explicitly unless the caller chose a home by flag.
  return explicitHome ? args : ["--base-dir", home, ...args];
}

function main(): void {
  const [action, separator, ...serverArgs] = process.argv.slice(2);
  if (action === "server" && (separator === undefined || separator === "--")) {
    const home = devHome();
    const args = serverArguments(serverArgs, home);
    launch(buildServer(), args, {
      ...process.env,
      T3CODE_HOME: home,
      T3CODE_PORT: process.env.T3CODE_PORT || "0",
      T3CODE_NO_BROWSER: process.env.T3CODE_NO_BROWSER || "true",
    });
    return;
  }

  if (
    separator !== undefined ||
    (action !== "generate" &&
      action !== "install-cli" &&
      action !== "check" &&
      action !== "desktop" &&
      action !== "desktop-build")
  ) {
    console.error("Usage: node rust/shells/ui.ts <generate|install-cli|check|desktop|desktop-build>");
    console.error("       node rust/shells/ui.ts server [-- <t3 args>]");
    process.exitCode = 2;
    return;
  }

  const { url, revision } = nshPin();
  for (const manifest of [desktopManifest, gpuiManifest]) {
    const template = readFileSync(`${manifest}.in`, "utf8");
    writeFileSync(
      manifest,
      template.replaceAll("@NSH_GIT@", url).replaceAll("@NSH_REV@", revision),
    );
  }

  if (action === "desktop" || action === "desktop-build") {
    const server = buildServer();
    const desktop = buildDesktop();
    if (action === "desktop-build") {
      console.log(`desktop: ${desktop}`);
      console.log(`server:  ${server}`);
    } else {
      launch(desktop, [], {
        ...process.env,
        T3CODE_HOME: devHome(),
        T3CODE_SERVER_PATH: server,
      });
    }
  }

  if (action === "install-cli") {
    // Under the build root, as ui.ps1 does: never a user's CARGO_HOME (~/.cargo/bin/nsh).
    const root = join(target, "tools");
    env.CARGO_TARGET_DIR = join(target, "cli-build");
    cargo([
      "install",
      "--git",
      url,
      "--rev",
      revision,
      "--locked",
      "--debug",
      "--root",
      root,
      "nsh-cli",
    ]);
  }

  if (action === "check") {
    for (const manifest of [gpuiManifest, uiManifest, desktopManifest]) {
      cargo(["fmt", "--manifest-path", manifest, "--check"]);
      cargo([
        "clippy",
        "--locked",
        "--manifest-path",
        manifest,
        "--all-targets",
        "--",
        "-D",
        "warnings",
      ]);
    }
    run("rustup", ["target", "add", "wasm32-unknown-unknown"]);
    env.CC_wasm32_unknown_unknown ??= "clang";
    env.AR_wasm32_unknown_unknown ??= "llvm-ar";
    cargo(["check", "--locked", "--manifest-path", uiManifest, "--target", "wasm32-unknown-unknown"]);
  }
}

try {
  main();
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  process.exitCode = 1;
}
