import type {
  FirewallPolicy,
  SignTransactionCallback,
  SimulateTransactionResponse,
  VelonClient,
} from "./client.ts";

export class VelonFirewallBlockedError extends Error {
  readonly report: SimulateTransactionResponse;

  constructor(report: SimulateTransactionResponse) {
    super(`Velon firewall blocked transaction (${report.verdict}): ${report.plain_summary}`);
    this.name = "VelonFirewallBlockedError";
    this.report = report;
  }
}

export interface VelonFirewallOptions {
  client: VelonClient;
  signer: string;
  policy?: FirewallPolicy;
  /** When true, treats `warn` verdicts as fatal blocks alongside `block`. */
  blockOnWarn?: boolean;
  /** Optional observer called with every preflight report before signing or throwing. */
  onVerdict?: (report: SimulateTransactionResponse) => void | Promise<void>;
  abortSignal?: AbortSignal;
}

/**
 * Wrap any Solana transaction signer (browser wallet adapter, headless Ed25519 agent keypair,
 * KMS/TEE signer, or x402 client) with Velon's pre-sign standing-authority firewall.
 *
 * Refuses to invoke `signTransaction` whenever `/v1/transactions/simulate` returns `block`
 * (or `warn` when `blockOnWarn: true`).
 */
export function withVelonFirewall(
  signTransaction: SignTransactionCallback,
  options: VelonFirewallOptions,
): SignTransactionCallback {
  return async (txBytes: Uint8Array): Promise<Uint8Array> => {
    const transactionBase64 = Buffer.from(txBytes).toString("base64");
    const report = await options.client.preflightTransaction(
      {
        transactionBase64,
        signer: options.signer,
        policy: options.policy,
      },
      options.abortSignal,
    );
    if (options.onVerdict) {
      await options.onVerdict(report);
    }
    if (report.verdict === "block" || (options.blockOnWarn && report.verdict === "warn")) {
      throw new VelonFirewallBlockedError(report);
    }
    return signTransaction(txBytes);
  };
}
