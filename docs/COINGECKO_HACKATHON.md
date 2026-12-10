# Velon Economy-Scale Authorization Intelligence (CoinGecko Long Tail Hackathon)

## Problem Statement

Solana wallets, treasuries, and autonomous AI agents accumulate standing permissions across SPL Token delegates, Token-2022 delegates and permanent delegates, Solana Subscriptions, Squads V4 spending limits, and native Stake Accounts.

Existing Solana approval tools leave operators blind to real economic risk across the long tail of Solana tokens:

1. Hardcoded token lists cover a handful of blue-chip mints and report raw integer base units for the remaining 99.9% of SPL, Token-2022, RWA, LST, and launchpad tokens.
2. Nominal price multiplied by balance misleads wallets and agents on thin-liquidity or ungraduated bonding-curve pools where quoted valuation far exceeds exitable value.
3. Market pumps silently turn forgotten delegates or active agent allowances into high-dollar liabilities without a single on-chain transaction occurring.
4. Wallet and agent tooling rarely verifies whether a delegated program's deployed sBPF binary matches a certified or reproducibly built ELF, or whether a native Stake Account's Quantum Bunker Mode lockup custody is still intact.

Velon on branch `wip` turns this blind spot into a deterministic Rust `/v1` B2B control plane and stdio MCP server that combines native Solana authorization compilation, CoinGecko Onchain long-tail USD blast-radius intelligence, certified sBPF binary verification (including OtterSec `verify.osec.io`), and dual-verified automated kill-switches.

## Architecture Overview

### 1. Strict Determinism Boundary (`Record.id`)

Market prices, pool reserves, and USD exposure are strictly an enrichment layer attached to `/v1` HTTP responses and monitor policy evaluations (`runtime/services/catalyst-indexer/src/market.rs`).

- `Record.id` SHA-256 snapshot digests, out-of-line `program_artifacts` storage, and offline replay proofs (`GET /v1/evidence/revoke/:verification_id`) never hash or depend on CoinGecko data.
- Existing SPL Token, Token-2022, and Subscriptions fixtures remain 100% byte-identical regardless of CoinGecko availability or live price moves.
- Revoke prepare, revalidate, and verify paths never call CoinGecko and continue to run fail-closed against local Agave Mollusk SVM execution and finalized RPC agreement.

### 2. CoinGecko Onchain Long-Tail Batching and Caching

`MarketClient` (`runtime/services/catalyst-indexer/src/market.rs`) resolves arbitrary wallet portfolios across the full Solana economy:

- Primary batch endpoint: `GET /onchain/networks/solana/tokens/multi/{addresses}?include=top_pools&include_composition=true&include_inactive_source=true`
  - Pro / Analyst tier (`COINGECKO_API_TIER=pro`, `x-cg-pro-api-key` on `pro-api.coingecko.com`): chunks parallel batches of up to 50 mints per call.
  - Demo fallback (`COINGECKO_API_TIER=demo`, `x-cg-demo-api-key` on `api.coingecko.com`): chunks parallel batches of up to 30 mints per call.
- Fallback pricing: `GET /onchain/simple/networks/solana/token_price/{missing}` (and `/onchain/simple/token_price/multi`) for tokens absent from `tokens/multi` or missing 24h change, plus `GET /simple/price?ids=solana` for native SOL pricing on Stake Accounts.
- Token analytics: `GET /onchain/networks/solana/tokens/{address}/info` for `gt_score`, holder counts, and authority flags.
- Edge-case hardening: parses scientific notation numeric strings (such as `"1.23e-7"`) with sub-cent USD precision, tolerates null or empty `top_pools`, `market_cap_usd`, `total_reserve_in_usd`, and `launchpad_details`, preserves `unverified_market_cap` when `tokens/multi` returns null `market_cap_usd` despite `mcap_fdv_fallback=true`, and negative-caches mints omitted from partial batch responses.
- Two-tier caching: in-memory TTL cache (30 seconds default, configurable via `MARKET_CACHE_TTL_S`) backed by the `token_market_cache` SQLite table so warm inspections make zero upstream CoinGecko requests.

### 3. Realizable Drain Math and Structured Risk Flags

For every standing spend authority (SPL Delegate, Token-2022 Delegate and PermanentDelegate, Subscriptions, Squads V4 SpendingLimit, and Native Stake):

- `effective_ui = min(token_balance_ui, delegated_allowance_ui)` (or full wallet balance for unbounded grants, PermanentDelegate, and StakeAccount).
- `nominal_usd_at_risk = effective_ui * price_usd`
- `realizable_drain_usd = min(nominal_usd_at_risk, total_reserve_usd * 0.5)` when pool reserve data is present, separating real exitable dollar liability from spoofed or illiquid valuations.
- Structured `market_risk_flags`: `illiquid_pool`, `ungraduated_bonding_curve`, `extreme_24h_volatility`, `unverified_market_cap`, `permanent_delegate_full_balance`, and `unpriced_mint`.
- Wallet-wide `economy_summary` rollup: `total_nominal_usd_at_risk`, `total_realizable_drain_usd`, `priced_authorities_count`, `unpriced_authorities_count`, `highest_risk_authority`, `by_protocol_usd`, and `market_as_of_unix`.

### 4. Fail-Safe Degradation

- When `COINGECKO_API_KEY` is unset, rate-limited, or unreachable, `POST /v1/wallets/:address/inspect` succeeds with `market_status: "unavailable"` and produces the exact same `state_version` (`Record.id`) as a live CoinGecko run.
- `GET /v1/programs/:program_id/identity` checks local `certified_programs` first (for `lean-svm` and formally verified sBPF v3 builds) and falls back to a cached OtterSec `https://verify.osec.io/status/{program_id}` lookup on mainnet, comparing OtterSec's `executable_hash` and `on_chain_hash` against Velon's live `unpadded_elf_hash` and degrading cleanly to `uncatalogued` if `verify.osec.io` is unreachable.

### 5. USD-Threshold Kill-Switch Webhooks

`POST /v1/monitors` accepts dollar-threshold risk policies alongside continuous authority drift, sBPF upgrade, and Stake Bunker Mode expiry monitoring:

- `max_total_usd_exposure`
- `max_single_grant_usd`
- `alert_on_24h_spike_pct`

On every poll cycle inside `monitor_worker`, Velon evaluates the live `economy_summary` even if no on-chain authority changed. If a long-tail token pump pushes a delegate over any threshold, Velon emits a deduplicated HMAC-SHA256 signed `exposure.threshold_breached` webhook carrying `state_version`, `source`, `mint`, `nominal_usd_at_risk`, `realizable_drain_usd`, `revocable`, and the exact `revoke_prepare_request` payload to invoke `POST /v1/actions/revoke/prepare`.

## Measured Release-Build Latency

`COINGECKO_API_KEY` and `RPC_URL` were not set in the local build environment, so the table below records release-fixture measurements taken directly against the compiled release binary (`cargo build --release --locked --bin authorization-api`) running `cd sdk && bun run demo:agent --fixture` across 3 consecutive runs (serving the real mainnet SPL Token sBPF ELF and real mainnet feature set over local loopback RPC + mock CoinGecko + mock OtterSec after warming the lazy catalog on an empty address).

| Measurement Mode (Release Binary, Fixture Harness) | `market_status` | Run 1 (ms) | Run 2 (ms) | Run 3 (ms) | Median (ms) | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| Cold live CoinGecko fetch | `live` | 15.93 | 16.43 | 15.74 | 15.93 | 2 SPL delegates (scientific-notation `PUMPX` + `USDC`), SQLite snapshot + cache write |
| Warm TTL cache hit | `cached` | 9.12 | 8.56 | 8.36 | 8.56 | `extra_cg_hits=0`, served from 30s in-memory TTL cache |
| `COINGECKO_API_KEY` unset | `unavailable` | 10.48 | 9.48 | 9.37 | 9.48 | Graceful degradation, `record_id_match=true` against live run |

Production mainnet deployments add external Solana RPC and CoinGecko HTTP round-trip latency on top of this ~9 to 16 ms Rust inspection baseline.

## Copy-Paste `curl` Examples

Mint a tenant API key on the server:

```sh
DATABASE_URL=sqlite:///var/lib/velon/journal.db \
  authorization-api api-key create --tenant velon-demo --tier pro --rpm 120
```

Inspect a wallet across all 5 protocols with live CoinGecko USD blast radius:

```sh
curl -sS -X POST "https://api.velonsecure.xyz/v1/wallets/<WALLET_PUBKEY>/inspect" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>" \
  -H "Content-Type: application/json" \
  -d '{}' | jq '{market_status, state_version, economy_summary, stake_postures}'
```

Verify a deployed Loader-v3 sBPF program (local `certified_programs` + cached OtterSec `verify.osec.io`):

```sh
curl -sS "https://api.velonsecure.xyz/v1/programs/TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA/identity" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>" | jq '{immutable, unpadded_elf_hash, attestation, ottersec}'
```

Prepare a dual-verified revoke transaction (local Agave Mollusk SVM + RPC execution agreement):

```sh
curl -sS -X POST "https://api.velonsecure.xyz/v1/actions/revoke/prepare" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>" \
  -H "Content-Type: application/json" \
  -d '{
    "state_version": "<STATE_VERSION_FROM_INSPECT>",
    "source": "<TOKEN_ACCOUNT_PUBKEY>",
    "kind": "revoke"
  }' | jq '{simulation_id, execution_agreement, lifetime, changes}'
```

Fetch a compact offline-replayable proof receipt after verification:

```sh
curl -sS "https://api.velonsecure.xyz/v1/evidence/revoke/<VERIFICATION_ID>" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>" | jq '{verification_id, finalized_slot, bundle_sha256, replay_verified}'
```

Register a continuous USD-threshold and drift monitor:

```sh
curl -sS -X POST "https://api.velonsecure.xyz/v1/monitors" \
  -H "Authorization: Bearer vl_live_<YOUR_KEY>" \
  -H "Content-Type: application/json" \
  -d '{
    "address": "<WALLET_PUBKEY>",
    "webhook_url": "https://your-agent.example/velon-webhook",
    "poll_interval_s": 60,
    "max_single_grant_usd": 1000,
    "max_total_usd_exposure": 5000,
    "alert_on_24h_spike_pct": 50
  }'
```

## Agent MCP Setup (Claude Desktop, Cursor, Codex)

The stdio MCP server (`sdk/src/mcp.ts`) exposes five JSON-RPC 2.0 tools wrapping `@velon/sdk`:

1. `velon_inspect_wallet_exposure`
2. `velon_check_program_identity`
3. `velon_prepare_kill_switch`
4. `velon_execute_kill_switch`
5. `velon_create_exposure_monitor`

### Claude Desktop / Cursor (`mcpServers` JSON)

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

Omit `VELON_SIGNER_KEYPAIR_PATH` (or `VELON_SIGNER_SECRET_JSON`) to run in read-and-prepare mode where `velon_execute_kill_switch` refuses to sign automatically and agents can still inspect exposure, check program identities, prepare unsigned revoke transactions, and create USD-threshold monitors.

### Codex (`~/.codex/config.toml`)

```toml
[mcp_servers.velon]
command = "bun"
args = ["run", "/absolute/path/to/velon/sdk/src/mcp.ts"]

[mcp_servers.velon.env]
VELON_API_URL = "https://api.velonsecure.xyz"
VELON_API_KEY = "vl_live_<YOUR_KEY>"
SOLANA_RPC_URL = "https://your-mainnet-rpc.example"
VELON_SIGNER_KEYPAIR_PATH = "/absolute/path/to/agent-keypair.json"
```

### Run the Local End-to-End Agent Demo

```sh
cd runtime && cargo build --release --locked --bin authorization-api
cd ../sdk && bun run demo:agent --fixture
```
