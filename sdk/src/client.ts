import type {
  GetBlockHeightApi,
  GetGenesisHashApi,
  IsBlockhashValidApi,
  Rpc,
  SendTransactionApi,
} from "@solana/rpc";
import type { Blockhash } from "@solana/rpc-types";
import { signAndSubmitReviewedTransaction } from "./submit";
import { signReviewedTransaction } from "./wallet";

export type SignTransactionCallback = (
  transactionBytes: Uint8Array,
) => Promise<Uint8Array>;

export type RevokeRpc = Rpc<
  GetGenesisHashApi &
    GetBlockHeightApi &
    IsBlockhashValidApi &
    SendTransactionApi
>;

export interface VelonClientOptions {
  baseUrl: string;
  /** Tenant Bearer API key (`vl_live_...`). Optional when authenticating via `createX402Fetch`. */
  apiKey?: string;
  fetch?: typeof globalThis.fetch;
}

export interface RateLimitInfo {
  limit?: number;
  remaining?: number;
  retryAfter?: number;
}

export class VelonApiError extends Error {
  readonly status: number;
  readonly body: unknown;
  readonly rateLimit: RateLimitInfo;

  constructor(
    message: string,
    status: number,
    body: unknown,
    rateLimit: RateLimitInfo = {},
  ) {
    super(message);
    this.name = "VelonApiError";
    this.status = status;
    this.body = body;
    this.rateLimit = rateLimit;
  }
}

export interface StatusLabel {
  label: string;
  reason?: string;
}

export interface ExecutableIdentity {
  raw_elf_hash: string;
  sbpf_version: number;
  relocations: Record<string, number>;
  loader_revision: string;
  environment_hash: string;
  loaded_text_hash: string;
  loaded_ro_hash: string;
  effective_executable_hash: string;
}

export interface RuntimeEvidence {
  revision: string;
  environment_hash: string;
  evidence_reference: string;
}

export type MarketStatus = "live" | "cached" | "partial" | "unavailable";

export interface AuthorityMarketExposure {
  mint: string;
  symbol?: string;
  name?: string;
  price_usd?: number;
  token_balance_ui?: number;
  delegated_allowance_ui?: number;
  nominal_usd_at_risk?: number;
  realizable_drain_usd?: number;
  total_reserve_usd?: number;
  volume_24h_usd?: number;
  price_change_24h_pct?: number;
  fdv_usd?: number;
  market_cap_usd?: number;
  coingecko_coin_id?: string;
  launchpad_graduated?: boolean;
  gt_score?: number;
  market_risk_flags: string[];
}

export interface HighestRiskAuthority {
  authorization_id: string;
  source: string;
  protocol: string;
  mint: string;
  symbol?: string;
  nominal_usd_at_risk: number;
  realizable_drain_usd?: number;
  revocable: boolean;
  state_version?: string;
}

export interface EconomySummary {
  total_nominal_usd_at_risk: number;
  total_realizable_drain_usd: number;
  priced_authorities_count: number;
  unpriced_authorities_count: number;
  highest_risk_authority?: HighestRiskAuthority;
  by_protocol_usd: Record<string, number>;
  market_as_of_unix?: number;
}

export interface InspectedAuthorization {
  authorization: Record<string, unknown>;
  state_version: string;
  scope_id: string;
  plain_summary: string;
  allowance_label: string;
  status_label: StatusLabel;
  exposure?: string;
  revocable: boolean;
  program_identity?: ExecutableIdentity;
  market?: AuthorityMarketExposure;
}

export interface UnverifiedAuthority {
  source: string;
  protocol: string;
  reason: string;
  delegate?: string;
  mint?: string;
  delegated_amount?: string;
  decimals?: number;
}

export interface InspectionCoverage {
  complete: boolean;
  protocols_checked: string[];
  scopes_observed: number;
  targets_discovered: number;
  targets_verified: number;
  targets_unverified: number;
  unread_accounts: number;
}

export type StakeBunkerPosture =
  | "intact"
  | "expiring_soon"
  | "expired"
  | "weak_custodian"
  | "unlocked";

export interface StakeBunkerView {
  stake_account: string;
  posture: StakeBunkerPosture;
  staker: string;
  withdrawer: string;
  custodian: string;
  delegated_lamports: number;
  lockup_in_force: boolean;
  lockup_unix_timestamp: number;
  lockup_epoch: number;
  seconds_remaining?: number;
  epochs_remaining?: number;
  custodian_is_eoa: boolean;
  reasons: string[];
}

export interface WalletInspection {
  state_version?: string;
  scope_id?: string;
  state_versions: string[];
  cluster: string;
  slot: number;
  unix_timestamp: number;
  coverage: InspectionCoverage;
  runtime_warnings: string[];
  authorizations: InspectedAuthorization[];
  unverified: UnverifiedAuthority[];
  stake_postures?: StakeBunkerView[];
  market_status?: MarketStatus;
  economy_summary?: EconomySummary;
}

export interface DiffSummaryEntry {
  kind: "added" | "changed" | "removed" | string;
  authorization_id: string;
  plain_summary: string;
  allowance_label: string;
}

export interface DiffResponse {
  scope_id: string;
  before_slot: number;
  after_slot: number;
  changes: Record<string, unknown>[];
  summaries: DiffSummaryEntry[];
}

export interface TransactionLifetime {
  blockhash: string;
  last_valid_block_height: number;
}

export type RevokeActionKind = "revoke" | "cancel";

export interface PrepareRevokeRequest {
  stateVersion: string;
  source: string;
  kind?: RevokeActionKind;
}

export interface PrepareRevokeResponse {
  simulation_id: string;
  state_version: string;
  cluster: string;
  min_context_slot: number;
  signing_transaction_base64: string;
  lifetime: TransactionLifetime;
  changes: Record<string, unknown>[];
  execution_agreement: boolean;
}

export interface RevalidateRevokeRequest {
  stateVersion: string;
  source: string;
  reviewedTransaction: string;
  kind?: RevokeActionKind;
}

export interface RevalidateRevokeResponse {
  state_version: string;
  observation_id: string;
  slot: number;
}

export interface VerifyRevokeRequest {
  stateVersion: string;
  source: string;
  signedTransaction: string;
  kind?: RevokeActionKind;
}

export interface VerifyRevokeResponse {
  verification_id: string;
  signature: string;
  finalized_slot: number;
  after_snapshot_id: string;
  changes: Record<string, unknown>[];
  replay_url: string;
}

export interface RevokeAndVerifyParams {
  stateVersion: string;
  source: string;
  kind?: RevokeActionKind;
  signTransaction: SignTransactionCallback;
  /** Optional Solana RPC client to submit via `signAndSubmitReviewedTransaction`; omit to use custom `submitSignedTransaction`. */
  rpc?: RevokeRpc;
  /** Optional custom submitter when caller manages submission outside `@solana/rpc`. */
  submitSignedTransaction?: (
    signedTransactionBase64: string,
    signedBytes: Uint8Array,
  ) => Promise<void>;
  /** Optional hook called between submission and `/verify` (e.g., wait for finality). */
  waitForFinality?: (signature: string) => Promise<void>;
  abortSignal?: AbortSignal;
}

export interface RevokeAndVerifyResult {
  prepared: PrepareRevokeResponse;
  revalidated: RevalidateRevokeResponse;
  signedTransactionBase64: string;
  verified: VerifyRevokeResponse;
}

export interface CompactRevokeEvidence {
  verification_id: string;
  kind: RevokeActionKind;
  state_version: string;
  observation_id: string;
  signature: string;
  finalized_slot: number;
  cluster: string;
  program_versions: Record<string, unknown>[];
  changes: Record<string, unknown>[];
  bundle_sha256: string;
  replay_verified: boolean;
  raw_elfs_base64?: Record<string, string>;
  observation?: Record<string, unknown>;
}

export interface ProofProvenance {
  label: string;
  verifier_kind: string;
  source_repo: string;
  source_commit: string;
  toolchain: string;
  proof_theorem: string | null;
  proof_axioms: string[];
  equiv_commit: string | null;
  artifact_url: string | null;
  registered_by_tenant: string;
  created_at: number;
}

export interface OtterSecStatus {
  is_verified: boolean;
  message?: string;
  on_chain_hash?: string;
  executable_hash?: string;
  repo_url?: string;
  commit?: string;
  last_verified_at?: string;
  lib_name?: string;
  is_frozen?: boolean;
  is_closed?: boolean;
  status_url: string;
  matches_observed_elf: boolean;
}

export interface ProgramAttestation {
  status: "certified" | "verified" | "mismatch" | "uncatalogued";
  matched_registry_id: string | null;
  proof_provenance: ProofProvenance | null;
}

export interface ProgramIdentityResponse {
  cluster: string;
  program_id: string;
  programdata_address: string;
  deployment_slot: number;
  observed_slot: number;
  upgrade_authority: string | null;
  immutable: boolean;
  unpadded_elf_hash: string;
  catalogued: boolean;
  identity: ExecutableIdentity;
  runtime: RuntimeEvidence;
  runtime_warnings: string[];
  attestation: ProgramAttestation;
  ottersec?: OtterSecStatus;
}

export interface RegisterAttestationRequest {
  cluster?: string;
  programId: string;
  label: string;
  verifierKind: string;
  expectedUnpaddedElfHash: string;
  expectedLoadedTextHash: string;
  expectedLoadedRoHash: string;
  expectedSbpfVersion: 0 | 3;
  sourceRepo: string;
  sourceCommit: string;
  toolchain: string;
  proofTheorem?: string;
  proofAxioms?: string[];
  equivCommit?: string;
  artifactUrl?: string;
}

export interface RegisteredAttestationView {
  id: string;
  cluster: string;
  program_id: string;
  label: string;
  verifier_kind: string;
  expected_unpadded_elf_hash: string;
  expected_loaded_text_hash: string;
  expected_loaded_ro_hash: string;
  expected_sbpf_version: number;
  source_repo: string;
  source_commit: string;
  toolchain: string;
  proof_theorem: string | null;
  proof_axioms: string[];
  equiv_commit: string | null;
  artifact_url: string | null;
  registered_by_tenant: string;
  created_at: number;
}

export interface CreateMonitorRequest {
  address: string;
  cluster?: string;
  protocols?: string[];
  webhookUrl: string;
  webhookSecret?: string;
  pollIntervalSeconds?: number;
  maxTotalUsdExposure?: number;
  maxSingleGrantUsd?: number;
  alertOn24hSpikePct?: number;
}

export interface MonitorView {
  id: string;
  tenant_id: string;
  cluster: string;
  address: string;
  protocols: string[];
  webhook_url: string;
  webhook_secret?: string;
  poll_interval_s: number;
  max_total_usd_exposure?: number;
  max_single_grant_usd?: number;
  alert_on_24h_spike_pct?: number;
  last_snapshot_id: string | null;
  last_slot: number | null;
  active: boolean;
}

export interface MonitorAlertView {
  id: string;
  monitor_id: string;
  kind: string;
  before_snapshot_id: string | null;
  after_snapshot_id: string | null;
  payload: Record<string, unknown>;
  created_at: number;
  delivered_at: number | null;
  attempts: number;
}

export type FirewallVerdict = "allow" | "warn" | "block";

export interface FirewallPolicy {
  maxNewUsdExposure?: number;
  blockUncertifiedPrograms?: boolean;
  blockAuthorityTakeover?: boolean;
  blockDurableNonce?: boolean;
  blockBunkerWeakening?: boolean;
}

export interface SimulateTransactionRequest {
  transactionBase64: string;
  signer: string;
  policy?: FirewallPolicy;
}

export interface FirewallFinding {
  severity: "info" | "warning" | "critical" | string;
  code: string;
  message: string;
  account?: string;
  program_id?: string;
}

export interface FirewallAuthorityChange {
  kind: "added" | "changed" | "removed" | string;
  authorization_id: string;
  protocol: string;
  plain_summary: string;
  allowance_label: string;
  change: Record<string, unknown>;
  mint?: string;
  symbol?: string;
  delta_nominal_usd_at_risk?: number;
  delta_realizable_drain_usd?: number;
  market_risk_flags?: string[];
}

export interface ProgramVerificationSummary {
  program_id: string;
  is_native: boolean;
  invoked: boolean;
  delegated_authority_owner: boolean;
  deployment_slot?: number;
  upgrade_authority?: string;
  immutable?: boolean;
  unpadded_elf_hash?: string;
  sbpf_version?: number;
  attestation?: ProgramAttestation;
  ottersec?: OtterSecStatus;
}

export interface BunkerPostureTransition {
  stake_account: string;
  before_posture: string;
  after_posture: string;
  weakened: boolean;
  reasons: string[];
}

export interface DeltaUsdExposure {
  total_added_nominal_usd: number;
  total_added_realizable_drain_usd: number;
  priced_changes_count: number;
  unpriced_changes_count: number;
}

export interface SimulateTransactionResponse {
  simulation_id: string;
  cluster: string;
  slot: number;
  signer: string;
  message_version: "legacy" | "v0" | string;
  verdict: FirewallVerdict;
  simulation_succeeded: boolean;
  simulation_error?: unknown;
  findings: FirewallFinding[];
  authority_changes: FirewallAuthorityChange[];
  bunker_posture_changes: BunkerPostureTransition[];
  program_verifications: ProgramVerificationSummary[];
  market_status: MarketStatus;
  delta_usd_exposure: DeltaUsdExposure;
  runtime_warnings: string[];
  plain_summary: string;
}

export interface BatchRevokePrepareRequest {
  wallet: string;
  stateVersions?: string[];
  sources?: string[];
  maxInstructionsPerTx?: number;
}

export interface PreparedBatchTransaction {
  chunk_index: number;
  signing_transaction_base64: string;
  lifetime: TransactionLifetime;
  sources: string[];
  instruction_count: number;
  execution_agreement: boolean;
  changes: Record<string, unknown>[];
}

export interface SkippedRevokeTarget {
  source: string;
  protocol: string;
  reason: string;
}

export interface BatchRevokePrepareResponse {
  batch_simulation_id: string;
  wallet: string;
  cluster: string;
  min_context_slot: number;
  state_versions: string[];
  transactions: PreparedBatchTransaction[];
  total_revoked_count: number;
  skipped_unrevocable: SkippedRevokeTarget[];
  eliminated_nominal_usd: number;
  eliminated_realizable_drain_usd: number;
  market_status: MarketStatus;
}

export interface BatchRevokeVerifyRequest {
  wallet: string;
  signedTransaction: string;
  sources: string[];
  stateVersions?: string[];
}

export interface BatchRevokeVerifyResponse {
  verification_id: string;
  signature: string;
  finalized_slot: number;
  wallet: string;
  verified_sources: string[];
  removed_count: number;
  all_delegates_cleared: boolean;
}

export interface PanicRevokeWalletParams {
  wallet: string;
  stateVersions?: string[];
  sources?: string[];
  maxInstructionsPerTx?: number;
  signTransaction: SignTransactionCallback;
  rpc?: RevokeRpc;
  submitSignedTransaction?: (
    signedTransactionBase64: string,
    signedBytes: Uint8Array,
  ) => Promise<void>;
  waitForFinality?: (signature: string) => Promise<void>;
  abortSignal?: AbortSignal;
}

export interface PanicRevokeWalletResult {
  prepared: BatchRevokePrepareResponse;
  verified: BatchRevokeVerifyResponse[];
}

function decodeBase64(b64: string): Uint8Array {
  return new Uint8Array(Buffer.from(b64, "base64"));
}

function encodeBase64(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString("base64");
}

function parseRateLimit(headers: Headers): RateLimitInfo {
  const num = (key: string) => {
    const raw = headers.get(key);
    if (!raw) return undefined;
    const parsed = Number(raw);
    return Number.isFinite(parsed) ? parsed : undefined;
  };
  return {
    limit: num("x-ratelimit-limit"),
    remaining: num("x-ratelimit-remaining"),
    retryAfter: num("retry-after"),
  };
}

/**
 * Headless TypeScript B2B client for Velon's `/v1` Authorization Intelligence,
 * Drift-Diff, Continuous Monitor, and Dual-Verified Kill-Switch API.
 */
export class VelonClient {
  private readonly baseUrl: string;
  private readonly apiKey?: string;
  private readonly fetchImpl: typeof globalThis.fetch;

  constructor(options: VelonClientOptions) {
    if (!options.baseUrl) throw new Error("VelonClient requires baseUrl");
    this.baseUrl = options.baseUrl.replace(/\/+$/, "");
    this.apiKey = options.apiKey;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  private async request<T>(
    method: string,
    path: string,
    body?: unknown,
    signal?: AbortSignal,
  ): Promise<T> {
    const headers: Record<string, string> = {};
    if (this.apiKey) {
      headers.Authorization = `Bearer ${this.apiKey}`;
    }
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
    }
    const response = await this.fetchImpl(`${this.baseUrl}${path}`, {
      method,
      headers,
      body: body !== undefined ? JSON.stringify(body) : undefined,
      signal,
    });
    const rateLimit = parseRateLimit(response.headers);
    if (response.status === 204) {
      return undefined as T;
    }
    const text = await response.text();
    let parsed: unknown = text;
    try {
      parsed = text ? JSON.parse(text) : undefined;
    } catch {
      /* leave raw text */
    }
    if (!response.ok) {
      const message =
        parsed && typeof parsed === "object" && "error" in parsed
          ? String((parsed as { error: unknown }).error)
          : `Velon API request failed (${response.status})`;
      throw new VelonApiError(message, response.status, parsed, rateLimit);
    }
    return parsed as T;
  }

  async inspectWallet(
    address: string,
    options?: { protocols?: string[]; signal?: AbortSignal },
  ): Promise<WalletInspection> {
    return this.request<WalletInspection>(
      "POST",
      `/v1/wallets/${encodeURIComponent(address)}/inspect`,
      options?.protocols ? { protocols: options.protocols } : {},
      options?.signal,
    );
  }

  async diff(
    beforeSnapshotId: string,
    afterSnapshotId: string,
    options?: { allowScopeChange?: boolean; signal?: AbortSignal },
  ): Promise<DiffResponse> {
    return this.request<DiffResponse>(
      "POST",
      "/v1/diff",
      {
        before_snapshot_id: beforeSnapshotId,
        after_snapshot_id: afterSnapshotId,
        ...(options?.allowScopeChange ? { allow_scope_change: true } : {}),
      },
      options?.signal,
    );
  }

  async prepareRevoke(
    params: PrepareRevokeRequest,
    signal?: AbortSignal,
  ): Promise<PrepareRevokeResponse> {
    return this.request<PrepareRevokeResponse>(
      "POST",
      "/v1/actions/revoke/prepare",
      {
        state_version: params.stateVersion,
        source: params.source,
        kind: params.kind ?? "revoke",
      },
      signal,
    );
  }

  async revalidateRevoke(
    params: RevalidateRevokeRequest,
    signal?: AbortSignal,
  ): Promise<RevalidateRevokeResponse> {
    return this.request<RevalidateRevokeResponse>(
      "POST",
      "/v1/actions/revoke/revalidate",
      {
        state_version: params.stateVersion,
        source: params.source,
        reviewed_transaction: params.reviewedTransaction,
        kind: params.kind ?? "revoke",
      },
      signal,
    );
  }

  async verifyRevoke(
    params: VerifyRevokeRequest,
    signal?: AbortSignal,
  ): Promise<VerifyRevokeResponse> {
    return this.request<VerifyRevokeResponse>(
      "POST",
      "/v1/actions/revoke/verify",
      {
        state_version: params.stateVersion,
        source: params.source,
        signed_transaction: params.signedTransaction,
        kind: params.kind ?? "revoke",
      },
      signal,
    );
  }

  /**
   * Dual-verified kill-switch execution flow for browser wallets, AI agent runners, and KMS signers:
   * 1. `prepareRevoke` (dual execution agreement: local Mollusk + RPC simulation)
   * 2. `revalidateRevoke` (fresh finalized state check before signing)
   * 3. `signReviewedTransaction` or `signAndSubmitReviewedTransaction` (asserts signer did not mutate message)
   * 4. `verifyRevoke` (finalized receipt + post-revoke observation diff + journal proof)
   */
  async revokeAndVerify(
    params: RevokeAndVerifyParams,
  ): Promise<RevokeAndVerifyResult> {
    const kind = params.kind ?? "revoke";
    const prepared = await this.prepareRevoke(
      { stateVersion: params.stateVersion, source: params.source, kind },
      params.abortSignal,
    );
    if (!prepared.execution_agreement) {
      throw new Error("Velon simulation did not establish execution agreement");
    }
    const revalidated = await this.revalidateRevoke(
      {
        stateVersion: prepared.state_version,
        source: params.source,
        reviewedTransaction: prepared.signing_transaction_base64,
        kind,
      },
      params.abortSignal,
    );

    const reviewedBytes = decodeBase64(prepared.signing_transaction_base64);
    let signedTransactionBase64: string;
    let signature = "";

    if (params.rpc) {
      const submission = await signAndSubmitReviewedTransaction(
        params.rpc,
        reviewedBytes,
        params.signTransaction,
        {
          genesisHash: prepared.cluster,
          minContextSlot: BigInt(prepared.min_context_slot),
          lifetime: {
            blockhash: prepared.lifetime.blockhash as Blockhash,
            lastValidBlockHeight: BigInt(prepared.lifetime.last_valid_block_height),
          },
          abortSignal: params.abortSignal,
        },
      );
      if (submission.status !== "submitted") {
        throw submission.error ?? new Error("Signed revoke submission failed");
      }
      signedTransactionBase64 = submission.signedTransaction;
      signature = submission.signature;
    } else {
      const signedBytes = await signReviewedTransaction(
        reviewedBytes,
        params.signTransaction,
      );
      signedTransactionBase64 = encodeBase64(signedBytes);
      if (params.submitSignedTransaction) {
        await params.submitSignedTransaction(signedTransactionBase64, signedBytes);
      }
    }

    if (params.waitForFinality) {
      await params.waitForFinality(signature);
    }

    const verified = await this.verifyRevoke(
      {
        stateVersion: prepared.state_version,
        source: params.source,
        signedTransaction: signedTransactionBase64,
        kind,
      },
      params.abortSignal,
    );

    return { prepared, revalidated, signedTransactionBase64, verified };
  }

  async getEvidence(
    verificationId: string,
    options?: { includeElf?: boolean; signal?: AbortSignal },
  ): Promise<CompactRevokeEvidence> {
    const query = options?.includeElf ? "?include_elf=true" : "";
    return this.request<CompactRevokeEvidence>(
      "GET",
      `/v1/evidence/revoke/${encodeURIComponent(verificationId)}${query}`,
      undefined,
      options?.signal,
    );
  }

  async getProgramIdentity(
    programId: string,
    signal?: AbortSignal,
  ): Promise<ProgramIdentityResponse> {
    return this.request<ProgramIdentityResponse>(
      "GET",
      `/v1/programs/${encodeURIComponent(programId)}/identity`,
      undefined,
      signal,
    );
  }

  async registerProgramAttestation(
    params: RegisterAttestationRequest,
    signal?: AbortSignal,
  ): Promise<RegisteredAttestationView> {
    return this.request<RegisteredAttestationView>(
      "POST",
      "/v1/programs/attestations",
      {
        ...(params.cluster ? { cluster: params.cluster } : {}),
        program_id: params.programId,
        label: params.label,
        verifier_kind: params.verifierKind,
        expected_unpadded_elf_hash: params.expectedUnpaddedElfHash,
        expected_loaded_text_hash: params.expectedLoadedTextHash,
        expected_loaded_ro_hash: params.expectedLoadedRoHash,
        expected_sbpf_version: params.expectedSbpfVersion,
        source_repo: params.sourceRepo,
        source_commit: params.sourceCommit,
        toolchain: params.toolchain,
        ...(params.proofTheorem ? { proof_theorem: params.proofTheorem } : {}),
        ...(params.proofAxioms ? { proof_axioms: params.proofAxioms } : {}),
        ...(params.equivCommit ? { equiv_commit: params.equivCommit } : {}),
        ...(params.artifactUrl ? { artifact_url: params.artifactUrl } : {}),
      },
      signal,
    );
  }

  async createMonitor(
    params: CreateMonitorRequest,
    signal?: AbortSignal,
  ): Promise<MonitorView> {
    return this.request<MonitorView>(
      "POST",
      "/v1/monitors",
      {
        address: params.address,
        ...(params.cluster ? { cluster: params.cluster } : {}),
        ...(params.protocols ? { protocols: params.protocols } : {}),
        webhook_url: params.webhookUrl,
        ...(params.webhookSecret ? { webhook_secret: params.webhookSecret } : {}),
        ...(params.pollIntervalSeconds !== undefined
          ? { poll_interval_s: params.pollIntervalSeconds }
          : {}),
        ...(params.maxTotalUsdExposure !== undefined
          ? { max_total_usd_exposure: params.maxTotalUsdExposure }
          : {}),
        ...(params.maxSingleGrantUsd !== undefined
          ? { max_single_grant_usd: params.maxSingleGrantUsd }
          : {}),
        ...(params.alertOn24hSpikePct !== undefined
          ? { alert_on_24h_spike_pct: params.alertOn24hSpikePct }
          : {}),
      },
      signal,
    );
  }

  async listMonitors(signal?: AbortSignal): Promise<MonitorView[]> {
    return this.request<MonitorView[]>("GET", "/v1/monitors", undefined, signal);
  }

  async deleteMonitor(id: string, signal?: AbortSignal): Promise<void> {
    await this.request<void>(
      "DELETE",
      `/v1/monitors/${encodeURIComponent(id)}`,
      undefined,
      signal,
    );
  }

  async listMonitorAlerts(
    id: string,
    signal?: AbortSignal,
  ): Promise<MonitorAlertView[]> {
    return this.request<MonitorAlertView[]>(
      "GET",
      `/v1/monitors/${encodeURIComponent(id)}/alerts`,
      undefined,
      signal,
    );
  }

  async preflightTransaction(
    params: SimulateTransactionRequest,
    signal?: AbortSignal,
  ): Promise<SimulateTransactionResponse> {
    const p = params.policy;
    const policy = p
      ? {
          ...(p.maxNewUsdExposure !== undefined
            ? { max_new_usd_exposure: p.maxNewUsdExposure }
            : {}),
          ...(p.blockUncertifiedPrograms !== undefined
            ? { block_uncertified_programs: p.blockUncertifiedPrograms }
            : {}),
          ...(p.blockAuthorityTakeover !== undefined
            ? { block_authority_takeover: p.blockAuthorityTakeover }
            : {}),
          ...(p.blockDurableNonce !== undefined
            ? { block_durable_nonce: p.blockDurableNonce }
            : {}),
          ...(p.blockBunkerWeakening !== undefined
            ? { block_bunker_weakening: p.blockBunkerWeakening }
            : {}),
        }
      : undefined;
    return this.request<SimulateTransactionResponse>(
      "POST",
      "/v1/transactions/simulate",
      {
        transaction_base64: params.transactionBase64,
        signer: params.signer,
        ...(policy ? { policy } : {}),
      },
      signal,
    );
  }

  async prepareBatchRevoke(
    params: BatchRevokePrepareRequest,
    signal?: AbortSignal,
  ): Promise<BatchRevokePrepareResponse> {
    return this.request<BatchRevokePrepareResponse>(
      "POST",
      "/v1/actions/revoke/batch-prepare",
      {
        wallet: params.wallet,
        ...(params.stateVersions ? { state_versions: params.stateVersions } : {}),
        ...(params.sources ? { sources: params.sources } : {}),
        ...(params.maxInstructionsPerTx !== undefined
          ? { max_instructions_per_tx: params.maxInstructionsPerTx }
          : {}),
      },
      signal,
    );
  }

  async verifyBatchRevoke(
    params: BatchRevokeVerifyRequest,
    signal?: AbortSignal,
  ): Promise<BatchRevokeVerifyResponse> {
    return this.request<BatchRevokeVerifyResponse>(
      "POST",
      "/v1/actions/revoke/batch-verify",
      {
        wallet: params.wallet,
        signed_transaction: params.signedTransaction,
        sources: params.sources,
        ...(params.stateVersions ? { state_versions: params.stateVersions } : {}),
      },
      signal,
    );
  }

  async panicRevokeWallet(
    params: PanicRevokeWalletParams,
  ): Promise<PanicRevokeWalletResult> {
    const prepared = await this.prepareBatchRevoke(
      {
        wallet: params.wallet,
        stateVersions: params.stateVersions,
        sources: params.sources,
        maxInstructionsPerTx: params.maxInstructionsPerTx,
      },
      params.abortSignal,
    );
    const verified: BatchRevokeVerifyResponse[] = [];
    for (const chunk of prepared.transactions) {
      if (!chunk.execution_agreement) {
        throw new Error("Velon batch simulation did not establish execution agreement");
      }
      const reviewBytes = decodeBase64(chunk.signing_transaction_base64);
      let signedTransactionBase64: string;
      let signature = "";

      if (params.rpc && !params.submitSignedTransaction) {
        const submission = await signAndSubmitReviewedTransaction(
          params.rpc,
          reviewBytes,
          params.signTransaction,
          {
            genesisHash: prepared.cluster,
            minContextSlot: BigInt(prepared.min_context_slot),
            lifetime: {
              blockhash: chunk.lifetime.blockhash as Blockhash,
              lastValidBlockHeight: BigInt(chunk.lifetime.last_valid_block_height),
            },
            abortSignal: params.abortSignal,
          },
        );
        if (submission.status !== "submitted") {
          throw submission.error ?? new Error("Signed batch revoke submission failed");
        }
        signedTransactionBase64 = submission.signedTransaction;
        signature = submission.signature;
      } else if (params.submitSignedTransaction) {
        const signedBytes = await signReviewedTransaction(
          reviewBytes,
          params.signTransaction,
        );
        signedTransactionBase64 = encodeBase64(signedBytes);
        await params.submitSignedTransaction(signedTransactionBase64, signedBytes);
      } else {
        throw new Error(
          "panicRevokeWallet requires either `rpc` or `submitSignedTransaction`.",
        );
      }

      if (params.waitForFinality) {
        await params.waitForFinality(signature);
      }

      const receipt = await this.verifyBatchRevoke(
        {
          wallet: params.wallet,
          signedTransaction: signedTransactionBase64,
          sources: chunk.sources,
          stateVersions: prepared.state_versions,
        },
        params.abortSignal,
      );
      verified.push(receipt);
    }
    return { prepared, verified };
  }
}
