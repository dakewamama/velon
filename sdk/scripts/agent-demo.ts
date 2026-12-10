#!/usr/bin/env bun
/**
 * Velon Autonomous Agent Kill-Switch Demo
 *
 * Drives the full autonomous agent workflow through `@velon/sdk` and `VelonMcpServer`:
 *   1. Inspect wallet standing authorities with CoinGecko long-tail USD blast radius.
 *   2. Identify the highest-risk revocable delegate by nominal USD exposure.
 *   3. Prepare dual-verified revoke simulation (Agave Mollusk SVM + Solana RPC agreement).
 *   4. Execute revalidate, exact-bytes headless Ed25519 sign, submission, and finalized verify.
 *   5. Output the compact offline-replayable SHA-256 verification receipt.
 *
 * Modes:
 *   - Live mode: set VELON_API_URL, VELON_API_KEY, WALLET_ADDRESS (and optionally
 *     VELON_SIGNER_KEYPAIR_PATH + SOLANA_RPC_URL to execute live).
 *   - Fixture mode (--fixture or when VELON_API_URL is unset): automatically spawns the
 *     compiled Rust `authorization-api` release binary (if present via VELON_AUTHZ_BIN,
 *     CARGO_TARGET_DIR/release/authorization-api, or runtime/target/release/authorization-api)
 *     against a local mock Solana RPC serving the real mainnet SPL Token ELF and a mock
 *     CoinGecko Onchain API server.
 */

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { getAddressEncoder, getAddressFromPublicKey } from "@solana/addresses";
import { generateKeyPair } from "@solana/keys";
import { createSolanaRpc } from "@solana/rpc";
import {
  getSignatureFromTransaction,
  getTransactionDecoder,
  getTransactionEncoder,
  partiallySignTransaction,
} from "@solana/transactions";
import {
  VelonClient,
  VelonMcpServer,
  loadHeadlessSignerFromEnv,
  type InspectedAuthorization,
  type WalletInspection,
} from "../index.ts";

const MAINNET_CLUSTER = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const SPL_TOKEN_PROGRAM = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const SPL_PROGRAMDATA = "3gvYRKWyXRR9xKWe1ZjPhLY5ZJRN7KDB4rFZFGoJfFk2";
const FEATURE_PROGRAM = "Feature111111111111111111111111111111111111";
const SYSVAR_CLOCK = "SysvarC1ock11111111111111111111111111111111";
const BASE_SLOT = 454547887;
const BASE_EPOCH = 1052;
const BASE_TS = 1791463325;

function fmtUsd(value: number | undefined): string {
  if (value === undefined || !Number.isFinite(value)) return "unpriced";
  return `$${value.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
}

function findAuthzBinary(): string | undefined {
  const sdkRoot = resolve(import.meta.dir, "..");
  const repoRoot = resolve(sdkRoot, "..");
  const targetDir = process.env.CARGO_TARGET_DIR?.trim();
  const candidates = [
    process.env.VELON_AUTHZ_BIN?.trim(),
    targetDir ? join(targetDir, "release", "authorization-api") : undefined,
    join(repoRoot, "runtime", "target", "release", "authorization-api"),
    targetDir ? join(targetDir, "debug", "authorization-api") : undefined,
    join(repoRoot, "runtime", "target", "debug", "authorization-api"),
  ].filter((p): p is string => Boolean(p));
  return candidates.find((p) => existsSync(p));
}

function packMintAccount(decimals: number): Record<string, unknown> {
  const data = Buffer.alloc(82);
  // supply = 1_000_000_000_000_000
  data.writeBigUInt64LE(1_000_000_000_000_000n, 36);
  data[44] = decimals;
  data[45] = 1; // is_initialized
  return {
    lamports: 1461600,
    data: [data.toString("base64"), "base64"],
    owner: SPL_TOKEN_PROGRAM,
    executable: false,
    rentEpoch: 0,
    space: 82,
  };
}

function packTokenAccount(
  mintBytes: ArrayLike<number>,
  ownerBytes: ArrayLike<number>,
  amount: bigint,
  delegateBytes: ArrayLike<number> | null,
  delegatedAmount: bigint,
): { raw: Buffer; json: Record<string, unknown> } {
  const data = Buffer.alloc(165);
  Buffer.from(mintBytes).copy(data, 0);
  Buffer.from(ownerBytes).copy(data, 32);
  data.writeBigUInt64LE(amount, 64);
  if (delegateBytes) {
    data.writeUInt32LE(1, 72);
    Buffer.from(delegateBytes).copy(data, 76);
  }
  data[108] = 1; // AccountState::Initialized
  data.writeBigUInt64LE(delegatedAmount, 121);
  return {
    raw: data,
    json: {
      lamports: 2039280,
      data: [data.toString("base64"), "base64"],
      owner: SPL_TOKEN_PROGRAM,
      executable: false,
      rentEpoch: 0,
      space: 165,
    },
  };
}

function makeClockAccount(baseClockBuf: Buffer, slot: number, ts: number): Record<string, unknown> {
  const copy = Buffer.from(baseClockBuf);
  copy.writeBigUInt64LE(BigInt(slot), 0);
  copy.writeBigInt64LE(BigInt(ts), 32);
  return {
    lamports: 1,
    data: [copy.toString("base64"), "base64"],
    owner: "Sysvar1111111111111111111111111111111111111",
    executable: false,
    rentEpoch: 0,
    space: copy.length,
  };
}

async function freePort(): Promise<number> {
  const probe = Bun.serve({ port: 0, fetch: () => new Response("ok") });
  const port = probe.port ?? 0;
  probe.stop(true);
  return port;
}

async function waitForHealth(baseUrl: string, timeoutMs = 15000): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const r = await fetch(`${baseUrl}/identity`);
      if (r.ok) return;
    } catch {
      // retry until bound
    }
    await Bun.sleep(100);
  }
  throw new Error(`authorization-api serve at ${baseUrl} did not become ready in ${timeoutMs}ms`);
}

async function runRealBinaryFixtureDemo(): Promise<void> {
  const bin = findAuthzBinary();
  if (!bin) {
    throw new Error(
      "Could not find compiled authorization-api binary. Build it first with: cd runtime && cargo build --release --bin authorization-api",
    );
  }
  const repoRoot = resolve(import.meta.dir, "..", "..");
  const fixturesDir = join(repoRoot, "runtime", "services", "catalyst-indexer", "tests", "fixtures");
  const sanitizeU64Max = (raw: string): string => raw.replaceAll("18446744073709551615", "0");
  const splResp = JSON.parse(
    sanitizeU64Max(readFileSync(join(fixturesDir, "mainnet-spl-response.json"), "utf8")),
  ) as {
    result: { value: Array<Record<string, unknown>> };
  };
  const featuresResp = JSON.parse(
    sanitizeU64Max(readFileSync(join(fixturesDir, "mainnet-features-response.json"), "utf8")),
  ) as { result: Record<string, unknown> };

  const splProgramDataAcc = splResp.result.value[0]!;
  const baseClockAcc = splResp.result.value[2] as { data: [string, string] };
  const baseClockBuf = Buffer.from(baseClockAcc.data[0], "base64");
  const splProgramAcc = splResp.result.value[3]!;

  const encoder = getAddressEncoder();
  const txDecoder = getTransactionDecoder();
  const txEncoder = getTransactionEncoder();

  const ownerKp = await generateKeyPair();
  const ownerAddr = await getAddressFromPublicKey(ownerKp.publicKey);
  const emptyKp = await generateKeyPair();
  const emptyAddr = await getAddressFromPublicKey(emptyKp.publicKey);
  const delegateKp = await generateKeyPair();
  const delegateAddr = await getAddressFromPublicKey(delegateKp.publicKey);
  const mintPumpKp = await generateKeyPair();
  const mintPumpAddr = await getAddressFromPublicKey(mintPumpKp.publicKey);
  const mintUsdcKp = await generateKeyPair();
  const mintUsdcAddr = await getAddressFromPublicKey(mintUsdcKp.publicKey);
  const srcPumpKp = await generateKeyPair();
  const srcPumpAddr = await getAddressFromPublicKey(srcPumpKp.publicKey);
  const srcUsdcKp = await generateKeyPair();
  const srcUsdcAddr = await getAddressFromPublicKey(srcUsdcKp.publicKey);
  const blockhashKp = await generateKeyPair();
  const replacementBlockhash = await getAddressFromPublicKey(blockhashKp.publicKey);

  const ownerBytes = encoder.encode(ownerAddr);
  const delegateBytes = encoder.encode(delegateAddr);
  const mintPumpBytes = encoder.encode(mintPumpAddr);
  const mintUsdcBytes = encoder.encode(mintUsdcAddr);

  // 1,000,000,000 PUMPX held & delegated at scientific-notation price "1.23e-5" ($12,300 nominal)
  // with $8,000 pool reserves ($4,000 realizable drain) + 2,500 USDC at $1.00 ($2,500 nominal).
  const srcPump = packTokenAccount(
    mintPumpBytes,
    ownerBytes,
    1_000_000_000_000_000n,
    delegateBytes,
    1_000_000_000_000_000n,
  );
  const srcPumpRevokedBuf = Buffer.from(srcPump.raw);
  srcPumpRevokedBuf.fill(0, 72, 76);
  srcPumpRevokedBuf.fill(0, 121, 129);
  const srcPumpRevokedJson = {
    ...srcPump.json,
    data: [srcPumpRevokedBuf.toString("base64"), "base64"],
  };
  const srcUsdc = packTokenAccount(
    mintUsdcBytes,
    ownerBytes,
    2_500_000_000n,
    delegateBytes,
    2_500_000_000n,
  );

  const ownerSystemAcc = {
    lamports: 5_000_000,
    data: ["", "base64"],
    owner: "11111111111111111111111111111111",
    executable: false,
    rentEpoch: 0,
    space: 0,
  };
  const emptyAcc = {
    lamports: 0,
    data: ["", "base64"],
    owner: "11111111111111111111111111111111",
    executable: false,
    rentEpoch: 0,
    space: 0,
  };

  const accounts: Record<string, Record<string, unknown>> = {
    [SPL_PROGRAMDATA]: splProgramDataAcc,
    [SPL_TOKEN_PROGRAM]: splProgramAcc,
    [mintPumpAddr]: packMintAccount(6),
    [mintUsdcAddr]: packMintAccount(6),
    [srcPumpAddr]: srcPump.json,
    [srcUsdcAddr]: srcUsdc.json,
    [ownerAddr]: ownerSystemAcc,
    [delegateAddr]: emptyAcc,
  };

  let stage = 0; // 0 = active before revoke, 1 = finalized after revoke
  let submittedTxBase64: string | undefined;
  let submittedSig: string | undefined;

  const rpcServer = Bun.serve({
    port: 0,
    async fetch(req) {
      const body = (await req.json()) as { id: number; method: string; params?: unknown[] };
      const curSlot = stage === 0 ? BASE_SLOT : BASE_SLOT + 5;
      const curTs = stage === 0 ? BASE_TS : BASE_TS + 5;
      const curPump = stage === 0 ? srcPump.json : srcPumpRevokedJson;
      let result: unknown;

      switch (body.method) {
        case "getGenesisHash":
          result = MAINNET_CLUSTER;
          break;
        case "getSlot":
          result = curSlot;
          break;
        case "getBlockHeight":
          result = 50;
          break;
        case "isBlockhashValid":
          result = { context: { slot: curSlot }, value: true };
          break;
        case "getEpochInfo":
          result = {
            absoluteSlot: curSlot,
            blockHeight: curSlot,
            epoch: BASE_EPOCH,
            slotIndex: 100,
            slotsInEpoch: 432000,
            transactionCount: 1,
          };
          break;
        case "getTokenAccountsByOwner": {
          const queryOwner = String(body.params?.[0] ?? "");
          const filter = (body.params?.[1] ?? {}) as { programId?: string };
          const list =
            queryOwner === ownerAddr && filter.programId === SPL_TOKEN_PROGRAM
              ? [
                  { pubkey: srcPumpAddr, account: curPump },
                  { pubkey: srcUsdcAddr, account: srcUsdc.json },
                ]
              : [];
          result = { context: { slot: curSlot }, value: list };
          break;
        }
        case "getProgramAccounts": {
          const prog = String(body.params?.[0] ?? "");
          if (prog === FEATURE_PROGRAM) {
            const copy = structuredClone(featuresResp.result) as { context: { slot: number } };
            copy.context.slot = curSlot;
            result = copy;
          } else {
            result = [];
          }
          break;
        }
        case "getMultipleAccounts": {
          const keys = (body.params?.[0] ?? []) as string[];
          const cfg = (body.params?.[1] ?? {}) as { dataSlice?: { offset: number; length: number } };
          const values = keys.map((k) => {
            if (k === SYSVAR_CLOCK) return makeClockAccount(baseClockBuf, curSlot, curTs);
            const acc = k === srcPumpAddr ? curPump : accounts[k];
            if (!acc) return null;
            if (cfg.dataSlice) {
              const raw = Buffer.from((acc.data as [string, string])[0], "base64");
              const slice = raw.subarray(cfg.dataSlice.offset, cfg.dataSlice.offset + cfg.dataSlice.length);
              return { ...acc, data: [slice.toString("base64"), "base64"], space: slice.length };
            }
            return acc;
          });
          result = { context: { slot: curSlot }, value: values };
          break;
        }
        case "simulateTransaction": {
          const simCfg = (body.params?.[1] ?? {}) as { accounts?: { addresses?: string[] } };
          const addrs = simCfg.accounts?.addresses ?? [];
          const simAccs = addrs.map((k) => {
            if (k === srcPumpAddr) return srcPumpRevokedJson;
            if (k === SYSVAR_CLOCK) return makeClockAccount(baseClockBuf, curSlot, curTs);
            return accounts[k] ?? null;
          });
          result = {
            context: { slot: curSlot },
            value: {
              err: null,
              accounts: simAccs,
              replacementBlockhash: {
                blockhash: replacementBlockhash,
                lastValidBlockHeight: 999999,
              },
            },
          };
          break;
        }
        case "sendTransaction": {
          submittedTxBase64 = String(body.params?.[0] ?? "");
          const decoded = txDecoder.decode(new Uint8Array(Buffer.from(submittedTxBase64, "base64")));
          submittedSig = getSignatureFromTransaction(decoded);
          stage = 1;
          result = submittedSig;
          break;
        }
        case "getTransaction": {
          result = {
            slot: BASE_SLOT + 5,
            blockTime: BASE_TS + 5,
            transaction: [submittedTxBase64, "base64"],
            meta: {
              err: null,
              status: { Ok: null },
              fee: 15000,
              preBalances: [5000000],
              postBalances: [4985000],
              innerInstructions: [],
              logMessages: [],
              preTokenBalances: [],
              postTokenBalances: [],
              rewards: [],
            },
          };
          break;
        }
        default:
          return Response.json({ jsonrpc: "2.0", id: body.id, error: { code: -32601, message: body.method } });
      }
      return Response.json({ jsonrpc: "2.0", id: body.id, result });
    },
  });

  let cgRequests = 0;
  const cgServer = Bun.serve({
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      cgRequests++;
      if (url.pathname.startsWith("/onchain/networks/solana/tokens/multi/")) {
        const addrs = url.pathname.split("/").pop()?.split(",") ?? [];
        const data: unknown[] = [];
        const included: unknown[] = [];
        for (const m of addrs) {
          if (m === mintPumpAddr) {
            data.push({
              id: `solana_${m}`,
              type: "token",
              attributes: {
                address: m,
                name: "Longtail PumpX",
                symbol: "PUMPX",
                decimals: 6,
                price_usd: "1.23e-5",
                fdv_usd: "12300000",
                market_cap_usd: null,
                total_reserve_in_usd: "8000.0",
                volume_usd: { h24: "420000" },
                coingecko_coin_id: null,
                launchpad_details: { graduation_percentage: 74, completed: false },
              },
              relationships: {
                top_pools: { data: [{ id: "solana_pool_pumpx", type: "pool" }] },
              },
            });
            included.push({
              id: "solana_pool_pumpx",
              type: "pool",
              attributes: { price_change_percentage: { h24: "142.8" } },
            });
          } else if (m === mintUsdcAddr) {
            data.push({
              id: `solana_${m}`,
              type: "token",
              attributes: {
                address: m,
                name: "USD Coin",
                symbol: "USDC",
                decimals: 6,
                price_usd: "1.0",
                fdv_usd: "40000000000",
                market_cap_usd: "40000000000",
                total_reserve_in_usd: "500000000",
                volume_usd: { h24: "4000000000" },
                coingecko_coin_id: "usd-coin",
              },
              relationships: {
                top_pools: { data: [{ id: "solana_pool_usdc", type: "pool" }] },
              },
            });
            included.push({
              id: "solana_pool_usdc",
              type: "pool",
              attributes: { price_change_percentage: { h24: "0.01" } },
            });
          }
        }
        return Response.json({ data, included });
      }
      return Response.json({ error: "not found" }, { status: 404 });
    },
  });

  const splRawData = Buffer.from((splProgramDataAcc.data as [string, string])[0], "base64");
  let splElfEnd = splRawData.length;
  while (splElfEnd > 45 && splRawData[splElfEnd - 1] === 0) splElfEnd--;
  const splUnpaddedHex = createHash("sha256").update(splRawData.subarray(45, splElfEnd)).digest("hex");

  const osecServer = Bun.serve({
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === `/status/${SPL_TOKEN_PROGRAM}`) {
        return Response.json({
          is_verified: true,
          message: "On chain program verified",
          on_chain_hash: splUnpaddedHex,
          executable_hash: splUnpaddedHex,
          last_verified_at: "2026-12-10T18:00:00Z",
          repo_url: "https://github.com/solana-program/token",
          commit: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
          lib_name: "spl_token",
          is_frozen: true,
          is_closed: false,
        });
      }
      return Response.json({ is_verified: false }, { status: 404 });
    },
  });

  const workDir = join(tmpdir(), `velon-agent-demo-${process.pid}-${Date.now()}`);
  mkdirSync(workDir, { recursive: true });
  const dbUrl = `sqlite://${join(workDir, "demo.db")}`;

  const keyProc = Bun.spawnSync(
    [bin, "api-key", "create", "--tenant", "hackathon-agent", "--tier", "enterprise", "--rpm", "240"],
    { env: { ...process.env, DATABASE_URL: dbUrl }, stdout: "pipe", stderr: "pipe" },
  );
  if (keyProc.exitCode !== 0) {
    throw new Error(`api-key create failed: ${Buffer.from(keyProc.stderr).toString()}`);
  }
  const createdKey = JSON.parse(Buffer.from(keyProc.stdout).toString()) as { api_key: string };

  const apiPort = await freePort();
  const apiUrl = `http://127.0.0.1:${apiPort}`;
  const serverProc = Bun.spawn([bin, "serve", `127.0.0.1:${apiPort}`], {
    env: {
      ...process.env,
      DATABASE_URL: dbUrl,
      RPC_URL: rpcServer.url.toString(),
      COINGECKO_API_KEY: "cg-demo-fixture-key",
      COINGECKO_API_TIER: "pro",
      COINGECKO_BASE_URL: cgServer.url.toString().replace(/\/$/, ""),
      OTTERSEC_VERIFY_BASE_URL: osecServer.url.toString().replace(/\/$/, ""),
      MARKET_CACHE_TTL_S: "30",
      RUST_LOG: "error",
    },
    stdout: "ignore",
    stderr: "pipe",
  });

  // Second instance with COINGECKO_API_KEY unset for graceful degradation latency measurement.
  const noCgPort = await freePort();
  const noCgUrl = `http://127.0.0.1:${noCgPort}`;
  const noCgDbUrl = `sqlite://${join(workDir, "nocg.db")}`;
  const noCgEnv = { ...process.env };
  delete noCgEnv.COINGECKO_API_KEY;
  delete noCgEnv.COINGECKO_BASE_URL;
  const noCgKeyProc = Bun.spawnSync(
    [bin, "api-key", "create", "--tenant", "hackathon-agent", "--tier", "enterprise", "--rpm", "240"],
    { env: { ...noCgEnv, DATABASE_URL: noCgDbUrl }, stdout: "pipe", stderr: "pipe" },
  );
  if (noCgKeyProc.exitCode !== 0) {
    throw new Error(`nocg api-key create failed: ${Buffer.from(noCgKeyProc.stderr).toString()}`);
  }
  const noCgKey = JSON.parse(Buffer.from(noCgKeyProc.stdout).toString()) as { api_key: string };
  const noCgProc = Bun.spawn([bin, "serve", `127.0.0.1:${noCgPort}`], {
    env: {
      ...noCgEnv,
      DATABASE_URL: noCgDbUrl,
      RPC_URL: rpcServer.url.toString(),
      OTTERSEC_VERIFY_BASE_URL: osecServer.url.toString().replace(/\/$/, ""),
      RUST_LOG: "error",
    },
    stdout: "ignore",
    stderr: "pipe",
  });

  try {
    await Promise.all([waitForHealth(apiUrl), waitForHealth(noCgUrl)]);

    const client = new VelonClient({ baseUrl: apiUrl, apiKey: createdKey.api_key });
    const rpc = createSolanaRpc(rpcServer.url.toString());
    const mcp = new VelonMcpServer({
      client,
      rpc,
      signTransaction: async (txBytes) =>
        new Uint8Array(
          txEncoder.encode(await partiallySignTransaction([ownerKp], txDecoder.decode(txBytes))),
        ),
    });

    console.log(`[Velon Agent] Mode: RELEASE BINARY FIXTURE (${bin})`);
    console.log(`[Velon Agent] Wallet: ${ownerAddr}`);

    // Warm lazy catalog and epoch feature cache on an empty wallet (0 mints, 0 CoinGecko calls)
    // on both servers so live, cached, and unavailable measurements compare steady-state latency.
    const noCgClient = new VelonClient({ baseUrl: noCgUrl, apiKey: noCgKey.api_key });
    await Promise.all([
      client.inspectWallet(emptyAddr, { protocols: ["spl-token"] }),
      noCgClient.inspectWallet(emptyAddr, { protocols: ["spl-token"] }),
    ]);

    const tLive = performance.now();
    const inspectLive = await mcp.callTool("velon_inspect_wallet_exposure", {
      address: ownerAddr,
      protocols: ["spl-token"],
    });
    const liveMs = performance.now() - tLive;
    if (inspectLive.isError) throw new Error(inspectLive.content[0]?.text);
    const inspection = inspectLive.structuredContent as WalletInspection;

    const cgHitsAfterLive = cgRequests;
    const tCached = performance.now();
    const inspectCached = await mcp.callTool("velon_inspect_wallet_exposure", {
      address: ownerAddr,
      protocols: ["spl-token"],
    });
    const cachedMs = performance.now() - tCached;
    if (inspectCached.isError) throw new Error(inspectCached.content[0]?.text);
    const cachedInspection = inspectCached.structuredContent as WalletInspection;

    // Graceful degradation with COINGECKO_API_KEY unset
    const tUnavailable = performance.now();
    const unavailInspection = await noCgClient.inspectWallet(ownerAddr, { protocols: ["spl-token"] });
    const unavailableMs = performance.now() - tUnavailable;

    if (inspection.state_version !== unavailInspection.state_version) {
      throw new Error("Determinism violation: Record.id differed between live and unavailable CoinGecko runs.");
    }

    console.log(
      `[Velon Benchmark] release_fixture live_ms=${liveMs.toFixed(2)} (status=${inspection.market_status}) cached_ms=${cachedMs.toFixed(2)} (status=${cachedInspection.market_status}, extra_cg_hits=${cgRequests - cgHitsAfterLive}) unavailable_ms=${unavailableMs.toFixed(2)} (status=${unavailInspection.market_status}, record_id_match=true)`,
    );

    printSummary(inspection);

    const target = pickHighestRevocableRisk(inspection);
    if (!target) throw new Error("Expected at least one revocable authority.");
    const source = extractSource(target);

    console.log(
      `[Velon Agent] Highest revocable USD risk: ${target.market?.symbol ?? source} (${fmtUsd(target.market?.nominal_usd_at_risk)} nominal, ${fmtUsd(target.market?.realizable_drain_usd)} realizable, flags=[${(target.market?.market_risk_flags ?? []).join(", ")}])`,
    );

    const prepRes = await mcp.callTool("velon_prepare_kill_switch", {
      state_version: target.state_version,
      source,
    });
    if (prepRes.isError) throw new Error(prepRes.content[0]?.text);
    const prepData = prepRes.structuredContent as { execution_agreement: boolean; simulation_id: string };
    console.log(
      `[Velon Agent] Prepared kill-switch: simulation_id=${prepData.simulation_id} execution_agreement=${prepData.execution_agreement}`,
    );

    const execRes = await mcp.callTool("velon_execute_kill_switch", {
      state_version: target.state_version,
      source,
    });
    if (execRes.isError) throw new Error(execRes.content[0]?.text);
    printProofReceipt(execRes.structuredContent as Record<string, unknown>);

    const progRes = await mcp.callTool("velon_check_program_identity", {
      program_id: SPL_TOKEN_PROGRAM,
    });
    if (progRes.isError) throw new Error(progRes.content[0]?.text);
    const progData = progRes.structuredContent as {
      unpadded_elf_hash: string;
      immutable: boolean;
      attestation: { status: string };
      ottersec?: { matches_observed_elf: boolean; repo_url?: string };
    };
    console.log(
      `[Velon Agent] Checked SPL Token program identity: unpadded_elf_hash=${progData.unpadded_elf_hash} immutable=${progData.immutable} attestation=${progData.attestation.status} ottersec_match=${progData.ottersec?.matches_observed_elf ?? false}`,
    );

    const monRes = await mcp.callTool("velon_create_exposure_monitor", {
      address: ownerAddr,
      webhook_url: "https://agent.example/velon-hook",
      max_single_grant_usd: 1000,
      max_total_usd_exposure: 5000,
      alert_on_24h_spike_pct: 50,
    });
    if (monRes.isError) throw new Error(monRes.content[0]?.text);
    const monData = monRes.structuredContent as { id: string; max_single_grant_usd: number };
    console.log(
      `[Velon Agent] Registered USD-threshold monitor: id=${monData.id} max_single_grant_usd=${monData.max_single_grant_usd}`,
    );
  } finally {
    serverProc.kill();
    noCgProc.kill();
    await Promise.allSettled([serverProc.exited, noCgProc.exited]);
    rpcServer.stop(true);
    cgServer.stop(true);
    osecServer.stop(true);
    rmSync(workDir, { recursive: true, force: true });
  }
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

  console.log(`[Velon Agent] Mode: LIVE (${baseUrl})`);
  console.log(`[Velon Agent] Inspecting wallet ${wallet}`);

  const inspectCall = await mcp.callTool("velon_inspect_wallet_exposure", { address: wallet });
  if (inspectCall.isError) throw new Error(inspectCall.content[0]?.text);
  const inspection = inspectCall.structuredContent as WalletInspection;
  printSummary(inspection);

  const target = pickHighestRevocableRisk(inspection);
  if (!target) {
    console.log("[Velon Agent] No revocable spending delegate found.");
    return;
  }
  const source = extractSource(target);
  console.log(
    `[Velon Agent] Highest revocable USD risk: ${target.market?.symbol ?? source} (${fmtUsd(target.market?.nominal_usd_at_risk)} nominal, ${fmtUsd(target.market?.realizable_drain_usd)} realizable)`,
  );

  if (signTransaction && rpc) {
    const exec = await mcp.callTool("velon_execute_kill_switch", {
      state_version: target.state_version,
      source,
    });
    if (exec.isError) throw new Error(exec.content[0]?.text);
    printProofReceipt(exec.structuredContent as Record<string, unknown>);
  } else {
    const prep = await mcp.callTool("velon_prepare_kill_switch", {
      state_version: target.state_version,
      source,
    });
    if (prep.isError) throw new Error(prep.content[0]?.text);
    console.log(JSON.stringify(prep.structuredContent, null, 2));
  }
}

function printSummary(inspection: WalletInspection): void {
  const econ = inspection.economy_summary;
  console.log(`  market_status:       ${inspection.market_status ?? "unavailable"}`);
  console.log(`  state_version:       ${inspection.state_version ?? "none"}`);
  if (econ) {
    console.log(`  total_nominal_usd:   ${fmtUsd(econ.total_nominal_usd_at_risk)}`);
    console.log(`  realizable_drain:    ${fmtUsd(econ.total_realizable_drain_usd)}`);
    console.log(
      `  authorities_priced:  ${econ.priced_authorities_count} priced, ${econ.unpriced_authorities_count} unpriced`,
    );
    console.log(`  by_protocol_usd:     ${JSON.stringify(econ.by_protocol_usd)}`);
  }
  for (const stake of inspection.stake_postures ?? []) {
    console.log(
      `  stake_bunker_mode:   ${stake.stake_account} posture=${stake.posture} (${(stake.delegated_lamports / 1e9).toFixed(2)} SOL)`,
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
    .sort((a, b) => (b.market?.nominal_usd_at_risk ?? -1) - (a.market?.nominal_usd_at_risk ?? -1))[0];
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
  console.log("[Velon Receipt]");
  console.log(`  verification_id:     ${receipt.verification_id}`);
  console.log(`  signature:           ${receipt.signature}`);
  console.log(`  finalized_slot:      ${receipt.finalized_slot}`);
  console.log(`  execution_agreement: ${receipt.execution_agreement}`);
  console.log(`  after_snapshot_id:   ${receipt.after_snapshot_id}`);
  console.log(`  replay_url:          ${receipt.replay_url}`);
  console.log(`  bundle_sha256:       ${evidence?.bundle_sha256}`);
  console.log(`  replay_verified:     ${evidence?.replay_verified}`);
}

const useFixture = process.argv.includes("--fixture") || !process.env.VELON_API_URL;
(useFixture ? runRealBinaryFixtureDemo() : runLiveMode()).catch((err) => {
  console.error(`[Velon Agent] Failed: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
