/**
 * Generates the 4,000-case TypeScript differential oracle for
 * `t3_client::thread_views::composer::banners::thread_reset_credit_choices`
 * by evaluating `collectProviderUsageLimits` from `packages/shared/src/usageLimits.ts`.
 *
 * Run from repo root:
 *   bun rust/crates/t3-client/tests/banner_reset_credits_oracle.ts
 */
import { writeFileSync } from "node:fs";
import { collectProviderUsageLimits } from "../../../../packages/shared/src/usageLimits.ts";

const N = 4000;
let state = 0x517cc1b7 >>> 0;
function nextU32(): number {
  let x = state;
  x ^= (x << 13) >>> 0;
  x ^= x >>> 17;
  x ^= (x << 5) >>> 0;
  state = x >>> 0;
  return state;
}
function chance(num: number, den: number): boolean {
  return nextU32() % den < num;
}
function pick<T>(items: readonly T[]): T {
  return items[nextU32() % items.length]!;
}

const TS = ["2026-06-20T00:00:00Z", "2026-06-20T01:00:00Z", "2026-06-20T02:00:00Z"] as const;
const TS_ALT = [
  "2026-06-20T00:00:00.000Z",
  "2026-06-20T02:00:00+01:00",
  "2026-06-20T03:00:00.500+01:00",
] as const;
const WIN = [{ id: "five_hour", kind: "session", label: "Session", usedPercent: 100 }] as const;
const EMAILS = [null, "a@x.invalid", "A@X.invalid", "b@x.invalid"] as const;
const WS = [null, null, "ws-1", "ws-2"] as const;
const COUNTS = [0, 1, 1, 2] as const;
const CREDIT_IDS = ["cr-1", "cr-2", "cr-3"] as const;
const FPS = ["fp-1", "fp-2"] as const;
const EXTRA_COUNTS = [0, 0, 1, 2] as const;
const SOURCE_COUNTS = [0, 1, 1, 2] as const;
const ACCOUNT_COUNTS = [0, 1, 2, 3] as const;

function stamp(): string {
  const idx = nextU32() % TS.length;
  return chance(1, 5) ? TS_ALT[idx]! : TS[idx]!;
}

function limits(): any {
  const d: any = {
    checkedAt: stamp(),
    windows: chance(9, 10) ? WIN : [],
  };
  if (chance(3, 4)) {
    const c: any = { availableCount: pick(COUNTS) };
    if (chance(7, 10)) {
      c.nextCreditId = pick(CREDIT_IDS);
    }
    d.resetCredits = c;
  }
  if (chance(2, 5)) {
    d.credentialFingerprint = pick(FPS);
  }
  const u = nextU32() % 100;
  if (u < 12) {
    d.unavailable = { reason: "probeFailed" };
  } else if (u < 20) {
    d.unavailable = { reason: "unsupported" };
  }
  return d;
}

function provider(iid: string, first: boolean): any {
  const enabled = first ? chance(9, 10) : chance(85, 100);
  const auth: any = { status: "authenticated" };
  const email = pick(EMAILS);
  const ws = pick(WS);
  if (email) auth.email = email;
  if (ws) auth.workspaceId = ws;
  const driver = first || chance(9, 10) ? "codex" : "claudeAgent";
  const installed = chance(93, 100);
  const p: any = {
    instanceId: iid,
    driver,
    displayName: iid,
    enabled,
    installed,
    version: "1.0.0",
    status: enabled ? "ready" : "disabled",
    auth,
    checkedAt: TS[0],
    models: [],
    skills: [],
    slashCommands: [],
  };
  if (chance(1, 10)) {
    p.availability = "unavailable";
  }
  if (chance(95, 100)) {
    p.usageLimits = limits();
  }
  return p;
}

function account(aid: string): any {
  const driver = chance(9, 10) ? "codex" : "claudeAgent";
  const a: any = { id: aid, driver, usageLimits: limits() };
  const email = pick(EMAILS);
  const ws = pick(WS);
  if (email) a.email = email;
  if (ws) a.workspaceId = ws;
  return a;
}

const now = Date.parse("2026-06-20T03:00:00Z");
const lines: string[] = [];
let hubCount = 0;
let instCount = 0;
let noneCount = 0;

for (let i = 0; i < N; i++) {
  const providers = [provider("codex-a", true)];
  const extra = pick(EXTRA_COUNTS);
  for (let e = 0; e < extra; e++) {
    providers.push(provider(e === 0 ? "codex-b" : "codex-c", false));
  }
  const sources = [];
  const numSources = pick(SOURCE_COUNTS);
  for (let s = 0; s < numSources; s++) {
    const numAccounts = pick(ACCOUNT_COUNTS);
    const accounts = [];
    for (let k = 0; k < numAccounts; k++) {
      accounts.push(account(`h${s}-${k}`));
    }
    sources.push({
      id: `hub${s}`,
      kind: "cliproxy",
      label: `Hub${s}`,
      checkedAt: TS[0],
      accounts,
    });
  }
  const report = collectProviderUsageLimits("codex-a" as any, providers, sources as any, now);
  const row = report?.accounts.find((a) => a.instanceId === "codex-a");
  const input = row?.resetCreditInput;
  const credits = row?.limits.resetCredits;
  const offer =
    input && credits && credits.availableCount > 0
      ? "sourceId" in input
        ? `hub:${input.accountId}:${input.creditId}`
        : `instance:${input.instanceId}`
      : "none";
  if (offer.startsWith("hub:")) hubCount++;
  else if (offer.startsWith("instance:")) instCount++;
  else noneCount++;
  lines.push(offer);
}

const oracle = `${lines.join("\n")}\n`;
if (process.argv.includes("--stdout")) {
  process.stdout.write(oracle);
} else {
  const outPath = new URL(
    "../src/thread_views/composer/banner_reset_credits_oracle.txt",
    import.meta.url,
  );
  writeFileSync(outPath, oracle, "utf8");
  console.log(
    `Wrote ${lines.length} TS oracle cases (hub=${hubCount}, instance=${instCount}, none=${noneCount})`,
  );
}
