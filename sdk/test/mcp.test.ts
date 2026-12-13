import { afterEach, beforeAll, expect, test } from "bun:test";
import { getAddressEncoder, getAddressFromPublicKey } from "@solana/addresses";
import { createKeyPairFromBytes } from "@solana/keys";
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
  MCP_PROTOCOL_VERSION,
  VELON_MCP_TOOLS,
  VelonClient,
  VelonMcpServer,
  type JsonRpcResponse,
} from "../index";
import fixture from "./fixtures/spl-revoke-signing.json";

const decoder = getTransactionDecoder();
const encoder = getTransactionEncoder();
const messageDecoder = getCompiledTransactionMessageDecoder();
let owner: CryptoKeyPair;
let ownerSecretJson: string;
let ownerAddress: string;
let reviewedTxBase64: string;
let blockhashStr: string;
const servers: ReturnType<typeof Bun.serve>[] = [];

afterEach(() => {
  for (const s of servers.splice(0)) s.stop(true);
});

beforeAll(async () => {
  // Deterministic 64-byte Ed25519 keypair so both in-process and stdio child tests can sign.
  const pair = (await crypto.subtle.generateKey("Ed25519", true, ["sign", "verify"])) as CryptoKeyPair;
  const pkcs8 = new Uint8Array(await crypto.subtle.exportKey("pkcs8", pair.privateKey));
  const rawPriv = pkcs8.slice(pkcs8.length - 32);
  const rawPub = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
  const secret64 = new Uint8Array(64);
  secret64.set(rawPriv, 0);
  secret64.set(rawPub, 32);
  ownerSecretJson = JSON.stringify(Array.from(secret64));
  owner = await createKeyPairFromBytes(secret64);
  const brandedAddress = await getAddressFromPublicKey(owner.publicKey);
  ownerAddress = brandedAddress;
  expect(new Uint8Array(getAddressEncoder().encode(brandedAddress))).toEqual(rawPub);
  const original = decoder.decode(
    new Uint8Array(Buffer.from(fixture.signing_transaction, "base64")),
  );
  const message = messageDecoder.decode(original.messageBytes);
  if (message.version !== "legacy") throw new Error("Expected legacy fixture");
  blockhashStr = message.lifetimeToken;
  const reviewedBytes = new Uint8Array(
    encoder.encode({
      messageBytes: getCompiledTransactionMessageEncoder().encode({
        ...message,
        staticAccounts: [ownerAddress as never, ...message.staticAccounts.slice(1)],
      }) as TransactionMessageBytes,
      signatures: { [ownerAddress]: null },
    }),
  );
  reviewedTxBase64 = Buffer.from(reviewedBytes).toString("base64");
});

function createMockVelonStack() {
  const apiKey = "vl_live_mcp_test";
  let submittedSig: string | undefined;
  let lastMonitorBody: Record<string, unknown> | undefined;

  const rpcServer = Bun.serve({
    port: 0,
    async fetch(req) {
      const body = (await req.json()) as {
        id: number;
        method: string;
        params?: unknown[];
      };
      let result: unknown;
      switch (body.method) {
        case "getGenesisHash":
          result = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
          break;
        case "getBlockHeight":
          result = 50;
          break;
        case "isBlockhashValid":
          result = { context: { slot: 100 }, value: true };
          break;
        case "sendTransaction": {
          const b64 = String(body.params?.[0] ?? "");
          const tx = decoder.decode(new Uint8Array(Buffer.from(b64, "base64")));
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
  servers.push(rpcServer);

  const apiServer = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url);
      if (req.headers.get("authorization") !== `Bearer ${apiKey}`) {
        return Response.json({ error: "Unauthorized" }, { status: 401 });
      }
      if (req.method === "POST" && url.pathname === `/v1/wallets/${ownerAddress}/inspect`) {
        return Response.json({
          state_version: "snap_longtail_01",
          scope_id: "scope_01",
          state_versions: ["snap_longtail_01"],
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          slot: 454547887,
          unix_timestamp: 1800000000,
          coverage: {
            complete: true,
            protocols_checked: ["spl-token", "token-2022", "subscriptions", "squads-v4", "stake"],
            scopes_observed: 1,
            targets_discovered: 2,
            targets_verified: 2,
            targets_unverified: 0,
            unread_accounts: 0,
          },
          runtime_warnings: [],
          market_status: "live",
          economy_summary: {
            total_nominal_usd_at_risk: 104200.0,
            total_realizable_drain_usd: 101500.0,
            priced_authorities_count: 2,
            unpriced_authorities_count: 0,
            highest_risk_authority: {
              authorization_id: "spl:ltai:delegate:spend",
              source: fixture.source,
              protocol: "spl-token",
              mint: "LTaiPumpMint1111111111111111111111111111111",
              symbol: "LTAI",
              nominal_usd_at_risk: 4200.0,
              realizable_drain_usd: 1500.0,
              revocable: true,
              state_version: "snap_longtail_01",
            },
            by_protocol_usd: { "spl-token": 4200.0, stake: 100000.0 },
            market_as_of_unix: 1800000000,
          },
          stake_postures: [
            {
              stake_account: "StakeBunker11111111111111111111111111111111",
              posture: "intact",
              staker: ownerAddress,
              withdrawer: ownerAddress,
              custodian: "SquadsPQFalcon11111111111111111111111111111",
              delegated_lamports: 500000000000,
              lockup_in_force: true,
              lockup_unix_timestamp: 1850000000,
              lockup_epoch: 1052,
              seconds_remaining: 50000000,
              custodian_is_eoa: false,
              reasons: [],
            },
          ],
          authorizations: [
            {
              authorization: {
                id: "spl:ltai:delegate:spend",
                resource: { namespace: "solana:token-account", id: fixture.source },
                native_context: { protocol: "spl-token" },
              },
              state_version: "snap_longtail_01",
              scope_id: "scope_01",
              plain_summary:
                "Delegate can take up to 80 LTAI (~$4,200.00 nominal LTAI at risk; ~$1,500.00 realizable drain across $3,000.00 pool reserves; illiquid pool).",
              allowance_label: "Up to 80 LTAI",
              status_label: { label: "Active" },
              revocable: true,
              market: {
                mint: "LTaiPumpMint1111111111111111111111111111111",
                symbol: "LTAI",
                price_usd: 52.5,
                nominal_usd_at_risk: 4200.0,
                realizable_drain_usd: 1500.0,
                total_reserve_usd: 3000.0,
                market_risk_flags: ["illiquid_pool", "ungraduated_bonding_curve"],
              },
            },
          ],
          unverified: [],
        });
      }
      if (req.method === "GET" && url.pathname.startsWith("/v1/programs/")) {
        return Response.json({
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          program_id: "PercoLean1111111111111111111111111111111111",
          programdata_address: "PercoData1111111111111111111111111111111111",
          deployment_slot: 454547000,
          observed_slot: 454547887,
          upgrade_authority: null,
          immutable: true,
          unpadded_elf_hash: "sha256:" + "a".repeat(64),
          catalogued: false,
          identity: {
            raw_elf_hash: "sha256:" + "b".repeat(64),
            sbpf_version: 3,
            relocations: {},
            loader_revision: "9476",
            environment_hash: "sha256:env",
            loaded_text_hash: "sha256:text",
            loaded_ro_hash: "sha256:ro",
            effective_executable_hash: "sha256:eff",
          },
          runtime: { revision: "a203", environment_hash: "sha256:env", evidence_reference: "features:mainnet" },
          runtime_warnings: [],
          attestation: {
            status: "certified",
            matched_registry_id: "att_percolator_01",
            proof_provenance: {
              label: "percolator-lean",
              verifier_kind: "lean-svm",
              source_repo: "https://github.com/aeyakovenko/percolator-lean",
              source_commit: "deadbeef",
              toolchain: "lean-svm@11988d8",
              proof_theorem: "Percolator.Safety.solvency_preserved",
              proof_axioms: ["propext", "Classical.choice", "Quot.sound"],
              equiv_commit: null,
              artifact_url: null,
              registered_by_tenant: "auditor",
              created_at: 1800000000,
            },
          },
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/prepare") {
        return Response.json({
          simulation_id: "sim_mcp_1",
          state_version: "snap_longtail_01",
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          min_context_slot: 100,
          signing_transaction_base64: reviewedTxBase64,
          lifetime: { blockhash: blockhashStr, last_valid_block_height: 200 },
          changes: [{ kind: "removed", authorization: { id: "spl:ltai:delegate:spend" } }],
          execution_agreement: true,
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/revalidate") {
        return Response.json({ state_version: "snap_longtail_01", observation_id: "obs_2", slot: 101 });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/verify") {
        return Response.json({
          verification_id: "ver_mcp_01",
          signature: submittedSig ?? "sig",
          finalized_slot: 102,
          after_snapshot_id: "snap_after_02",
          changes: [{ kind: "removed", authorization: { id: "spl:ltai:delegate:spend" } }],
          replay_url: "/v1/evidence/revoke/ver_mcp_01",
        });
      }
      if (req.method === "GET" && url.pathname === "/v1/evidence/revoke/ver_mcp_01") {
        return Response.json({
          verification_id: "ver_mcp_01",
          kind: "revoke",
          state_version: "snap_longtail_01",
          observation_id: "snap_after_02",
          signature: submittedSig ?? "sig",
          finalized_slot: 102,
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          program_versions: [],
          changes: [{ kind: "removed", authorization: { id: "spl:ltai:delegate:spend" } }],
          bundle_sha256: "sha256:" + "c".repeat(64),
          replay_verified: true,
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/monitors") {
        lastMonitorBody = (await req.json()) as Record<string, unknown>;
        return Response.json(
          {
            id: "mon_mcp_1",
            tenant_id: "agent",
            cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
            address: lastMonitorBody.address,
            protocols: lastMonitorBody.protocols ?? ["spl-token", "token-2022", "subscriptions", "squads-v4", "stake"],
            webhook_url: lastMonitorBody.webhook_url,
            webhook_secret: "whsec_mcp",
            poll_interval_s: lastMonitorBody.poll_interval_s ?? 60,
            max_total_usd_exposure: lastMonitorBody.max_total_usd_exposure,
            max_single_grant_usd: lastMonitorBody.max_single_grant_usd,
            alert_on_24h_spike_pct: lastMonitorBody.alert_on_24h_spike_pct,
            last_snapshot_id: null,
            last_slot: null,
            active: true,
          },
          { status: 201 },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/transactions/simulate") {
        const body = (await req.json()) as Record<string, unknown>;
        return Response.json({
          simulation_id: "fw_mcp_01",
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          slot: 454547887,
          signer: body.signer,
          message_version: "legacy",
          verdict: "block",
          simulation_succeeded: true,
          findings: [
            {
              severity: "critical",
              code: "cpi_token_owner_takeover",
              message: "Simulated execution transfers token account ownership.",
            },
          ],
          authority_changes: [],
          bunker_posture_changes: [],
          program_verifications: [],
          market_status: "live",
          delta_usd_exposure: {
            total_added_nominal_usd: 5000,
            total_added_realizable_drain_usd: 2000,
            priced_changes_count: 1,
            unpriced_changes_count: 0,
          },
          runtime_warnings: [],
          plain_summary: "BLOCKED: cpi_token_owner_takeover",
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/batch-prepare") {
        const body = (await req.json()) as Record<string, unknown>;
        return Response.json({
          batch_simulation_id: "batch_mcp_01",
          wallet: body.wallet,
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          min_context_slot: 100,
          state_versions: ["snap_longtail_01"],
          transactions: [
            {
              chunk_index: 0,
              signing_transaction_base64: reviewedTxBase64,
              lifetime: { blockhash: blockhashStr, last_valid_block_height: 200 },
              sources: [fixture.source],
              instruction_count: 1,
              execution_agreement: true,
              changes: [{ kind: "removed", authorization: { id: "spl:ltai:delegate:spend" } }],
            },
          ],
          total_revoked_count: 1,
          skipped_unrevocable: [],
          eliminated_nominal_usd: 4200,
          eliminated_realizable_drain_usd: 1500,
          market_status: "live",
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/batch-verify") {
        const body = (await req.json()) as Record<string, unknown>;
        return Response.json({
          verification_id: "bver_mcp_01",
          signature: submittedSig ?? "sig",
          finalized_slot: 105,
          wallet: body.wallet,
          verified_sources: body.sources ?? [fixture.source],
          removed_count: 1,
          all_delegates_cleared: true,
        });
      }
      return Response.json({ error: "Not found" }, { status: 404 });
    },
  });
  servers.push(apiServer);

  return {
    apiKey,
    apiUrl: apiServer.url.toString(),
    rpcUrl: rpcServer.url.toString(),
    getSubmittedSig: () => submittedSig,
    getLastMonitorBody: () => lastMonitorBody,
  };
}

test("VelonMcpServer exposes all 5 MCP tools and executes end-to-end JSON-RPC calls cleanly", async () => {
  const stack = createMockVelonStack();
  const client = new VelonClient({ baseUrl: stack.apiUrl, apiKey: stack.apiKey });
  const rpc = createSolanaRpc(stack.rpcUrl);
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

  // 1. initialize + ping + tools/list
  const init = await mcp.handleRequest({ jsonrpc: "2.0", id: 1, method: "initialize" });
  expect((init?.result as Record<string, unknown>).protocolVersion).toBe(MCP_PROTOCOL_VERSION);
  expect(await mcp.handleRequest({ jsonrpc: "2.0", method: "notifications/initialized" })).toBeNull();
  const list = await mcp.handleRequest({ jsonrpc: "2.0", id: 2, method: "tools/list" });
  const tools = (list?.result as { tools: typeof VELON_MCP_TOOLS }).tools;
  expect(tools.map((t) => t.name)).toEqual([
    "velon_inspect_wallet_exposure",
    "velon_check_program_identity",
    "velon_prepare_kill_switch",
    "velon_execute_kill_switch",
    "velon_create_exposure_monitor",
    "velon_preflight_transaction",
    "velon_panic_revoke_wallet",
  ]);

  // 2. velon_inspect_wallet_exposure
  const inspectResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 3,
    method: "tools/call",
    params: {
      name: "velon_inspect_wallet_exposure",
      arguments: { address: ownerAddress },
    },
  });
  const inspectData = (inspectResp?.result as { structuredContent: Record<string, unknown>; isError?: boolean });
  expect(inspectData.isError).toBeUndefined();
  expect(inspectData.structuredContent.market_status).toBe("live");
  expect(
    (inspectData.structuredContent.economy_summary as Record<string, unknown>).total_nominal_usd_at_risk,
  ).toBe(104200.0);

  // 3. velon_check_program_identity
  const progResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 4,
    method: "tools/call",
    params: {
      name: "velon_check_program_identity",
      arguments: { program_id: "PercoLean1111111111111111111111111111111111" },
    },
  });
  const progData = (progResp?.result as { structuredContent: Record<string, unknown> }).structuredContent;
  expect((progData.attestation as Record<string, unknown>).status).toBe("certified");

  // 4. velon_prepare_kill_switch
  const prepResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 5,
    method: "tools/call",
    params: {
      name: "velon_prepare_kill_switch",
      arguments: { state_version: "snap_longtail_01", source: fixture.source },
    },
  });
  const prepData = (prepResp?.result as { structuredContent: Record<string, unknown> }).structuredContent;
  expect(prepData.execution_agreement).toBe(true);

  // 5. velon_execute_kill_switch (full revalidate -> sign -> submit -> verify -> compact evidence!)
  const execResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 6,
    method: "tools/call",
    params: {
      name: "velon_execute_kill_switch",
      arguments: { state_version: "snap_longtail_01", source: fixture.source },
    },
  });
  const execData = (execResp?.result as { structuredContent: Record<string, unknown> }).structuredContent;
  expect(execData.verification_id).toBe("ver_mcp_01");
  expect(execData.signature).toBe(stack.getSubmittedSig()!);
  expect((execData.evidence as Record<string, unknown>).replay_verified).toBe(true);

  // 6. velon_create_exposure_monitor with USD policy thresholds
  const monResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 7,
    method: "tools/call",
    params: {
      name: "velon_create_exposure_monitor",
      arguments: {
        address: ownerAddress,
        webhook_url: "https://agent.example/velon-hook",
        max_total_usd_exposure: 5000,
        max_single_grant_usd: 1000,
        alert_on_24h_spike_pct: 50,
      },
    },
  });
  const monData = (monResp?.result as { structuredContent: Record<string, unknown> }).structuredContent;
  expect(monData.id).toBe("mon_mcp_1");
  expect(stack.getLastMonitorBody()?.max_single_grant_usd).toBe(1000);
  expect(stack.getLastMonitorBody()?.max_total_usd_exposure).toBe(5000);
  expect(stack.getLastMonitorBody()?.alert_on_24h_spike_pct).toBe(50);

  // 6b. velon_preflight_transaction
  const preflightResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 8,
    method: "tools/call",
    params: {
      name: "velon_preflight_transaction",
      arguments: {
        transaction_base64: reviewedTxBase64,
        signer: ownerAddress,
        max_new_usd_exposure: 1000,
      },
    },
  });
  const preflightData = (preflightResp?.result as { structuredContent: Record<string, unknown> })
    .structuredContent;
  expect(preflightData.verdict).toBe("block");

  // 6c. velon_panic_revoke_wallet (execute=true runs batch-prepare -> exact sign -> submit -> batch-verify)
  const panicResp = await mcp.handleRequest({
    jsonrpc: "2.0",
    id: 9,
    method: "tools/call",
    params: {
      name: "velon_panic_revoke_wallet",
      arguments: {
        wallet: ownerAddress,
        execute: true,
      },
    },
  });
  const panicData = (panicResp?.result as { structuredContent: Record<string, unknown> })
    .structuredContent;
  expect((panicData.prepared as Record<string, unknown>).total_revoked_count).toBe(1);
  expect(((panicData.verified as Array<Record<string, unknown>>)[0])?.all_delegates_cleared).toBe(
    true,
  );

  // 7. Missing headless signer returns clean structured isError without crashing.
  const readOnlyMcp = new VelonMcpServer({ client });
  const noSigner = await readOnlyMcp.callTool("velon_execute_kill_switch", {
    state_version: "snap_longtail_01",
    source: fixture.source,
  });
  expect(noSigner.isError).toBe(true);
});

test("MCP stdio binary serves newline-delimited JSON-RPC over real stdin/stdout", async () => {
  const stack = createMockVelonStack();
  const proc = Bun.spawn([process.execPath, "src/mcp.ts"], {
    cwd: new URL("..", import.meta.url).pathname,
    env: {
      ...process.env,
      VELON_API_URL: stack.apiUrl,
      VELON_API_KEY: stack.apiKey,
      SOLANA_RPC_URL: stack.rpcUrl,
      VELON_SIGNER_SECRET_JSON: ownerSecretJson,
    },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });

  const requests = [
    JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize" }),
    JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }),
    JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list" }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: { name: "velon_inspect_wallet_exposure", arguments: { address: ownerAddress } },
    }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 4,
      method: "tools/call",
      params: {
        name: "velon_check_program_identity",
        arguments: { program_id: "PercoLean1111111111111111111111111111111111" },
      },
    }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 5,
      method: "tools/call",
      params: {
        name: "velon_prepare_kill_switch",
        arguments: { state_version: "snap_longtail_01", source: fixture.source },
      },
    }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 6,
      method: "tools/call",
      params: {
        name: "velon_execute_kill_switch",
        arguments: { state_version: "snap_longtail_01", source: fixture.source },
      },
    }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 7,
      method: "tools/call",
      params: {
        name: "velon_create_exposure_monitor",
        arguments: {
          address: ownerAddress,
          webhook_url: "https://agent.example/velon-hook",
          max_single_grant_usd: 1000,
          max_total_usd_exposure: 5000,
        },
      },
    }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 8,
      method: "tools/call",
      params: {
        name: "velon_preflight_transaction",
        arguments: {
          transaction_base64: reviewedTxBase64,
          signer: ownerAddress,
        },
      },
    }),
    JSON.stringify({
      jsonrpc: "2.0",
      id: 9,
      method: "tools/call",
      params: {
        name: "velon_panic_revoke_wallet",
        arguments: {
          wallet: ownerAddress,
          execute: true,
        },
      },
    }),
  ];
  proc.stdin.write(`${requests.join("\n")}\n`);
  proc.stdin.end();

  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  expect(stderr).toBe("");
  expect(code).toBe(0);

  const lines = stdout
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line) as JsonRpcResponse);
  expect(lines).toHaveLength(9);
  expect(lines[0]?.id).toBe(1);
  expect(lines[1]?.id).toBe(2);
  const listedTools = (lines[1]?.result as { tools: typeof VELON_MCP_TOOLS }).tools;
  expect(listedTools).toHaveLength(7);
  for (const tool of listedTools) {
    expect(tool.inputSchema.type).toBe("object");
  }
  const byId = new Map(lines.map((l) => [l.id, l.result as { structuredContent: Record<string, unknown>; isError?: boolean }]));
  expect(byId.get(3)?.isError).toBeUndefined();
  expect(byId.get(3)?.structuredContent.market_status).toBe("live");
  expect(byId.get(4)?.isError).toBeUndefined();
  expect((byId.get(4)?.structuredContent.attestation as Record<string, unknown>).status).toBe("certified");
  expect(byId.get(5)?.isError).toBeUndefined();
  expect(byId.get(5)?.structuredContent.execution_agreement).toBe(true);
  expect(byId.get(6)?.isError).toBeUndefined();
  expect(byId.get(6)?.structuredContent.verification_id).toBe("ver_mcp_01");
  expect(byId.get(7)?.isError).toBeUndefined();
  expect(byId.get(7)?.structuredContent.id).toBe("mon_mcp_1");
  expect(byId.get(8)?.isError).toBeUndefined();
  expect(byId.get(8)?.structuredContent.verdict).toBe("block");
  expect(byId.get(9)?.isError).toBeUndefined();
  expect(
    ((byId.get(9)?.structuredContent.verified as Array<Record<string, unknown>>)[0])
      ?.all_delegates_cleared,
  ).toBe(true);
});
