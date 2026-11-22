import { isAddress } from "@solana/addresses";
import { call, object, array, readJson, writeJson, type Json } from "./wire.ts";
import { decimal } from "./plain.ts";

export function activityAmount(units: string, decimals: number): string {
  const value = BigInt(units);
  return `${value < 0n ? "−" : value > 0n ? "+" : ""}${decimal(value < 0n ? -value : value, decimals)}`;
}

const labels: Record<string, string> = {
  failed: "Failed transaction",
  swap_like_exchange: "Possible swap",
  token_balance_change: "Token balance change",
  sol_balance_change: "SOL balance change",
  uninterpreted: "Transaction",
};
function element<K extends keyof HTMLElementTagNameMap>(tag: K, content = "", className = "") {
  const item = document.createElement(tag);
  item.textContent = content;
  item.className = className;
  return item;
}
function evidence(title: string, value: Json) {
  const details = element("details");
  details.append(element("summary", title), element("pre", writeJson(value, 2)));
  return details;
}
export function walletActivityView(panel: HTMLElement) {
  let pending: AbortController | undefined;
  return async function load(owner: string, before?: string): Promise<void> {
    pending?.abort();
    const controller = new AbortController();
    pending = controller;
    if (!before) panel.replaceChildren(element("h2", "Wallet activity"));
    if (!isAddress(owner)) {
      panel.append(element("p", "Connect a wallet or check its address to see activity.", "empty"));
      return;
    }
    const loading = element("p", "Reading finalized transaction evidence…", "muted");
    panel.append(loading);
    try {
      const response = await call(
        "/api/live/activity",
        {
          method: "POST",
          headers: { "X-Velon-Action": "observe", "Content-Type": "application/json" },
          body: JSON.stringify({ owner, ...(before ? { before } : {}) }),
          signal: controller.signal,
        },
        55000,
      );
      if (!response.ok)
        throw new Error(
          response.status === 429
            ? "Too many requests. Try again shortly."
            : "Activity could not be read. Payment history remains unknown.",
        );
      const page = object(readJson(await response.text()));
      if (controller.signal.aborted) return;
      loading.remove();
      if (!before) {
        panel.append(
          element("p", owner, "address"),
          element(
            "p",
            "Recent retained activity, not a complete ledger. Older transactions and closed token accounts may be missing. Merchant identity and historical permissions are unverified.",
            "muted",
          ),
        );
        if (page.collectionError)
          panel.append(
            element(
              "p",
              "Some provider reads failed. Retained evidence is shown; freshness is incomplete.",
              "error",
            ),
          );
        panel.append(
          evidence("Coverage and discovery gaps", {
            coverage: page.coverage ?? null,
            discovery: page.discovery ?? null,
          }),
        );
      }
      const transactions = array(page.transactions);
      if (!transactions.length)
        panel.append(
          element(
            "p",
            "No transactions available in this retained range. History coverage is incomplete.",
            "empty",
          ),
        );
      for (const value of transactions) {
        const tx = object(value);
        const classification = object(tx.classification);
        const row = element("article", "", "permission");
        row.append(element("h3", labels[String(classification.kind)] ?? "Transaction"));
        if (classification.kind === "swap_like_exchange")
          row.append(
            element(
              "p",
              "Inferred from incoming and outgoing token balances. The trading protocol and execution terms are not verified.",
              "muted",
            ),
          );
        row.append(element("p", `Slot ${tx.slot ?? "unknown"} · Finalized RPC evidence`, "muted"));
        if (tx.sol_balance_change) {
          const sol = object(tx.sol_balance_change);
          row.append(
            element(
              "p",
              `${activityAmount(String(sol.delta_lamports), 9)} SOL net change (includes fees and rent)`,
            ),
          );
        }
        for (const change of array(tx.token_balance_changes)) {
          const token = object(change);
          if (token.wallet_association !== "wallet") continue;
          const state = array(token.post).length ? object(array(token.post)[0]) : object(array(token.pre)[0]);
          const amount =
            typeof token.delta_units === "string"
              ? activityAmount(token.delta_units, Number(state.decimals))
              : "Unresolved";
          row.append(element("p", `${amount} · mint ${state.mint}`, "address"));
        }
        row.append(
          element("p", `Fee: ${tx.fee_units ?? "unknown"} lamports · Merchant identity: unverified`, "muted"),
        );
        if (typeof tx.signature === "string") row.append(element("p", tx.signature, "address"));
        if (
          typeof tx.evidence === "string" &&
          /^\/activity\/transactions\/[1-9A-HJ-NP-Za-km-z]+\/[1-9A-HJ-NP-Za-km-z]{64,88}$/.test(tx.evidence)
        ) {
          const link = element("a", "Original transaction evidence");
          link.href = `/api${tx.evidence}`;
          link.target = "_blank";
          link.rel = "noopener noreferrer";
          row.append(link);
        }
        if (typeof tx.fee_payer === "string")
          row.append(element("p", `Fee payer: ${tx.fee_payer}`, "address"));
        if (Array.isArray(tx.signers))
          row.append(element("p", `Signers: ${tx.signers.join(", ")}`, "address"));
        if (Array.isArray(tx.invoked_programs))
          row.append(
            element("p", `Observed program invocations: ${tx.invoked_programs.join(", ")}`, "address"),
          );
        if (Array.isArray(tx.instruction_programs))
          row.append(element("p", `Programs referenced: ${tx.instruction_programs.join(", ")}`, "address"));
        for (const event of array(page.events)) {
          const native = object(event);
          if (native.signature === tx.signature)
            row.append(evidence("Native event · historical attribution unresolved", native));
        }
        row.append(evidence("Accounts, programs and interpretation limits", tx));
        panel.append(row);
      }
      if (typeof page.next === "string" && page.next) {
        const more = element("button", "Load older retained activity", "button secondary");
        more.type = "button";
        more.onclick = () => {
          more.remove();
          void load(owner, page.next as string);
        };
        panel.append(more);
      }
    } catch (error) {
      if (!controller.signal.aborted) {
        loading.textContent = error instanceof Error ? error.message : "Activity unavailable.";
        loading.className = "error";
      }
    }
  };
}
