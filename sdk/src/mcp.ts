#!/usr/bin/env bun
/**
 * Zero-bloat Model Context Protocol (MCP) stdio server wrapping `@velon/sdk` (`VelonClient`).
 *
 * Exposes five agent-native tools over JSON-RPC 2.0 stdio so Claude, Codex, Cursor, and
 * autonomous agent runners can inspect Solana standing authorities with live CoinGecko USD
 * blast radius, verify certified sBPF v0/v3 programs, execute dual-verified kill-switches,
 * and create USD-threshold + authority-drift monitors.
 */

import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { createKeyPairFromBytes } from "@solana/keys";
import { createSolanaRpc } from "@solana/rpc";
import {
  getTransactionDecoder,
  getTransactionEncoder,
  partiallySignTransaction,
} from "@solana/transactions";
import {
  VelonApiError,
  VelonClient,
  type RevokeActionKind,
  type RevokeRpc,
  type SignTransactionCallback,
} from "./client.ts";

export const MCP_PROTOCOL_VERSION = "2025-03-26";
export const VELON_MCP_SERVER_NAME = "velon-mcp";
export const VELON_MCP_SERVER_VERSION = "0.1.0";

export interface McpToolDefinition {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
}

export interface JsonRpcRequest {
  jsonrpc?: string;
  id?: string | number | null;
  method: string;
  params?: Record<string, unknown>;
}

export interface JsonRpcResponse {
  jsonrpc: "2.0";
  id: string | number | null;
  result?: unknown;
  error?: { code: number; message: string; data?: unknown };
}

export interface McpToolCallResult {
  content: Array<{ type: "text"; text: string }>;
  structuredContent?: unknown;
  isError?: boolean;
}

export const VELON_MCP_TOOLS: readonly McpToolDefinition[] = [
  {
    name: "velon_inspect_wallet_exposure",
    description:
      "Inspect any Solana wallet, treasury, or AI agent address and return all standing authorities across SPL Token, Token-2022, Subscriptions, Squads V4, and Native Stake, along with certified sBPF executable identities, Quantum Bunker Mode stake posture, and live CoinGecko USD blast radius (nominal USD at risk, liquidity-adjusted realizable drain, and risk flags).",
    inputSchema: {
      type: "object",
      properties: {
        address: {
          type: "string",
          description: "Base58 Solana wallet, treasury, multisig, or agent public key.",
        },
        protocols: {
          type: "array",
          items: {
            type: "string",
            enum: ["spl-token", "token-2022", "subscriptions", "squads-v4", "stake", "swig"],
          },
          description:
            "Optional subset of protocols to inspect. Omit to inspect all five supported Solana protocols.",
        },
      },
      required: ["address"],
      additionalProperties: false,
    },
  },
  {
    name: "velon_check_program_identity",
    description:
      "Verify any BPF Loader-v3 sBPF v0 or v3 Solana program on-chain against Velon's certified ELF attestation registry, returning unpadded ELF SHA-256, loaded text/rodata hashes, upgrade authority, immutability status, and Lean/formal proof provenance.",
    inputSchema: {
      type: "object",
      properties: {
        program_id: {
          type: "string",
          description: "Base58 Solana program ID owned by BPFLoaderUpgradeab1e11111111111111111111111.",
        },
      },
      required: ["program_id"],
      additionalProperties: false,
    },
  },
  {
    name: "velon_prepare_kill_switch",
    description:
      "Run dual-verified (local Agave Mollusk SVM + Solana RPC) revoke or cancel simulation for a standing authority, returning the exact canonical unsigned wire transaction, blockhash lifetime, expected ARM authority diff, and execution_agreement boolean.",
    inputSchema: {
      type: "object",
      properties: {
        state_version: {
          type: "string",
          description: "The state_version SHA-256 snapshot ID returned by velon_inspect_wallet_exposure.",
        },
        source: {
          type: "string",
          description:
            "Base58 source token account (SPL / Token-2022) or delegation PDA (Subscriptions) to revoke.",
        },
        kind: {
          type: "string",
          enum: ["revoke", "cancel"],
          description: "Action kind: 'revoke' (default) or 'cancel' (for Subscriptions).",
        },
      },
      required: ["state_version", "source"],
      additionalProperties: false,
    },
  },
  {
    name: "velon_execute_kill_switch",
    description:
      "Execute the full dual-verified kill-switch lifecycle: prepare, revalidate against current finalized chain state, exact-bytes sign via configured headless signer, submit to Solana RPC, verify finalized removal on-chain, and fetch the compact offline-replayable SHA-256 evidence receipt.",
    inputSchema: {
      type: "object",
      properties: {
        state_version: {
          type: "string",
          description: "The state_version SHA-256 snapshot ID returned by velon_inspect_wallet_exposure.",
        },
        source: {
          type: "string",
          description: "Base58 source token account or delegation PDA to revoke.",
        },
        kind: {
          type: "string",
          enum: ["revoke", "cancel"],
          description: "Action kind: 'revoke' (default) or 'cancel'.",
        },
        include_elf: {
          type: "boolean",
          description: "Include raw sBPF ELF bytes in the returned evidence receipt (default false).",
        },
      },
      required: ["state_version", "source"],
      additionalProperties: false,
    },
  },
  {
    name: "velon_create_exposure_monitor",
    description:
      "Register a continuous background monitor emitting HMAC-SHA256 signed webhooks on authority drift, sBPF program upgrades, Quantum Bunker Mode expiry, and CoinGecko USD-threshold breaches (max_total_usd_exposure, max_single_grant_usd, alert_on_24h_spike_pct).",
    inputSchema: {
      type: "object",
      properties: {
        address: {
          type: "string",
          description: "Base58 Solana wallet, treasury, or agent address to monitor.",
        },
        webhook_url: {
          type: "string",
          description: "HTTP(S) endpoint that receives signed X-Velon-Signature webhook deliveries.",
        },
        protocols: {
          type: "array",
          items: {
            type: "string",
            enum: ["spl-token", "token-2022", "subscriptions", "squads-v4", "stake", "swig"],
          },
          description: "Protocols to watch (defaults to all five).",
        },
        poll_interval_s: {
          type: "number",
          description: "Polling interval in seconds (1 to 86400; default 60).",
        },
        webhook_secret: {
          type: "string",
          description: "Optional HMAC-SHA256 signing secret (auto-generated if omitted).",
        },
        max_total_usd_exposure: {
          type: "number",
          description: "Optional total wallet USD exposure threshold triggering exposure.threshold_breached.",
        },
        max_single_grant_usd: {
          type: "number",
          description: "Optional single-grant USD exposure threshold triggering exposure.threshold_breached.",
        },
        alert_on_24h_spike_pct: {
          type: "number",
          description: "Optional 24h token price spike percentage threshold triggering exposure.threshold_breached.",
        },
      },
      required: ["address", "webhook_url"],
      additionalProperties: false,
    },
  },
  {
    name: "velon_preflight_transaction",
    description:
      "Pre-sign standing-authority firewall for any unsigned or partially signed Legacy or Versioned V0 Solana transaction (resolving Address Lookup Tables). Detects CPI-hidden delegates, SetAuthority/Assign takeovers, Quantum Bunker Mode downgrades, program ELF mismatches against certified/OtterSec hashes, and CoinGecko delta USD blast radius, returning verdict allow, warn, or block.",
    inputSchema: {
      type: "object",
      properties: {
        transaction_base64: {
          type: "string",
          description: "Base64-encoded Solana Legacy or Versioned V0 transaction wire bytes.",
        },
        signer: {
          type: "string",
          description: "Base58 Solana signer / wallet address evaluating the transaction.",
        },
        max_new_usd_exposure: {
          type: "number",
          description: "Optional USD cap on newly granted standing spend exposure before blocking.",
        },
        block_uncertified_programs: {
          type: "boolean",
          description: "Block when any non-core invoked program is neither certified nor OtterSec verified.",
        },
        block_authority_takeover: {
          type: "boolean",
          description: "Block account ownership, SetAuthority, or Stake authority takeovers (default true).",
        },
        block_durable_nonce: {
          type: "boolean",
          description: "Block durable nonce transactions (default false; warns by default).",
        },
        block_bunker_weakening: {
          type: "boolean",
          description: "Block transactions that weaken Quantum Bunker Mode posture on Stake Accounts (default true).",
        },
      },
      required: ["transaction_base64", "signer"],
      additionalProperties: false,
    },
  },
  {
    name: "velon_panic_revoke_wallet",
    description:
      "One-slot atomic panic kill-switch: packs all revocable SPL Token and Token-2022 delegates for a wallet into dual-verified (local Agave Mollusk SVM + RPC execution agreement) batch revoke transaction(s). When execute=true and a headless signer + RPC are configured, signs exact reviewed bytes, submits, and verifies all delegates are cleared on-chain.",
    inputSchema: {
      type: "object",
      properties: {
        wallet: {
          type: "string",
          description: "Base58 Solana wallet address to emergency-revoke.",
        },
        state_versions: {
          type: "array",
          items: { type: "string" },
          description: "Optional snapshot state_versions from velon_inspect_wallet_exposure.",
        },
        sources: {
          type: "array",
          items: { type: "string" },
          description: "Optional subset of token account pubkeys to revoke; omit to wipe all revocable delegates.",
        },
        execute: {
          type: "boolean",
          description: "If true, sign, submit, and verify on-chain using configured headless signer + RPC (default false: prepare only).",
        },
      },
      required: ["wallet"],
      additionalProperties: false,
    },
  },
];

export interface VelonMcpServerOptions {
  client: VelonClient;
  signTransaction?: SignTransactionCallback;
  rpc?: RevokeRpc;
  submitSignedTransaction?: (
    signedTransactionBase64: string,
    signedBytes: Uint8Array,
  ) => Promise<void>;
  waitForFinality?: (signature: string) => Promise<void>;
}

/**
 * Load a headless Ed25519 signing callback from a standard 64-byte Solana CLI keypair JSON
 * (`VELON_SIGNER_SECRET_JSON` or file path in `VELON_SIGNER_KEYPAIR_PATH`).
 */
export async function loadHeadlessSignerFromEnv(
  env: Record<string, string | undefined> = process.env,
): Promise<SignTransactionCallback | undefined> {
  const inline = env.VELON_SIGNER_SECRET_JSON?.trim();
  const path = env.VELON_SIGNER_KEYPAIR_PATH?.trim();
  let rawJson: string | undefined;
  if (inline) {
    rawJson = inline;
  } else if (path) {
    rawJson = readFileSync(path, "utf8");
  } else {
    return undefined;
  }
  const parsed = JSON.parse(rawJson) as unknown;
  if (!Array.isArray(parsed) || parsed.length !== 64 || !parsed.every((n) => typeof n === "number")) {
    throw new Error("Headless signer keypair must be a JSON array of 64 bytes.");
  }
  const keypair = await createKeyPairFromBytes(Uint8Array.from(parsed));
  const decoder = getTransactionDecoder();
  const encoder = getTransactionEncoder();
  return async (txBytes: Uint8Array) => {
    const decoded = decoder.decode(txBytes);
    const signed = await partiallySignTransaction([keypair], decoded);
    return new Uint8Array(encoder.encode(signed));
  };
}

function requireString(args: Record<string, unknown>, key: string): string {
  const val = args[key];
  if (typeof val !== "string" || val.trim().length === 0) {
    throw new Error(`Missing or invalid required string parameter '${key}'.`);
  }
  return val.trim();
}

function optionalString(args: Record<string, unknown>, key: string): string | undefined {
  const val = args[key];
  if (val === undefined || val === null) return undefined;
  if (typeof val !== "string") {
    throw new Error(`Parameter '${key}' must be a string.`);
  }
  return val.trim() || undefined;
}

function optionalPositiveNumber(args: Record<string, unknown>, key: string): number | undefined {
  const val = args[key];
  if (val === undefined || val === null) return undefined;
  if (typeof val !== "number" || !Number.isFinite(val) || val <= 0) {
    throw new Error(`Parameter '${key}' must be a positive finite number.`);
  }
  return val;
}

function optionalStringArray(args: Record<string, unknown>, key: string): string[] | undefined {
  const val = args[key];
  if (val === undefined || val === null) return undefined;
  if (!Array.isArray(val) || !val.every((v) => typeof v === "string")) {
    throw new Error(`Parameter '${key}' must be an array of strings.`);
  }
  return val;
}

function parseKind(args: Record<string, unknown>): RevokeActionKind {
  const raw = optionalString(args, "kind");
  if (!raw || raw === "revoke") return "revoke";
  if (raw === "cancel") return "cancel";
  throw new Error("Parameter 'kind' must be 'revoke' or 'cancel'.");
}

function okResult(payload: unknown): McpToolCallResult {
  return {
    content: [{ type: "text", text: JSON.stringify(payload, null, 2) }],
    structuredContent: payload,
  };
}

function errResult(message: string, details?: unknown): McpToolCallResult {
  const body = details === undefined ? { error: message } : { error: message, details };
  return {
    isError: true,
    content: [{ type: "text", text: JSON.stringify(body, null, 2) }],
    structuredContent: body,
  };
}

export class VelonMcpServer {
  private readonly client: VelonClient;
  private readonly signTransaction?: SignTransactionCallback;
  private readonly rpc?: RevokeRpc;
  private readonly submitSignedTransaction?: (
    signedTransactionBase64: string,
    signedBytes: Uint8Array,
  ) => Promise<void>;
  private readonly waitForFinality?: (signature: string) => Promise<void>;

  constructor(options: VelonMcpServerOptions) {
    this.client = options.client;
    this.signTransaction = options.signTransaction;
    this.rpc = options.rpc;
    this.submitSignedTransaction = options.submitSignedTransaction;
    this.waitForFinality = options.waitForFinality;
  }

  async callTool(name: string, args: Record<string, unknown> = {}): Promise<McpToolCallResult> {
    try {
      switch (name) {
        case "velon_inspect_wallet_exposure": {
          const address = requireString(args, "address");
          const protocols = optionalStringArray(args, "protocols");
          const inspection = await this.client.inspectWallet(address, { protocols });
          return okResult(inspection);
        }
        case "velon_check_program_identity": {
          const programId = requireString(args, "program_id");
          const identity = await this.client.getProgramIdentity(programId);
          return okResult(identity);
        }
        case "velon_prepare_kill_switch": {
          const stateVersion = requireString(args, "state_version");
          const source = requireString(args, "source");
          const kind = parseKind(args);
          const prepared = await this.client.prepareRevoke({ stateVersion, source, kind });
          return okResult(prepared);
        }
        case "velon_execute_kill_switch": {
          if (!this.signTransaction) {
            return errResult(
              "No headless signer configured. Set VELON_SIGNER_KEYPAIR_PATH or VELON_SIGNER_SECRET_JSON before invoking velon_execute_kill_switch, or call velon_prepare_kill_switch for external wallet signing.",
            );
          }
          if (!this.rpc && !this.submitSignedTransaction) {
            return errResult(
              "No Solana RPC configured for transaction submission. Set SOLANA_RPC_URL before invoking velon_execute_kill_switch.",
            );
          }
          const stateVersion = requireString(args, "state_version");
          const source = requireString(args, "source");
          const kind = parseKind(args);
          const includeElf = args.include_elf === true;
          const executed = await this.client.revokeAndVerify({
            stateVersion,
            source,
            kind,
            signTransaction: this.signTransaction,
            rpc: this.rpc,
            submitSignedTransaction: this.submitSignedTransaction,
            waitForFinality: this.waitForFinality,
          });
          const evidence = await this.client.getEvidence(executed.verified.verification_id, {
            includeElf,
          });
          return okResult({
            verification_id: executed.verified.verification_id,
            signature: executed.verified.signature,
            finalized_slot: executed.verified.finalized_slot,
            after_snapshot_id: executed.verified.after_snapshot_id,
            replay_url: executed.verified.replay_url,
            execution_agreement: executed.prepared.execution_agreement,
            changes: executed.verified.changes,
            evidence,
          });
        }
        case "velon_create_exposure_monitor": {
          const address = requireString(args, "address");
          const webhookUrl = requireString(args, "webhook_url");
          const protocols = optionalStringArray(args, "protocols");
          const pollIntervalSeconds = optionalPositiveNumber(args, "poll_interval_s");
          const webhookSecret = optionalString(args, "webhook_secret");
          const maxTotalUsdExposure = optionalPositiveNumber(args, "max_total_usd_exposure");
          const maxSingleGrantUsd = optionalPositiveNumber(args, "max_single_grant_usd");
          const alertOn24hSpikePct = optionalPositiveNumber(args, "alert_on_24h_spike_pct");
          const monitor = await this.client.createMonitor({
            address,
            webhookUrl,
            protocols,
            pollIntervalSeconds,
            webhookSecret,
            maxTotalUsdExposure,
            maxSingleGrantUsd,
            alertOn24hSpikePct,
          });
          return okResult(monitor);
        }
        case "velon_preflight_transaction": {
          const transactionBase64 = requireString(args, "transaction_base64");
          const signer = requireString(args, "signer");
          const maxNewUsdExposure = optionalPositiveNumber(args, "max_new_usd_exposure");
          const blockUncertifiedPrograms =
            typeof args.block_uncertified_programs === "boolean"
              ? args.block_uncertified_programs
              : undefined;
          const blockAuthorityTakeover =
            typeof args.block_authority_takeover === "boolean"
              ? args.block_authority_takeover
              : undefined;
          const blockDurableNonce =
            typeof args.block_durable_nonce === "boolean"
              ? args.block_durable_nonce
              : undefined;
          const blockBunkerWeakening =
            typeof args.block_bunker_weakening === "boolean"
              ? args.block_bunker_weakening
              : undefined;
          const report = await this.client.preflightTransaction({
            transactionBase64,
            signer,
            policy: {
              maxNewUsdExposure,
              blockUncertifiedPrograms,
              blockAuthorityTakeover,
              blockDurableNonce,
              blockBunkerWeakening,
            },
          });
          return okResult(report);
        }
        case "velon_panic_revoke_wallet": {
          const wallet = requireString(args, "wallet");
          const stateVersions = optionalStringArray(args, "state_versions");
          const sources = optionalStringArray(args, "sources");
          const execute = args.execute === true;
          if (!execute) {
            const prepared = await this.client.prepareBatchRevoke({
              wallet,
              stateVersions,
              sources,
            });
            return okResult(prepared);
          }
          if (!this.signTransaction) {
            return errResult(
              "velon_panic_revoke_wallet with execute=true requires a configured headless signer (VELON_SIGNER_KEYPAIR_PATH or VELON_SIGNER_SECRET_JSON).",
            );
          }
          if (!this.rpc && !this.submitSignedTransaction) {
            return errResult(
              "velon_panic_revoke_wallet with execute=true requires SOLANA_RPC_URL or submitSignedTransaction.",
            );
          }
          const result = await this.client.panicRevokeWallet({
            wallet,
            stateVersions,
            sources,
            signTransaction: this.signTransaction,
            rpc: this.rpc,
            submitSignedTransaction: this.submitSignedTransaction,
            waitForFinality: this.waitForFinality,
          });
          return okResult(result);
        }
        default:
          return errResult(`Unknown Velon MCP tool '${name}'.`);
      }
    } catch (error) {
      if (error instanceof VelonApiError) {
        return errResult(error.message, { status: error.status, body: error.body });
      }
      const message = error instanceof Error ? error.message : String(error);
      return errResult(message);
    }
  }

  /**
   * Handle one JSON-RPC 2.0 MCP message. Returns `null` for notifications (requests without an `id`).
   */
  async handleRequest(req: JsonRpcRequest): Promise<JsonRpcResponse | null> {
    const isNotification = req.id === undefined;
    const id = req.id ?? null;

    if (req.method === "notifications/initialized" || req.method === "notifications/cancelled") {
      return null;
    }

    if (req.method === "initialize") {
      return {
        jsonrpc: "2.0",
        id,
        result: {
          protocolVersion: MCP_PROTOCOL_VERSION,
          capabilities: { tools: {} },
          serverInfo: {
            name: VELON_MCP_SERVER_NAME,
            version: VELON_MCP_SERVER_VERSION,
          },
        },
      };
    }

    if (req.method === "ping") {
      return { jsonrpc: "2.0", id, result: {} };
    }

    if (req.method === "tools/list") {
      return {
        jsonrpc: "2.0",
        id,
        result: { tools: VELON_MCP_TOOLS },
      };
    }

    if (req.method === "tools/call") {
      const params = req.params ?? {};
      const toolName = typeof params.name === "string" ? params.name : "";
      const rawArgs =
        params.arguments && typeof params.arguments === "object" && !Array.isArray(params.arguments)
          ? (params.arguments as Record<string, unknown>)
          : {};
      if (!toolName) {
        return {
          jsonrpc: "2.0",
          id,
          error: { code: -32602, message: "tools/call requires string params.name" },
        };
      }
      const result = await this.callTool(toolName, rawArgs);
      if (isNotification) return null;
      return { jsonrpc: "2.0", id, result };
    }

    if (isNotification) return null;
    return {
      jsonrpc: "2.0",
      id,
      error: { code: -32601, message: `Method not found: ${req.method}` },
    };
  }
}

/**
 * Run the MCP server over newline-delimited JSON-RPC 2.0 stdio (`stdin` -> `stdout`).
 */
export async function runStdioMcpServer(
  server: VelonMcpServer,
  input: NodeJS.ReadableStream = process.stdin,
  output: NodeJS.WritableStream = process.stdout,
): Promise<void> {
  const rl = createInterface({ input, crlfDelay: Infinity });
  for await (const rawLine of rl) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: JsonRpcRequest;
    try {
      parsed = JSON.parse(line) as JsonRpcRequest;
    } catch {
      const err: JsonRpcResponse = {
        jsonrpc: "2.0",
        id: null,
        error: { code: -32700, message: "Parse error: invalid JSON" },
      };
      output.write(`${JSON.stringify(err)}\n`);
      continue;
    }
    const reply = await server.handleRequest(parsed);
    if (reply !== null) {
      output.write(`${JSON.stringify(reply)}\n`);
    }
  }
}

async function mainFromEnv(): Promise<void> {
  const baseUrl = process.env.VELON_API_URL?.trim() || "https://api.velonsecure.xyz";
  const apiKey = process.env.VELON_API_KEY?.trim();
  if (!apiKey) {
    process.stderr.write("velon-mcp: VELON_API_KEY environment variable is required.\n");
    process.exit(1);
  }
  const client = new VelonClient({ baseUrl, apiKey });
  const signTransaction = await loadHeadlessSignerFromEnv(process.env);
  const rpcUrl = process.env.SOLANA_RPC_URL?.trim();
  const rpc = rpcUrl ? createSolanaRpc(rpcUrl) : undefined;
  const server = new VelonMcpServer({ client, signTransaction, rpc });
  await runStdioMcpServer(server);
}

if (import.meta.main) {
  mainFromEnv().catch((err) => {
    process.stderr.write(`velon-mcp fatal: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
  });
}
