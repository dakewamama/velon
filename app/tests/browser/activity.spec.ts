import { expect, test } from "@playwright/test";

// Presentation fixture only. Native transaction parsing is exercised by Rust tests.
test("wallet activity preserves failed and uncertain entries, exact amounts and pagination", async ({
  page,
}) => {
  const owner = "1".repeat(32);
  const signature = "1".repeat(64);
  const requests: Record<string, unknown>[] = [];
  await page.route("**/api/live/activity", async (route) => {
    const body = route.request().postDataJSON();
    requests.push(body);
    await route.fulfill({
      json: {
        complete: false,
        collectionError: true,
        coverage: { archive: "unproven" },
        discovery: { closedTokenAccounts: "unresolved" },
        events: [],
        transactions: [
          {
            signature,
            slot: "18446744073709551615",
            classification: { kind: body.before ? "failed" : "swap_like_exchange" },
            fee_units: "5000",
            fee_payer: owner,
            signers: [owner],
            invoked_programs: [owner],
            token_balance_changes: [
              {
                wallet_association: "wallet",
                delta_units: "18446744073709551615",
                pre: [{ mint: owner, decimals: 0 }],
                post: [{ mint: owner, decimals: 0 }],
              },
            ],
            evidence: `/activity/transactions/${owner}/${signature}`,
          },
        ],
        next: body.before ? null : signature,
      },
    });
  });
  await page.goto("/app");
  await page.getByRole("button", { name: "Merchant", exact: true }).click();
  await page.locator("#lookup-address").evaluate((input, value) => {
    (input as HTMLInputElement).value = value;
  }, owner);
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Possible swap", exact: true })).toBeVisible();
  await expect(page.locator("#activity")).toContainText("18,446,744,073,709,551,615");
  await expect(page.locator("#activity")).toContainText("not a complete ledger");
  await expect(page.locator("#activity")).toContainText("Some provider reads failed");
  await expect(page.locator("#activity")).toContainText(
    "trading protocol and execution terms are not verified",
  );
  await page.getByRole("button", { name: "Load older retained activity" }).click();
  await expect(page.getByRole("heading", { name: "Failed transaction", exact: true })).toBeVisible();
  expect(requests).toEqual([{ owner }, { owner, before: signature }]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.getByRole("button", { name: "Receipts", exact: true }).click();
  await expect(page.locator("#activity")).toBeHidden();
});
