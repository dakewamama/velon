# Velon 3-Minute Demo Recording Script (CoinGecko Long Tail Hackathon)

Target duration: 3 minutes (180 seconds). Record a clean 1080p terminal and browser capture against live `api.velonsecure.xyz` (or local `bun run demo:agent --fixture` for rehearsal).

## 0:00 to 0:30 | The Long-Tail Exposure Problem and Live Blast-Radius Console

Visual on screen:
- Open the Velon console (`https://console.velonsecure.xyz` connected to the `/v1` API) showing a wallet with active SPL Token, Token-2022, and Native Stake authorities.
- Highlight the `economy_summary` banner: total nominal USD at risk vs realizable drain USD, and per-authority USD badges next to plain-language permission summaries.

Narration:
- "0:00: Every Solana wallet, treasury, and AI agent accumulates standing SPL and Token-2022 delegations that stay active long after the session ends."
- "0:10: Existing Solana revoke tools hardcode a handful of blue-chip tokens and show raw integers for the rest of the Solana economy. They cannot tell you whether a forgotten long-tail delegate puts 50 dollars or 50,000 dollars at risk, or whether pool liquidity can even absorb a drain."
- "0:20: On branch wip, we rebuilt Velon into a headless Rust /v1 control plane and MCP server powered by CoinGecko Onchain data, certified sBPF binary verification, and dual-verified automated kill-switches."

## 0:30 to 1:30 | Live Wallet Inspection, Realizable Drain Math, and Risk Flags

Visual on screen:
- Switch to terminal and run `POST /v1/wallets/<WALLET_PUBKEY>/inspect` (or call `velon_inspect_wallet_exposure` from Claude or Codex).
- Show the structured JSON response: `market_status: "live"`, `economy_summary`, `authorizations[].market`, and `stake_postures`.

Command to run:

```sh
curl -sS -X POST "https://api.velonsecure.xyz/v1/wallets/$WALLET_ADDRESS/inspect" \
  -H "Authorization: Bearer $VELON_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{}' | jq '{
    market_status,
    state_version,
    economy_summary,
    top_authorities: [.authorizations[] | select(.market != null) | {
      symbol: .market.symbol,
      nominal_usd: .market.nominal_usd_at_risk,
      realizable_drain_usd: .market.realizable_drain_usd,
      reserve_usd: .market.total_reserve_usd,
      flags: .market.market_risk_flags,
      revocable
    }],
    stake_postures
  }'
```

Narration:
- "0:30: One API call discovers all standing authorities in-process across SPL Token, Token-2022, Subscriptions, Squads V4, and Native Stake."
- "0:45: Velon batches every discovered mint into CoinGecko Onchain tokens/multi calls, up to 50 mints per call on Analyst and Pro or 30 on Demo, with automatic simple-price fallback and a 30-second TTL cache."
- "1:00: Look at the risk separation on this long-tail token: nominal exposure is 12,300 dollars, while pool reserves are only 8,000 dollars, so Velon caps realizable drain at 4,000 dollars and attaches structured flags: illiquid_pool, ungraduated_bonding_curve, extreme_24h_volatility, and unverified_market_cap."
- "1:18: Market pricing never enters our deterministic Record.id snapshot hash. If CoinGecko is unset or unreachable, inspection degrades cleanly to market_status unavailable while keeping byte-identical state versions and fail-closed execution."

## 1:30 to 2:15 | Autonomous Agent Kill-Switch via Stdio MCP

Visual on screen:
- Run the autonomous agent workflow via MCP (`cd sdk && bun run demo:agent` against live or `--fixture`, or execute `velon_execute_kill_switch` inside Claude or Codex).
- Point out `execution_agreement=true`, exact-bytes Ed25519 signing, and finalized on-chain verification.

Command to run:

```sh
cd sdk && bun run demo:agent
```

Narration:
- "1:30: Any AI agent running Claude, Cursor, or Codex plugs directly into Velon's stdio MCP server using five typed tools."
- "1:40: The agent calls velon_inspect_wallet_exposure, ranks all revocable authorities by nominal USD blast radius, and selects the top risk."
- "1:50: Next it triggers velon_execute_kill_switch. Velon builds the canonical revoke transaction, executes it locally inside Agave Mollusk SVM against the exact deployed program ELF and cluster feature set, confirms byte-for-byte execution_agreement with RPC simulation, revalidates against state drift, signs the exact reviewed message bytes, submits, and waits for finality."

## 2:15 to 3:00 | Offline-Replayable Proof Receipt, Program Attestation, and USD-Threshold Monitors

Visual on screen:
- Display the returned `verification_id`, `bundle_sha256`, and `replay_verified: true` from `GET /v1/evidence/revoke/{id}`.
- Run `GET /v1/programs/<PROGRAM_ID>/identity` showing `unpadded_elf_hash`, `immutable`, and OtterSec `verify.osec.io` / certified sBPF v3 attestation.
- Show the registered USD-threshold monitor (`max_single_grant_usd: 1000`, `alert_on_24h_spike_pct: 50`).

Commands to run:

```sh
curl -sS "https://api.velonsecure.xyz/v1/evidence/revoke/$VERIFICATION_ID" \
  -H "Authorization: Bearer $VELON_API_KEY" | jq '{verification_id, finalized_slot, bundle_sha256, replay_verified}'

curl -sS "https://api.velonsecure.xyz/v1/programs/TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA/identity" \
  -H "Authorization: Bearer $VELON_API_KEY" | jq '{immutable, unpadded_elf_hash, attestation, ottersec}'
```

Narration:
- "2:15: The agent receives a compact SHA-256 verification_id and bundle_sha256 receipt with replay_verified true, provable offline without trusting an RPC later."
- "2:30: Calling /v1/programs/identity proves whether any Loader-v3 sBPF v0 or v3 binary matches our certified proof registry or OtterSec verify.osec.io against the live on-chain ProgramData ELF, and flags mismatches immediately."
- "2:45: Finally, velon_create_exposure_monitor sets dollar-threshold policies like max_single_grant_usd 1,000. Even if no on-chain authority changes, if a forgotten long-tail token pumps past your cap, Velon fires a signed HMAC-SHA256 webhook carrying the exact payload to trigger the kill-switch automatically."
- "2:55: Velon turns standing-authority risk across the entire Solana economy into deterministic, automated kill-switches."
