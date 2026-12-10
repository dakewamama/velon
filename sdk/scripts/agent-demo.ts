#!/usr/bin/env bun
/**
 * Velon Autonomous Agent Kill-Switch Demo
 *
 * Proves the complete agent loop over `@velon/sdk` + `VelonMcpServer`:
 *   1. Inspect wallet across long-tail Solana tokens + native stake via CoinGecko enrichment.
 *   2. Rank standing authorities by live USD blast radius and pick the highest revocable risk.
 *   3. Prepare dual-verified revoke simulation (Agave Mollusk SVM + Solana RPC agreement).
 *   4. Execute revalidate -> exact-bytes headless Ed25519 sign -> submit -> finalize verify.
 *   5. Print the offline-replayable SHA-256 `verification_id` + `bundle_sha256` proof receipt.
 *
 * Modes:
 *   - Live mode: set `VELON_API_URL`, `VELON_API_KEY`, `WALLET_ADDRESS` (and optionally
 *     `VELON_SIGNER_KEYPAIR_PATH` + `SOLANA_RPC_URL` to execute the kill-switch live).
 *   - Fixture mode (default when `VELON_API_URL` is unset or `--fixture` is passed):
 *     runs a self-contained end-to-end simulation with real Ed25519 transaction signing!
 */

import { getAddressFromPublicKey } from "@solana/addresses";
import { generateKeyPair } from "@solana/keys";
import { createSolanaRpc } from "@solana/rpc";
import {
  getCompiledTransactionMessageDecoder,
  getCompiledTransactionMessageEncoder,
} from "@solana/transaction-messages";
import {
  getSignatureFromTransaction,
  getTransactionDecoder,
  getTransactionEncoder,
  partiallySignTransaction,
  type TransactionMessageBytes,
} from "@solana/transactions";
import {
  VelonClient,
  VelonMcpServer,
  loadHeadlessSignerFromEnv,
  type InspectedAuthorization,
  type WalletInspection,
} from "../index.ts";
import fixture from "../test/fixtures/spl-revoke-signing.json";

function fmtUsd(value: number | undefined): string {
  if (value === undefined || !Number.isFinite(value)) return "unpriced";
  return `$${value.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
}

async function runLiveMode(): Promise<void> {
  const baseUrl = process.env.VELON_API_URL!.trim();
  const apiKey = process.env.VELON_API_KEY?.trim();
  const wallet = process.env.WALLET_ADDRESS?.trim();
  if (!apiKey || !wallet) {
    throw new Error("Live mode requires VELON_API_URL, VELON_API_KEY, and WALLET_ADDRESS.");
  }

  const client = new VelonClient({ baseUrl, apiKey });
  const signTransaction = await loadHeadlessSignerFromEnv(process.env);
  const rpcUrl = process.env.SOLANA_RPC_URL?.trim();
  const rpc = rpcUrl ? createSolanaRpc(rpcUrl) : undefined;
  const mcp = new VelonMcpServer({ client, signTransaction, rpc });

  console.log(`\n[Velon Agent] Mode: LIVE (${baseUrl})`);
  console.log(`[Velon Agent] Inspecting wallet ${wallet}...\n`);

  const inspectCall = await mcp.callTool("velon_inspect_wallet_exposure", { address: wallet });
  if (inspectCall.isError) throw new Error(inspectCall.content[0]?.text);
  const inspection = inspectCall.structuredContent as WalletInspection;
  printSummary(inspection);

  const target = pickHighestRevocableRisk(inspection);
  if (!target) {
    console.log("[Velon Agent] No revocable spending delegate found. Wallet clear.");
    return;
  }
  const source = extractSource(target);
  console.log(
    `\n[Velon Agent] Highest revocable risk: ${target.market?.symbol ?? source} (${fmtUsd(target.market?.nominal_usd_at_risk)} nominal / ${fmtUsd(target.market?.realizable_drain_usd)} realizable)`,
  );

  if (signTransaction && rpc) {
    console.log("[Velon Agent] Executing dual-verified kill-switch...");
    const exec = await mcp.callTool("velon_execute_kill_switch", {
      state_version: target.state_version,
      source,
    });
    if (exec.isError) throw new Error(exec.content[0]?.text);
    printProofReceipt(exec.structuredContent as Record<string, unknown>);
  } else {
    console.log("[Velon Agent] Preparing dual-verified unsigned kill-switch (no headless signer configured)...");
    const prep = await mcp.callTool("velon_prepare_kill_switch", {
      state_version: target.state_version,
      source,
    });
    if (prep.isError) throw new Error(prep.content[0]?.text);
    console.log(JSON.stringify(prep.structuredContent, null, 2));
  }
}

async function runFixtureMode(): Promise<void> {
  const decoder = getTransactionDecoder();
  const encoder = getTransactionEncoder();
  const messageDecoder = getCompiledTransactionMessageDecoder();
  const owner = await generateKeyPair();
  const ownerAddress = await getAddressFromPublicKey(owner.publicKey);

  const original = decoder.decode(
    new Uint8Array(Buffer.from(fixture.signing_transaction, "base64")),
  );
  const message = messageDecoder.decode(original.messageBytes);
  if (message.version !== "legacy") throw new Error("Expected legacy fixture");
  const blockhashStr = message.lifetimeToken;
  const reviewedBytes = new Uint8Array(
    encoder.encode({
      messageBytes: getCompiledTransactionMessageEncoder().encode({
        ...message,
        staticAccounts: [ownerAddress as never, ...message.staticAccounts.slice(1)],
      }) as TransactionMessageBytes,
      signatures: { [ownerAddress]: null },
    }),
  );
  const reviewedTxBase64 = Buffer.from(reviewedBytes).toString("base64");

  const apiKey = "vl_live_agent_demo";
  let submittedSig: string | undefined;

  const rpcServer = Bun.serve({
    port: 0,
    async fetch(req) {
      const body = (await req.json()) as { id: number; method: string; params?: unknown[] };
      let result: unknown;
      switch (body.method) {
        case "getGenesisHash":
          result = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
          break;
        case "getBlockHeight":
          result = 50;
          break;
        case "isBlockhashValid":
          result = { context: { slot: 454547887 }, value: true };
          break;
        case "sendTransaction": {
          const tx = decoder.decode(new Uint8Array(Buffer.from(String(body.params?.[0] ?? ""), "base64")));
          submittedSig = getSignatureFromTransaction(tx);
          result = submittedSig;
          break;
        }
        default:
          return Response.json({ jsonrpc: "2.0", id: body.id, error: { code: -32601, message: body.method } });
      }
      return Response.json({ jsonrpc: "2.0", id: body.id, result });
    },
  });

  const apiServer = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url);
      if (req.headers.get("authorization") !== `Bearer ${apiKey}`) {
        return Response.json({ error: "Unauthorized" }, { status: 401 });
      }
      if (req.method === "POST" && url.pathname === `/v1/wallets/${ownerAddress}/inspect`) {
        return Response.json({
          state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
          scope_id: "scope_demo_01",
          state_versions: ["a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3"],
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          slot: 454547887,
          unix_timestamp: Math.floor(Date.now() / 1000),
          coverage: {
            complete: true,
            protocols_checked: ["spl-token", "token-2022", "subscriptions", "squads-v4", "stake"],
            scopes_observed: 1,
            targets_discovered: 3,
            targets_verified: 3,
            targets_unverified: 0,
            unread_accounts: 0,
          },
          runtime_warnings: [],
          market_status: "live",
          economy_summary: {
            total_nominal_usd_at_risk: 118750.0,
            total_realizable_drain_usd: 109450.0,
            priced_authorities_count: 3,
            unpriced_authorities_count: 0,
            highest_risk_authority: {
              authorization_id: `Stake111:${ownerAddress}:withdraw:spend`,
              source: "StakeBunkerAccount1111111111111111111111111",
              protocol: "stake",
              mint: "So11111111111111111111111111111111111111112",
              symbol: "SOL",
              nominal_usd_at_risk: 100000.0,
              realizable_drain_usd: 100000.0,
              revocable: false,
              state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
            },
            by_protocol_usd: { "spl-token": 18750.0, stake: 100000.0 },
            market_as_of_unix: Math.floor(Date.now() / 1000),
          },
          stake_postures: [
            {
              stake_account: "StakeBunkerAccount1111111111111111111111111",
              posture: "intact",
              staker: ownerAddress,
              withdrawer: ownerAddress,
              custodian: "SquadsPQFalconMultisig111111111111111111111",
              delegated_lamports: 500000000000,
              lockup_in_force: true,
              lockup_unix_timestamp: Math.floor(Date.now() / 1000) + 90 * 86400,
              lockup_epoch: 1052,
              seconds_remaining: 90 * 86400,
              custodian_is_eoa: false,
              reasons: [],
            },
          ],
          authorizations: [
            {
              authorization: {
                id: `spl:${fixture.source}:delegate:spend`,
                resource: { namespace: "solana:token-account", id: fixture.source },
                native_context: { protocol: "spl-token" },
              },
              state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
              scope_id: "scope_demo_01",
              plain_summary:
                "Forgotten DEX bot delegate can take up to 500,000 PUMPX (~$16,250.00 nominal PUMPX at risk; ~$6,950.00 realizable drain across $13,900.00 pool reserves; extreme 24h volatility).",
              allowance_label: "Up to 500,000 PUMPX",
              status_label: { label: "Active" },
              revocable: true,
              market: {
                mint: "6NwarBvDkXhByqVp2Qkq5i9XbtA2B3Bwe8SWGu9vpump",
                symbol: "PUMPX",
                name: "Longtail PumpX",
                price_usd: 0.0325,
                token_balance_ui: 500000,
                delegated_allowance_ui: 500000,
                nominal_usd_at_risk: 16250.0,
                realizable_drain_usd: 6950.0,
                total_reserve_usd: 13900.0,
                price_change_24h_pct: 142.8,
                launchpad_graduated: true,
                market_risk_flags: ["extreme_24h_volatility", "unverified_market_cap"],
              },
            },
            {
              authorization: {
                id: "spl:UsdcTokenAcc1111111111111111111111111111111:delegate:spend",
                resource: { namespace: "solana:token-account", id: "UsdcTokenAcc1111111111111111111111111111111" },
                native_context: { protocol: "spl-token" },
              },
              state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
              scope_id: "scope_demo_01",
              plain_summary: "Router can take up to 2,500 USDC (~$2,500.00 nominal USDC at risk).",
              allowance_label: "Up to 2,500 USDC",
              status_label: { label: "Active" },
              revocable: true,
              market: {
                mint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                symbol: "USDC",
                price_usd: 1.0,
                nominal_usd_at_risk: 2500.0,
                realizable_drain_usd: 2500.0,
                total_reserve_usd: 500000000.0,
                market_risk_flags: [],
              },
            },
          ],
          unverified: [],
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/prepare") {
        return Response.json({
          simulation_id: "sim_agent_demo_01",
          state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          min_context_slot: 454547887,
          signing_transaction_base64: reviewedTxBase64,
          lifetime: { blockhash: blockhashStr, last_valid_block_height: 200 },
          changes: [{ kind: "removed", authorization: { id: `spl:${fixture.source}:delegate:spend` } }],
          execution_agreement: true,
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/revalidate") {
        return Response.json({
          state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
          observation_id: "obs_reval_demo",
          slot: 454547888,
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/verify") {
        return Response.json({
          verification_id: "ver_demo_sha256_9b3f8a1e",
          signature: submittedSig ?? "sig",
          finalized_slot: 454547892,
          after_snapshot_id: "f409a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9",
          changes: [{ kind: "removed", authorization: { id: `spl:${fixture.source}:delegate:spend` } }],
          replay_url: "/v1/evidence/revoke/ver_demo_sha256_9b3f8a1e",
        });
      }
      if (req.method === "GET" && url.pathname === "/v1/evidence/revoke/ver_demo_sha256_9b3f8a1e") {
        return Response.json({
          verification_id: "ver_demo_sha256_9b3f8a1e",
          kind: "revoke",
          state_version: "a91f4c7e8d02b5f0e1c4a2b3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3",
          observation_id: "f409a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9",
          signature: submittedSig ?? "sig",
          finalized_slot: 454547892,
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          program_versions: [{ program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA" }],
          changes: [{ kind: "removed", authorization: { id: `spl:${fixture.source}:delegate:spend` } }],
          bundle_sha256: "sha256:7f4d2e9b8c1a3056f8e2d4c9a1b0e7f3a2c5d8e9b1f0a4c7d6e3b2a1908f7e6d",
          replay_verified: true,
        });
      }
      return Response.json({ error: "Not found" }, { status: 404 });
    },
  });

  try {
    const client = new VelonClient({ baseUrl: apiServer.url.toString(), apiKey });
    const rpc = createSolanaRpc(rpcServer.url.toString());
    const mcp = new VelonMcpServer({
      client,
      rpc,
      signTransaction: async (txBytes) =>
        new Uint8Array(
          encoder.encode(
            await partiallySignTransaction([owner], decoder.decode(txBytes)),
          ),
        ),
    });

    console.log(`\n[Velon Agent] Mode: SELF-CONTAINED DEMO (wallet=${ownerAddress})`);
    console.log("[Velon Agent] Step 1/3: Calling MCP tool `velon_inspect_wallet_exposure`...");
    const inspectRes = await mcp.callTool("velon_inspect_wallet_exposure", { address: ownerAddress });
    if (inspectRes.isError) throw new Error(inspectRes.content[0]?.text);
    const inspection = inspectRes.structuredContent as WalletInspection;
    printSummary(inspection);

    const highestRevocable = pickHighestRevocableRisk(inspection);
    if (!highestRevocable) throw new Error("Expected revocable long-tail authority in demo.");
    const source = extractSource(highestRevocable);

    console.log(
      `\n[Velon Agent] Step 2/3: Targeting highest revocable USD blast-radius grant -> ${highestRevocable.market?.symbol ?? source} (${fmtUsd(highestRevocable.market?.nominal_usd_at_risk)} nominal / ${fmtUsd(highestRevocable.market?.realizable_drain_usd)} realizable, flags=[${highestRevocable.market?.market_risk_flags.join(", ")}])`,
    );
    console.log("[Velon Agent] Step 3/3: Calling MCP tool `velon_execute_kill_switch` (dual-verified Agave SVM + RPC -> exact-bytes Ed25519 sign -> finalize -> offline proof)...");

    const execRes = await mcp.callTool("velon_execute_kill_switch", {
      state_version: highestRevocable.state_version,
      source,
    });
    if (execRes.isError) throw new Error(execRes.content[0]?.text);
    printProofReceipt(execRes.structuredContent as Record<string, unknown>);
  } finally {
    apiServer.stop(true);
    rpcServer.stop(true);
  }
}

function printSummary(inspection: WalletInspection): void {
  const econ = inspection.economy_summary;
  console.log(`  Market Status:       ${inspection.market_status ?? "unavailable"}`);
  if (econ) {
    console.log(`  Total Nominal Risk:  ${fmtUsd(econ.total_nominal_usd_at_risk)}`);
    console.log(`  Realizable Drain:    ${fmtUsd(econ.total_realizable_drain_usd)}`);
    console.log(
      `  Authorities Priced:  ${econ.priced_authorities_count} priced / ${econ.unpriced_authorities_count} unpriced`,
    );
    console.log(`  By Protocol (USD):   ${JSON.stringify(econ.by_protocol_usd)}`);
  }
  for (const stake of inspection.stake_postures ?? []) {
    console.log(
      `  Stake Bunker Mode:   ${stake.stake_account} posture=${stake.posture} (${(stake.delegated_lamports / 1e9).toFixed(2)} SOL)`,
    );
  }
  for (const auth of inspection.authorizations) {
    console.log(
      `  - [${auth.revocable ? "REVOCABLE" : "READ-ONLY"}] ${auth.market?.symbol ?? "TOKEN"} | nominal=${fmtUsd(auth.market?.nominal_usd_at_risk)} | realizable=${fmtUsd(auth.market?.realizable_drain_usd)} | ${auth.plain_summary}`,
    );
  }
}

function pickHighestRevocableRisk(inspection: WalletInspection): InspectedAuthorization | undefined {
  return [...inspection.authorizations]
    .filter((a) => a.revocable)
    .sort(
      (a, b) =>
        (b.market?.nominal_usd_at_risk ?? -1) - (a.market?.nominal_usd_at_risk ?? -1),
    )[0];
}

function extractSource(auth: InspectedAuthorization): string {
  const record = auth.authorization as {
    id?: string;
    resource?: { id?: string };
    native_context?: { protocol?: string };
  };
  if (record.native_context?.protocol === "subscriptions" && typeof record.id === "string") {
    return record.id.split(":")[1] ?? record.resource?.id ?? "";
  }
  return record.resource?.id ?? "";
}

function printProofReceipt(receipt: Record<string, unknown>): void {
  const evidence = receipt.evidence as Record<string, unknown> | undefined;
  console.log("\n=== VELON DUAL-VERIFIED KILL-SWITCH RECEIPT ===");
  console.log(`  verification_id:     ${receipt.verification_id}`);
  console.log(`  signature:           ${receipt.signature}`);
  console.log(`  finalized_slot:      ${receipt.finalized_slot}`);
  console.log(`  execution_agreement: ${receipt.execution_agreement}`);
  console.log(`  after_snapshot_id:   ${receipt.after_snapshot_id}`);
  console.log(`  replay_url:          ${receipt.replay_url}`);
  console.log(`  bundle_sha256:       ${evidence?.bundle_sha256}`);
  console.log(`  replay_verified:     ${evidence?.replay_verified}`);
  console.log("===============================================\n");
}

const useFixture = process.argv.includes("--fixture") || !process.env.VELON_API_URL;
(useFixture ? runFixtureMode() : runLiveMode()).catch((err) => {
  console.error(`[Velon Agent] Failed: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
