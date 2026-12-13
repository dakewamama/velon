import { afterEach, expect, test } from "bun:test";
import {
  VelonClient,
  VelonFirewallBlockedError,
  withVelonFirewall,
  type SimulateTransactionResponse,
} from "../index";

const servers: ReturnType<typeof Bun.serve>[] = [];
afterEach(() => {
  for (const s of servers.splice(0)) s.stop(true);
});

test("withVelonFirewall allows clean transactions, blocks drainers without invoking signer, and supports blockOnWarn", async () => {
  let verdictMode: "allow" | "warn" | "block" = "allow";
  let lastRequestBody: Record<string, unknown> | undefined;

  const api = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url);
      if (req.method === "POST" && url.pathname === "/v1/transactions/simulate") {
        lastRequestBody = (await req.json()) as Record<string, unknown>;
        const report: SimulateTransactionResponse = {
          simulation_id: "fw_test_01",
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          slot: 454547887,
          signer: String(lastRequestBody.signer),
          message_version: "legacy",
          verdict: verdictMode,
          simulation_succeeded: true,
          findings:
            verdictMode === "allow"
              ? []
              : [
                  {
                    severity: verdictMode === "block" ? "critical" : "warning",
                    code: verdictMode === "block" ? "cpi_token_owner_takeover" : "new_standing_spend_authority",
                    message: "Test finding",
                  },
                ],
          authority_changes: [],
          bunker_posture_changes: [],
          program_verifications: [],
          market_status: "live",
          delta_usd_exposure: {
            total_added_nominal_usd: verdictMode === "allow" ? 0 : 4200,
            total_added_realizable_drain_usd: verdictMode === "allow" ? 0 : 1500,
            priced_changes_count: verdictMode === "allow" ? 0 : 1,
            unpriced_changes_count: 0,
          },
          runtime_warnings: [],
          plain_summary: verdictMode.toUpperCase(),
        };
        return Response.json(report);
      }
      return Response.json({ error: "not found" }, { status: 404 });
    },
  });
  servers.push(api);

  const client = new VelonClient({ baseUrl: api.url.toString(), apiKey: "vl_live_fw" });
  const seenVerdicts: string[] = [];
  let signCalls = 0;
  const rawSigner = async (txBytes: Uint8Array) => {
    signCalls++;
    return new Uint8Array([...txBytes, 0x99]);
  };

  const guarded = withVelonFirewall(rawSigner, {
    client,
    signer: "11111111111111111111111111111111",
    policy: { maxNewUsdExposure: 1000, blockAuthorityTakeover: true },
    onVerdict: (r) => {
      seenVerdicts.push(r.verdict);
    },
  });

  // 1. Allow passes through to underlying signer.
  const input = new Uint8Array([1, 2, 3, 4]);
  const signed = await guarded(input);
  expect(signCalls).toBe(1);
  expect(signed).toEqual(new Uint8Array([1, 2, 3, 4, 0x99]));
  expect((lastRequestBody?.policy as Record<string, unknown>).max_new_usd_exposure).toBe(1000);

  // 2. Block throws VelonFirewallBlockedError and NEVER invokes rawSigner!
  verdictMode = "block";
  let caught: unknown;
  try {
    await guarded(input);
  } catch (err) {
    caught = err;
  }
  expect(caught).toBeInstanceOf(VelonFirewallBlockedError);
  expect((caught as VelonFirewallBlockedError).report.verdict).toBe("block");
  expect(signCalls).toBe(1);

  // 3. Warn passes by default, blocks when blockOnWarn: true.
  verdictMode = "warn";
  await guarded(input);
  expect(signCalls).toBe(2);

  const strictGuarded = withVelonFirewall(rawSigner, {
    client,
    signer: "11111111111111111111111111111111",
    blockOnWarn: true,
  });
  let caughtWarn: unknown;
  try {
    await strictGuarded(input);
  } catch (err) {
    caughtWarn = err;
  }
  expect(caughtWarn).toBeInstanceOf(VelonFirewallBlockedError);
  expect(signCalls).toBe(2);
  expect(seenVerdicts).toEqual(["allow", "block", "warn"]);
});
