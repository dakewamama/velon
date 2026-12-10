import { afterEach, beforeAll, expect, test } from "bun:test";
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
import { VelonApiError, VelonClient } from "../index";
import fixture from "./fixtures/spl-revoke-signing.json";

const decoder = getTransactionDecoder();
const encoder = getTransactionEncoder();
const messageDecoder = getCompiledTransactionMessageDecoder();
let owner: CryptoKeyPair;
let ownerAddress: string;
let reviewedTxBase64: string;
let blockhashStr: string;
const servers: ReturnType<typeof Bun.serve>[] = [];

afterEach(() => {
  for (const s of servers.splice(0)) s.stop(true);
});

beforeAll(async () => {
  owner = await generateKeyPair();
  ownerAddress = await getAddressFromPublicKey(owner.publicKey);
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

test("VelonClient covers inspect, diff, dual-verified revokeAndVerify, compact evidence, program identity, and monitor lifecycle", async () => {
  const apiKey = "vl_live_test_secret_key";
  const seenAuth: string[] = [];
  let submittedSig: string | undefined;
  const monitors = new Map<string, Record<string, unknown>>();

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
          throw new Error(`Unexpected RPC method: ${body.method}`);
      }
      return Response.json({ jsonrpc: "2.0", id: body.id, result });
    },
  });
  servers.push(rpcServer);

  const apiServer = Bun.serve({
    port: 0,
    async fetch(req) {
      const auth = req.headers.get("Authorization") ?? "";
      seenAuth.push(auth);
      if (auth !== `Bearer ${apiKey}`) {
        return Response.json(
          { error: "Unauthorized" },
          {
            status: 401,
            headers: { "X-RateLimit-Limit": "120", "X-RateLimit-Remaining": "0" },
          },
        );
      }
      const url = new URL(req.url);
      const headers = {
        "X-RateLimit-Limit": "120",
        "X-RateLimit-Remaining": "119",
      };
      if (req.method === "POST" && url.pathname.endsWith("/inspect")) {
        return Response.json(
          {
            state_version: "snap_1",
            scope_id: "scope_1",
            state_versions: ["snap_1"],
            cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
            slot: 100,
            unix_timestamp: 1800000000,
            coverage: {
              complete: true,
              protocols_checked: ["spl-token"],
              scopes_observed: 1,
              targets_discovered: 1,
              targets_verified: 1,
              targets_unverified: 0,
              unread_accounts: 0,
            },
            runtime_warnings: [],
            authorizations: [
              {
                authorization: { id: "spl:src:delegate:spend" },
                state_version: "snap_1",
                scope_id: "scope_1",
                plain_summary: "Address can take up to 50 USDC.",
                allowance_label: "Up to 50 USDC",
                status_label: { label: "In force" },
                exposure: "50 USDC of the 100 USDC here now",
                revocable: true,
              },
            ],
            unverified: [],
          },
          { headers },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/diff") {
        const body = (await req.json()) as {
          before_snapshot_id: string;
          after_snapshot_id: string;
        };
        expect(body.before_snapshot_id).toBe("snap_1");
        expect(body.after_snapshot_id).toBe("snap_2");
        return Response.json(
          {
            scope_id: "scope_1",
            before_slot: 100,
            after_slot: 102,
            changes: [{ kind: "removed", authorization: { id: "spl:src:delegate:spend" } }],
            summaries: [
              {
                kind: "removed",
                authorization_id: "spl:src:delegate:spend",
                plain_summary: "Approval removed.",
                allowance_label: "Up to 50 USDC",
              },
            ],
          },
          { headers },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/prepare") {
        return Response.json(
          {
            simulation_id: "sim_1",
            state_version: "snap_1",
            cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
            min_context_slot: 100,
            signing_transaction_base64: reviewedTxBase64,
            lifetime: { blockhash: blockhashStr, last_valid_block_height: 200 },
            changes: [{ kind: "removed", authorization: { id: "spl:src:delegate:spend" } }],
            execution_agreement: true,
          },
          { headers },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/revalidate") {
        const body = (await req.json()) as { reviewed_transaction: string };
        expect(body.reviewed_transaction).toBe(reviewedTxBase64);
        return Response.json(
          { state_version: "snap_1", observation_id: "obs_reval", slot: 101 },
          { headers },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/actions/revoke/verify") {
        const body = (await req.json()) as { signed_transaction: string };
        expect(body.signed_transaction).not.toBe(reviewedTxBase64);
        return Response.json(
          {
            verification_id: "ver_1",
            signature: submittedSig ?? "sig",
            finalized_slot: 102,
            after_snapshot_id: "snap_2",
            changes: [{ kind: "removed", authorization: { id: "spl:src:delegate:spend" } }],
            replay_url: "/v1/evidence/revoke/ver_1",
          },
          { headers },
        );
      }
      if (req.method === "GET" && url.pathname === "/v1/evidence/revoke/ver_1") {
        const includeElf = url.searchParams.get("include_elf") === "true";
        return Response.json(
          {
            verification_id: "ver_1",
            kind: "revoke",
            state_version: "snap_1",
            observation_id: "snap_2",
            signature: submittedSig ?? "sig",
            finalized_slot: 102,
            cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
            program_versions: [],
            changes: [],
            bundle_sha256: "sha256:abc",
            replay_verified: true,
            ...(includeElf ? { raw_elfs_base64: { pda: "AQID" } } : {}),
          },
          { headers },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/programs/attestations") {
        const body = (await req.json()) as Record<string, unknown>;
        return Response.json(
          {
            id: "att_1",
            cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
            program_id: body.program_id,
            label: body.label,
            verifier_kind: body.verifier_kind,
            expected_unpadded_elf_hash: body.expected_unpadded_elf_hash,
            expected_loaded_text_hash: body.expected_loaded_text_hash,
            expected_loaded_ro_hash: body.expected_loaded_ro_hash,
            expected_sbpf_version: body.expected_sbpf_version,
            source_repo: body.source_repo,
            source_commit: body.source_commit,
            toolchain: body.toolchain,
            proof_theorem: body.proof_theorem ?? null,
            proof_axioms: body.proof_axioms ?? [],
            equiv_commit: body.equiv_commit ?? null,
            artifact_url: body.artifact_url ?? null,
            registered_by_tenant: "acme",
            created_at: 1800000000,
          },
          { status: 201, headers },
        );
      }
      if (req.method === "GET" && url.pathname.startsWith("/v1/programs/")) {
        return Response.json(
          {
            cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
            program_id: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            programdata_address: "3gvYRKWyXRR9xKWe1ZjPhLY5ZJRN7KDB4rFZFGoJfFk2",
            deployment_slot: 419472000,
            observed_slot: 454547887,
            upgrade_authority: null,
            immutable: true,
            unpadded_elf_hash: "sha256:0000000000000000000000000000000000000000000000000000000000008190",
            catalogued: true,
            identity: {
              raw_elf_hash: "sha256:8190",
              sbpf_version: 0,
              relocations: {},
              loader_revision: "9476",
              environment_hash: "sha256:env",
              loaded_text_hash: "sha256:text",
              loaded_ro_hash: "sha256:ro",
              effective_executable_hash: "sha256:eff",
            },
            runtime: {
              revision: "a203",
              environment_hash: "sha256:env",
              evidence_reference: "features:mainnet:100",
            },
            runtime_warnings: [],
            attestation: {
              status: "certified",
              matched_registry_id: "att_1",
              proof_provenance: null,
            },
          },
          { headers },
        );
      }
      if (req.method === "POST" && url.pathname === "/v1/monitors") {
        const body = (await req.json()) as {
          address: string;
          webhook_url: string;
          poll_interval_s?: number;
        };
        const mon = {
          id: "mon_1",
          tenant_id: "acme",
          cluster: "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
          address: body.address,
          protocols: ["spl-token"],
          webhook_url: body.webhook_url,
          webhook_secret: "whsec_secret",
          poll_interval_s: body.poll_interval_s ?? 60,
          last_snapshot_id: null,
          last_slot: null,
          active: true,
        };
        monitors.set("mon_1", mon);
        return Response.json(mon, { status: 201, headers });
      }
      if (req.method === "GET" && url.pathname === "/v1/monitors") {
        return Response.json([...monitors.values()], { headers });
      }
      if (req.method === "GET" && url.pathname === "/v1/monitors/mon_1/alerts") {
        return Response.json(
          [
            {
              id: "alt_1",
              monitor_id: "mon_1",
              kind: "authority.added",
              before_snapshot_id: "snap_1",
              after_snapshot_id: "snap_2",
              payload: { kind: "authority.added" },
              created_at: 1800000001,
              delivered_at: 1800000002,
              attempts: 1,
            },
          ],
          { headers },
        );
      }
      if (req.method === "DELETE" && url.pathname === "/v1/monitors/mon_1") {
        monitors.delete("mon_1");
        return new Response(null, { status: 204, headers });
      }
      return Response.json({ error: "Not found" }, { status: 404, headers });
    },
  });
  servers.push(apiServer);

  const client = new VelonClient({
    baseUrl: apiServer.url.toString(),
    apiKey,
  });

  // 1. Inspect wallet
  const inspection = await client.inspectWallet(ownerAddress, {
    protocols: ["spl-token"],
  });
  expect(inspection.state_version).toBe("snap_1");
  expect(inspection.authorizations).toHaveLength(1);
  expect(inspection.authorizations[0]?.revocable).toBe(true);

  // 2. Dual-verified revokeAndVerify using headless Ed25519 signer + Solana RPC
  const rpc = createSolanaRpc(rpcServer.url.toString());
  const result = await client.revokeAndVerify({
    stateVersion: inspection.state_version!,
    source: fixture.source,
    rpc,
    signTransaction: async (txBytes) =>
      new Uint8Array(
        encoder.encode(
          await partiallySignTransaction([owner], decoder.decode(txBytes)),
        ),
      ),
  });
  expect(result.prepared.execution_agreement).toBe(true);
  expect(result.revalidated.slot).toBe(101);
  expect(result.verified.verification_id).toBe("ver_1");
  expect(result.verified.signature).toBe(submittedSig!);

  // 3. Diff
  const diff = await client.diff("snap_1", "snap_2");
  expect(diff.changes).toHaveLength(1);
  expect(diff.summaries[0]?.kind).toBe("removed");

  // 4. Compact vs full evidence
  const compact = await client.getEvidence("ver_1");
  expect(compact.replay_verified).toBe(true);
  expect(compact.raw_elfs_base64).toBeUndefined();
  const full = await client.getEvidence("ver_1", { includeElf: true });
  expect(full.raw_elfs_base64?.pda).toBe("AQID");

  // 5. Program identity & attestation registration
  const att = await client.registerProgramAttestation({
    programId: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
    label: "percolator-lean",
    verifierKind: "lean-svm",
    expectedUnpaddedElfHash: "sha256:" + "a".repeat(64),
    expectedLoadedTextHash: "sha256:" + "b".repeat(64),
    expectedLoadedRoHash: "sha256:" + "c".repeat(64),
    expectedSbpfVersion: 3,
    sourceRepo: "https://github.com/aeyakovenko/percolator-lean",
    sourceCommit: "deadbeef",
    toolchain: "lean-svm@11988d8",
    proofTheorem: "Percolator.Safety.solvency_preserved",
  });
  expect(att.id).toBe("att_1");
  const prog = await client.getProgramIdentity(
    "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
  );
  expect(prog.catalogued).toBe(true);
  expect(prog.immutable).toBe(true);
  expect(prog.attestation.status).toBe("certified");

  // 6. Monitor CRUD + alerts
  const created = await client.createMonitor({
    address: ownerAddress,
    webhookUrl: "https://hooks.example/velon",
    pollIntervalSeconds: 30,
  });
  expect(created.id).toBe("mon_1");
  expect(created.webhook_secret).toBe("whsec_secret");
  expect(await client.listMonitors()).toHaveLength(1);
  const alerts = await client.listMonitorAlerts("mon_1");
  expect(alerts[0]?.kind).toBe("authority.added");
  await client.deleteMonitor("mon_1");
  expect(await client.listMonitors()).toHaveLength(0);

  // 7. Unauthorized error surfaces structured VelonApiError
  const badClient = new VelonClient({
    baseUrl: apiServer.url.toString(),
    apiKey: "vl_live_invalid",
  });
  await expect(badClient.listMonitors()).rejects.toBeInstanceOf(VelonApiError);
  expect(seenAuth.every((h) => h.startsWith("Bearer "))).toBe(true);
});
