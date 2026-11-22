import { expect, test } from "bun:test";
import { activityAmount } from "../src/activity.ts";

test("activity renders signed changes without truncating subunit debits or u64 amounts", () => {
  expect(activityAmount("-1", 9)).toBe("−0.000000001");
  expect(activityAmount("-1000000001", 9)).toBe("−1.000000001");
  expect(activityAmount("18446744073709551615", 0)).toBe("+18,446,744,073,709,551,615");
  expect(activityAmount("0", 9)).toBe("0");
});
