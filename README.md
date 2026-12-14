# Velon

Know who can act on your Solana assets. Take back control, with proof.

When you approve an app to spend your tokens, that approval stays on chain after you
close the tab. Velon reads those permissions from native account state, explains them
in plain words, lets you revoke one, and then checks the chain again to prove it is gone.

**Site:** https://velonsecure.xyz. **Console:** https://console.velonsecure.xyz. Paste any
address or connect a wallet to see its approvals on mainnet.

## What it does

1. **Observe.** Reads finalized account state and turns each supported permission into
   one sentence: who can act, on which account, for how much.
2. **Review.** Builds the revoke transaction and simulates it against the same finalized
   state, so you see exactly what will be removed before you sign.
3. **Sign.** Your wallet signs the reviewed bytes. If a wallet changes the message,
   Velon refuses to send it.
4. **Verify.** Waits for finality, reads the account again and confirms the permission
   is gone. Only then does it say "Revoked".
5. **Receipt.** Keeps the signature, finalized slot and a verification ID. The proof
   can be replayed later without the chain.

## What works today

| Area                               | Status                                                                                               |
| ---------------------------------- | ---------------------------------------------------------------------------------------------------- |
| SPL Token delegate: observe        | Mainnet, devnet and a local validator; program-held delegates too                                    |
| SPL Token delegate: revoke + proof | Mainnet, devnet and a local validator, with real wallet signing                                      |
| Token-2022 delegates               | Revoke + proof on mainnet against verified build; partial read-only mode for transfer-fee/hook mints |
| Solana Subscriptions               | In-process discovery and read-only inspection, plus cancel proof tests                               |
| Squads V4 token spending limits    | In-process discovery and autonomous multisig read-only inspection                                    |
| Native Stake and Bunker Mode       | Zero-dep StakeStateV2 adapter with Quantum Bunker Mode posture and expiry monitoring                 |
| Swig Smart Wallet                  | Zero-dep exact-byte decoder for all 8 Swig authority types and recurring/destination permissions     |
| Headless `/v1` B2B control plane   | In-process Rust Axum API with Bearer SHA-256 keys, x402 v2 USDC pay-per-call, diff, and webhooks     |
| Pre-Sign Transaction Firewall      | `POST /v1/transactions/simulate` with V0 ALT, CPI authority diff, Bunker posture, and program checks |
| One-Slot Atomic Panic Kill-Switch  | Dual-verified `batch-prepare` / `batch-verify` revoking up to 12 delegates atomically per tx         |
| CoinGecko long-tail USD engine     | Batched Onchain pricing (50/call Pro, 30/call Demo), realizable drain math, USD-threshold policies   |
| Certified sBPF v3 + OtterSec       | Open Loader-v3 identity oracle with `lean-svm` proof registry and cached `verify.osec.io` lookups    |
| Lean 4 Spending Authority Kernel   | Formally verified sBPF v3 `.so` binary (`kernel/`) with 14 Lean 4.36.0 theorems and Agave SVM tests  |
| Agent-native stdio MCP server      | 7 JSON-RPC 2.0 tools wrapping `@velon/sdk` for Claude, Cursor, Codex, and autonomous agent runners   |

## New on Branch `wip` (Built From December 1, 2026 Onward)

Branch `main` holds the original standalone retail revoke app frozen for Colosseum. Everything below was built on branch `wip` starting December 1, 2026 to turn Velon into headless B2B authorization infrastructure for wallets, treasuries, and autonomous AI agents:

- **Headless Rust `/v1` Control Plane (`runtime/services/catalyst-indexer/src/v1.rs`, `auth.rs`, `summary.rs`):** Eliminated per-request CLI spawning by moving wallet discovery, ARM compilation, plain-language summarization, canonical diffing (`POST /v1/diff`), dual-verified revoke (`prepare`, `revalidate`, `verify`), and compact proof exports (`GET /v1/evidence/revoke/:id`) directly into `authorization-api serve`, protected by SHA-256 hashed Bearer API keys and per-tenant token-bucket rate limits.
- **Pre-Sign Transaction Firewall (`firewall.rs`, `sdk/src/firewall.ts`):** `POST /v1/transactions/simulate` decodes legacy and V0 transactions (resolving Address Lookup Tables and durable nonces), simulates execution, diffs standing authorities across SPL, Token-2022, Stake Bunker Mode, and Swig (catching CPI-hidden approvals and owner takeovers), checks invoked program attestations (local certified registry + OtterSec `verify.osec.io`), prices USD blast-radius deltas via CoinGecko, and returns `allow`, `warn`, or `block`. Wrapped by `withVelonFirewall` in `@velon/sdk`.
- **One-Slot Atomic Panic Kill-Switch (`batch_revoke.rs`):** `POST /v1/actions/revoke/batch-prepare` and `POST /v1/actions/revoke/batch-verify` pack up to 12 revocable SPL and Token-2022 delegates per transaction with explicit compute budget instructions, run local Agave 4.3.2 Mollusk SVM multi-instruction execution paired with RPC simulation agreement, skip unrevocable targets transparently, and emit finalized proof receipts.
- **Agentic Economy Rails: x402 Protocol v2 + Swig Smart Wallets (`x402.rs`, `sdk/src/x402.ts`, `sdk/src/swig.rs`):** `/v1/*` accepts either `Authorization: Bearer vl_live_...` or x402 v2 Solana USDC (`PAYMENT-REQUIRED` / `PAYMENT-SIGNATURE` / `PAYMENT-RESPONSE` on CAIP-2 `solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp`) with on-chain replay protection in `x402_receipts`. `SwigWalletAdapter` decodes Swig V2 accounts (`swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB`) across all 8 authority types and recurring/destination spending limits.
- **Storage and Caching Overhaul (`lib.rs`, `features.rs`, `rpc.rs`):** Out-of-line `program_artifacts` ELF storage (69.5x smaller Token-2022 SQLite rows while keeping `Record.id` SHA-256 hashes and offline replays 100% byte-identical), epoch-cached Solana feature sets, and in-memory `ExecutableCache` keyed by `(raw_elf_sha256, environment_hash)`.
- **CoinGecko Long-Tail Economy Exposure Engine (`market.rs`):** Replaces the 7-token browser map with batched CoinGecko Onchain pricing (`tokens/multi` up to 50 mints on Pro/Analyst or 30 on Demo, simple-price and native SOL fallbacks, scientific-notation sub-cent precision, SQLite + 30s in-memory TTL cache). Computes `nominal_usd_at_risk`, pool-liquidity-capped `realizable_drain_usd = min(nominal, total_reserve_usd * 0.5)`, structured `market_risk_flags`, and wallet-wide `economy_summary` strictly outside the deterministic `Record.id` boundary with fail-safe `market_status: "unavailable"` degradation.
- **USD-Threshold Kill-Switch Webhooks (`v1.rs`):** `POST /v1/monitors` accepts `max_total_usd_exposure`, `max_single_grant_usd`, and `alert_on_24h_spike_pct`. Even without an on-chain authority change, `monitor_worker` detects long-tail token pumps breaching policy caps and dispatches deduplicated HMAC-SHA256 signed `exposure.threshold_breached` webhooks carrying the exact `revoke_prepare_request` parameters.
- **Open Certified-sBPF v3 Oracle and OtterSec Integration (`v1.rs`, `ottersec.rs`, `catalog_manager.rs`):** `GET /v1/programs/:program_id/identity` verifies any Loader-v3 sBPF v0/v3 program on the cluster, checks local `certified_programs` (supporting `lean-svm` formal proof provenance registered via `POST /v1/programs/attestations`), falls back to a cached OtterSec `https://verify.osec.io/status/{program_id}` lookup compared against Velon's live `unpadded_elf_hash`, and alerts on `program.upgraded` and `program.authority_changed`.
- **Formally Verified Lean 4 sBPF v3 Spending Authority Kernel (`kernel/VelonSpendingKernel.lean`, `kernel/artifacts/`, `sdk/src/velon_kernel.rs`):** A 2,528-byte (274 sBPF v3 instructions) on-chain spending authority kernel with cap, slot expiry via `sol_get_clock_sysvar`, and irreversible owner kill-switch. Proven in Lean 4.36.0 (`aeyakovenko/lean-svm`) across 14 theorems with zero `sorry` and strictly standard axioms `[propext, Classical.choice, Quot.sound]`, compiled through all 3 certified compiler passes (`lower_valid`, `opt_valid`, `refinement_valid`), executed directly in Agave 4.3.2 Mollusk SVM, and attested by Velon's certified oracle.
- **Native Stake Authority and Quantum Bunker Mode (`sdk/src/stake.rs`):** Zero-dependency 200-byte `StakeStateV2` adapter classifying `intact`, `expiring_soon`, `expired`, `weak_custodian`, and `unlocked` lockup custody postures and emitting `stake.bunker_expiring` and `stake.bunker_expired` webhook alerts.
- **Headless TypeScript SDK and Stdio MCP Server (`sdk/src/client.ts`, `sdk/src/firewall.ts`, `sdk/src/x402.ts`, `sdk/src/mcp.ts`, `sdk/scripts/agent-demo.ts`):** `VelonClient` with pluggable signing callbacks, `withVelonFirewall`, `x402` automatic payment signing, and a zero-bloat stdio MCP server exposing 7 tools (`velon_inspect_wallet_exposure`, `velon_check_program_identity`, `velon_preflight_transaction`, `velon_prepare_kill_switch`, `velon_execute_kill_switch`, `velon_panic_revoke_wallet`, `velon_create_exposure_monitor`).
- **Dedicated Container Deployment (`runtime/Dockerfile`):** Standalone multi-stage Docker image serving `authorization-api serve` on `0.0.0.0:${PORT:-8080}` with persistent SQLite storage at `/var/lib/velon/journal.db`.

See [docs/COINGECKO_HACKATHON.md](docs/COINGECKO_HACKATHON.md) for architecture details and release latency benchmarks, and [docs/DEMO_SCRIPT_3MIN.md](docs/DEMO_SCRIPT_3MIN.md) for the 3-minute walkthrough script.

### Quick Start: `/v1` API and MCP Server

Start `authorization-api serve` and mint an API key:

```sh
cd runtime && cargo build --release --locked --bin authorization-api
DATABASE_URL=sqlite:///tmp/velon.db ./target/release/authorization-api api-key create \
  --tenant dev --tier pro --rpm 120
DATABASE_URL=sqlite:///tmp/velon.db RPC_URL=https://your-mainnet-rpc.example \
  COINGECKO_API_KEY=CG-your-key COINGECKO_API_TIER=pro \
  ./target/release/authorization-api serve 127.0.0.1:8080
```

Inspect a wallet with live CoinGecko USD blast radius and check program attestation:

```sh
curl -sS -X POST "http://127.0.0.1:8080/v1/wallets/<WALLET_PUBKEY>/inspect" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>" \
  -H "Content-Type: application/json" \
  -d '{}'

curl -sS "http://127.0.0.1:8080/v1/programs/TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA/identity" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>"
```

Connect Claude Desktop, Cursor, or Codex to the stdio MCP server (`sdk/src/mcp.ts`):

```json
{
  "mcpServers": {
    "velon": {
      "command": "bun",
      "args": ["run", "/absolute/path/to/velon/sdk/src/mcp.ts"],
      "env": {
        "VELON_API_URL": "https://api.velonsecure.xyz",
        "VELON_API_KEY": "vl_live_<YOUR_KEY>",
        "SOLANA_RPC_URL": "https://your-mainnet-rpc.example",
        "VELON_SIGNER_KEYPAIR_PATH": "/absolute/path/to/agent-keypair.json"
      }
    }
  }
}
```

Run the self-contained end-to-end autonomous agent demo against the compiled release binary:

```sh
cd sdk && bun run demo:agent --fixture
```

## How the pieces fit

```mermaid
flowchart LR
  chain[(Solana account state)] --> runtime
  subgraph velon[This repository]
    arm[arm<br/>permission model]
    sdk[sdk<br/>protocol adapters<br/>reviewed signing]
    runtime[runtime<br/>observe, simulate, verify]
    app[app<br/>product page and console]
  end
  sdk --> arm
  runtime --> sdk
  app --> runtime
  app --> wallet([Your wallet])
```

| Folder     | What it is                                                                                                                                      | Language         |
| ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------- | ---------------- |
| `arm/`     | The permission model. A protocol-neutral way to say "this key can do this, to that, within these limits". No RPC, no program IDs.               | Rust             |
| `sdk/`     | Adapters that turn native accounts into that model (SPL Token, Subscriptions, Squads V4) and the browser helper that signs only reviewed bytes. | Rust, TypeScript |
| `runtime/` | The service that observes finalized state, checks that the deployed program is the one it understands, simulates revokes and verifies results.  | Rust             |
| `app/`     | The product page and the console people use.                                                                                                    | TypeScript, Bun  |

Each folder has its own README with the details. This repository combines four
repositories with their history: `catalyst-demo` (app), `cataloger` (runtime),
`catalyst-sdk` (sdk) and `catalyst-crank` (arm).

## Run it

Requirements: Bun 1.3.14 or newer, Node 22, npm, Git and stable Rust.

The app builds and runs `runtime/` from this repository and refuses to start if it has
uncommitted changes, because every record names the commit that produced it.

```sh
git clone https://github.com/dakewamama/velon.git
cd velon/app
npm ci --ignore-scripts
bun run demo
```

Open http://127.0.0.1:3000. The first run builds the runtime in release mode, which
takes a few minutes. This mode shows recorded native evidence and needs no RPC key.

### Revoke on mainnet or devnet

Point the app at an RPC endpoint for the cluster. At launch it reads the SPL Token
program's finalized code and the cluster's activated features, checks the code is the
verified build, and records both in its catalog. Connect Phantom, Solflare or any Wallet
Standard wallet and the console lists every delegate on that wallet's token accounts.

```sh
cd app
RPC_URL=https://your-mainnet-rpc PUBLIC_RPC_URL=https://your-mainnet-rpc LIVE_NETWORK=mainnet bun run demo
```

`RPC_URL` stays on the server. `PUBLIC_RPC_URL` is what the browser submits the signed
transaction to, so it must not carry a secret. Use `LIVE_NETWORK=devnet` with a devnet
endpoint to try it with test funds first.

The public endpoints (`api.mainnet-beta.solana.com`, `api.devnet.solana.com`) refuse
requests from browsers. With `RPC_RELAY=1` the app relays the few methods the console
needs through its own `/rpc`, so the browser never calls the provider directly:

```sh
RPC_URL=https://api.mainnet-beta.solana.com PUBLIC_RPC_URL=http://127.0.0.1:3000/rpc \
RPC_RELAY=1 LIVE_NETWORK=mainnet MAINNET_RPC_URL=https://api.mainnet-beta.solana.com bun run demo
```

`MAINNET_RPC_URL` (or `DEVNET_RPC_URL`) adds a feed of the newest approvals on that
cluster, limited to ones a wallet can revoke. On the console's own cluster, choosing a
row observes the account and opens the same verified review as your own wallet.

The hosted deployment runs the same way with `VELON_NETWORK=mainnet` and a private
`UPSTREAM_RPC_URL` for `deploy/supervisor.py`. No local validator is started, and
`deploy/gateway.ts` allows only the console's RPC methods and limits each visitor.

### The full revoke journey on a local validator

```sh
cd app
AGAVE_BIN=/path/to/agave-4.3.2/bin bun run local
```

It starts the validator with the real mainnet SPL Token program, creates a token
account with a delegate, and prints the exact command to start the app against it.
In the console, choose "Use a test wallet" to grant a permission and revoke it without
installing anything, or connect Phantom or Solflare.

## Tests

| Folder     | Command                                            | What runs                                                       |
| ---------- | -------------------------------------------------- | --------------------------------------------------------------- |
| `app/`     | `npm test`, `npm run test:e2e`                     | 22 unit tests, 48 browser tests on desktop, tablet and phone    |
| `app/`     | `npx playwright test -c playwright.live.config.ts` | 6 tests against a real local validator, including a full revoke |
| `runtime/` | `cargo test --locked`                              | 108 tests                                                       |
| `sdk/`     | `cargo test --locked`, `bun test`                  | 89 Rust tests, 48 TypeScript tests                              |
| `arm/`     | `cargo test --locked`                              | Model and evaluation tests                                      |

The browser tests in `app/tests/browser` use a controlled RPC so failures are
repeatable. Nothing from them is shown in the product or presented as chain evidence.

## Limits

- **How a revoke is checked.** Velon builds the program's loader environment from the
  features the cluster has activated, loads the deployed token program in it, and runs
  the revoke itself against the account's finalized state. The provider's simulation,
  from the same or a later bank, must produce the same bytes. Only then is there
  anything to sign.
- **Runtime version.** The executor uses the Agave 4.3.2 crates. If a cluster activates
  a feature those crates do not know, Velon refuses to review a revoke until the runtime
  is updated. It never guesses. Each launch captures the program again; a capture is
  valid for one epoch.
- **Coverage.** Velon shows the permission systems listed above, not every way an
  account can be controlled. Anything it cannot fully read is marked unsupported
  instead of guessed.
- **Amounts** are shown in base units. Velon does not infer token symbols or decimals.
- **The hosted test bench** runs the local-validator setup on a remote sandbox. It is a
  disposable test ledger, not devnet, and is rate limited per visitor. See
  `app/README.md` for how it is wired.
