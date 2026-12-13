import { afterEach, expect, test } from "bun:test";
import {
  VelonClient,
  X402BudgetExceededError,
  createX402Fetch,
  type X402PaymentResponse,
} from "../index";

const servers: ReturnType<typeof Bun.serve>[] = [];
afterEach(() => {
  for (const s of servers.splice(0)) s.stop(true);
});

test("createX402Fetch handles 402 PAYMENT-REQUIRED, retries with PAYMENT-SIGNATURE, and enforces per-request and session caps", async () => {
  let priceAtomic = "1500";
  const receipts: X402PaymentResponse[] = [];

  const api = Bun.serve({
    port: 0,
    fetch(req) {
      const sig = req.headers.get("payment-signature");
      if (!sig) {
        const challenge = {
          x402Version: 2,
          error: "PAYMENT-SIGNATURE header is required",
          resource: { url: new URL(req.url).pathname, description: "Velon API" },
          accepts: [
            {
              scheme: "exact",
              network: "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
              amount: priceAtomic,
              asset: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
              payTo: "11111111111111111111111111111111",
              maxTimeoutSeconds: 60,
            },
          ],
        };
        return new Response(JSON.stringify(challenge), {
          status: 402,
          headers: {
            "Content-Type": "application/json",
            "PAYMENT-REQUIRED": Buffer.from(JSON.stringify(challenge)).toString("base64"),
          },
        });
      }
      const receipt: X402PaymentResponse = {
        success: true,
        transactionHash: "5x402SettledSig1111111111111111111111111111",
        network: "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
        payer: "AgentPayer11111111111111111111111111111111",
      };
      return new Response(
        JSON.stringify({
          state_versions: [],
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          slot: 454547887,
          unix_timestamp: 1800000000,
          coverage: {
            complete: true,
            protocols_checked: ["swig"],
            scopes_observed: 0,
            targets_discovered: 0,
            targets_verified: 0,
            targets_unverified: 0,
            unread_accounts: 0,
          },
          runtime_warnings: [],
          authorizations: [],
          unverified: [],
        }),
        {
          status: 200,
          headers: {
            "Content-Type": "application/json",
            "PAYMENT-RESPONSE": Buffer.from(JSON.stringify(receipt)).toString("base64"),
          },
        },
      );
    },
  });
  servers.push(api);

  let signCalls = 0;
  const x402Fetch = createX402Fetch({
    maxAtomicPerRequest: 2000n,
    maxAtomicPerSession: 2500n,
    allowedAssets: ["EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"],
    signExactSolanaPayment: async () => {
      signCalls++;
      return Buffer.from("signed-tx-bytes").toString("base64");
    },
    onSettled: (r) => receipts.push(r),
  });

  const client = new VelonClient({ baseUrl: api.url.toString(), fetch: x402Fetch });

  // 1. First request ($0.0015 <= $0.0020 cap, session total 1500 <= 2500) succeeds!
  const res1 = await client.inspectWallet("11111111111111111111111111111111", {
    protocols: ["swig"],
  });
  expect(res1.slot).toBe(454547887);
  expect(signCalls).toBe(1);
  expect(receipts).toHaveLength(1);
  expect(receipts[0]?.transactionHash).toBe("5x402SettledSig1111111111111111111111111111");

  // 2. Second request (1500 + 1500 = 3000 > 2500 session cap) blocked BEFORE signing!
  let sessionErr: unknown;
  try {
    await client.inspectWallet("11111111111111111111111111111111");
  } catch (e) {
    sessionErr = e;
  }
  expect(sessionErr).toBeInstanceOf(X402BudgetExceededError);
  expect((sessionErr as X402BudgetExceededError).scope).toBe("session");
  expect(signCalls).toBe(1);

  // 3. Single request exceeding per-request cap blocked BEFORE signing!
  priceAtomic = "5000";
  let reqErr: unknown;
  try {
    await client.inspectWallet("11111111111111111111111111111111");
  } catch (e) {
    reqErr = e;
  }
  expect(reqErr).toBeInstanceOf(X402BudgetExceededError);
  expect((reqErr as X402BudgetExceededError).scope).toBe("request");
  expect(signCalls).toBe(1);
});
