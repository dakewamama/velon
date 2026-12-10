export { decodeEvent } from "./src/decoder"
export type { CatalystEvent, SubscriptionCreatedEvent, SubscriptionCancelledEvent, SubscriptionTransferEvent, FixedTransferEvent, RecurringTransferEvent, SubscriptionResumedEvent } from "./src/types"
export { SUBSCRIPTION_PROGRAM_ID, EVENT_IX_TAG, EventDiscriminators } from "./src/constants"
export { signReviewedTransaction } from "./src/wallet"
export { signAndSubmitReviewedTransaction } from "./src/submit"
export {
  VelonClient,
  VelonApiError,
  type VelonClientOptions,
  type SignTransactionCallback,
  type RevokeRpc,
  type RateLimitInfo,
  type StatusLabel,
  type ExecutableIdentity,
  type RuntimeEvidence,
  type InspectedAuthorization,
  type UnverifiedAuthority,
  type InspectionCoverage,
  type WalletInspection,
  type DiffSummaryEntry,
  type DiffResponse,
  type TransactionLifetime,
  type RevokeActionKind,
  type PrepareRevokeRequest,
  type PrepareRevokeResponse,
  type RevalidateRevokeRequest,
  type RevalidateRevokeResponse,
  type VerifyRevokeRequest,
  type VerifyRevokeResponse,
  type RevokeAndVerifyParams,
  type RevokeAndVerifyResult,
  type CompactRevokeEvidence,
  type ProgramIdentityResponse,
  type CreateMonitorRequest,
  type MonitorView,
  type MonitorAlertView,
} from "./src/client"
