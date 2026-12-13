/**
 * Client-side x402 Protocol v2 fetch wrapper with strict per-request and per-session USD/atomic
 * budget guardrails for autonomous Solana AI agents calling Velon `/v1/*` without API keys.
 */

export interface X402PaymentRequirements {
  scheme: string;
  network: string;
  amount: string;
  asset: string;
  payTo: string;
  maxTimeoutSeconds: number;
}

export interface X402PaymentRequired {
  x402Version: number;
  error: string;
  resource: {
    url: string;
    description: string;
  };
  accepts: X402PaymentRequirements[];
}

export interface X402PaymentResponse {
  success: boolean;
  transactionHash: string;
  network: string;
  payer: string;
}

export class X402BudgetExceededError extends Error {
  readonly requestedAtomic: bigint;
  readonly limitAtomic: bigint;
  readonly scope: "request" | "session";

  constructor(scope: "request" | "session", requestedAtomic: bigint, limitAtomic: bigint) {
    super(
      `x402 ${scope} budget exceeded: requested ${requestedAtomic.toString()} atomic units > limit ${limitAtomic.toString()}`,
    );
    this.name = "X402BudgetExceededError";
    this.scope = scope;
    this.requestedAtomic = requestedAtomic;
    this.limitAtomic = limitAtomic;
  }
}

export function decodePaymentRequired(headerValue: string): X402PaymentRequired {
  return JSON.parse(Buffer.from(headerValue.trim(), "base64").toString("utf8")) as X402PaymentRequired;
}

export function encodePaymentSignature(
  requirement: X402PaymentRequirements,
  signedTransactionBase64: string,
): string {
  const payload = {
    x402Version: 2,
    payload: {
      scheme: requirement.scheme,
      network: requirement.network,
      transaction: signedTransactionBase64,
    },
  };
  return Buffer.from(JSON.stringify(payload), "utf8").toString("base64");
}

export function decodePaymentResponse(headerValue: string): X402PaymentResponse {
  return JSON.parse(Buffer.from(headerValue.trim(), "base64").toString("utf8")) as X402PaymentResponse;
}

export interface CreateX402FetchOptions {
  /** Base fetch implementation (defaults to `globalThis.fetch`). */
  fetch?: typeof globalThis.fetch;
  /** Maximum atomic SPL token units allowed on a single 402 request (e.g. 10_000n = $0.01 USDC). */
  maxAtomicPerRequest: bigint;
  /** Optional cumulative atomic SPL token cap across the session. */
  maxAtomicPerSession?: bigint;
  /** Optional allowlist of accepted asset mints (e.g. mainnet USDC). */
  allowedAssets?: string[];
  /** Callback that constructs and signs the exact Solana TransferChecked transaction returning base64 wire bytes. */
  signExactSolanaPayment: (
    requirement: X402PaymentRequirements,
    challenge: X402PaymentRequired,
  ) => Promise<string>;
  /** Optional observer called whenever an x402 payment settles. */
  onSettled?: (receipt: X402PaymentResponse, amountAtomic: bigint) => void;
}

export function createX402Fetch(options: CreateX402FetchOptions): typeof globalThis.fetch {
  const baseFetch = options.fetch ?? globalThis.fetch;
  let sessionSpentAtomic = 0n;

  const wrapped = async (
    input: Parameters<typeof globalThis.fetch>[0],
    init?: Parameters<typeof globalThis.fetch>[1],
  ): Promise<Response> => {
    const firstResp = await baseFetch(input, init);
    if (firstResp.status !== 402) {
      return firstResp;
    }
    const rawChallenge = firstResp.headers.get("payment-required");
    if (!rawChallenge) {
      return firstResp;
    }
    const challenge = decodePaymentRequired(rawChallenge);
    const reqOption = challenge.accepts.find(
      (a) =>
        a.scheme === "exact" &&
        a.network.startsWith("solana:") &&
        (!options.allowedAssets || options.allowedAssets.includes(a.asset)),
    );
    if (!reqOption) {
      throw new Error("No acceptable Solana exact x402 payment option offered by server.");
    }
    const amountAtomic = BigInt(reqOption.amount);
    if (amountAtomic > options.maxAtomicPerRequest) {
      throw new X402BudgetExceededError("request", amountAtomic, options.maxAtomicPerRequest);
    }
    if (
      options.maxAtomicPerSession !== undefined &&
      sessionSpentAtomic + amountAtomic > options.maxAtomicPerSession
    ) {
      throw new X402BudgetExceededError(
        "session",
        sessionSpentAtomic + amountAtomic,
        options.maxAtomicPerSession,
      );
    }

    const signedTxBase64 = await options.signExactSolanaPayment(reqOption, challenge);
    const paymentSigHeader = encodePaymentSignature(reqOption, signedTxBase64);

    const retryHeaders = new Headers(init?.headers);
    retryHeaders.set("PAYMENT-SIGNATURE", paymentSigHeader);
    const paidResp = await baseFetch(input, { ...init, headers: retryHeaders });
    if (paidResp.ok) {
      sessionSpentAtomic += amountAtomic;
      const rawReceipt = paidResp.headers.get("payment-response");
      if (rawReceipt && options.onSettled) {
        options.onSettled(decodePaymentResponse(rawReceipt), amountAtomic);
      }
    }
    return paidResp;
  };

  return wrapped as typeof globalThis.fetch;
}
