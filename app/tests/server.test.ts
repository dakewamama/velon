import { afterEach, expect, test } from "bun:test";
import { createServer } from "../src/server.ts";

const servers: { stop: (force?: boolean) => void }[] = [];
afterEach(() => {
  for (const server of servers.splice(0)) server.stop(true);
});

test("proxy preserves raw native u64 and only exposes read paths", async () => {
  const body = '{"amount":18446744073709551615}';
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response(body) });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const path = `${server.url}api/snapshots/${"a".repeat(64)}`;
  expect(await (await fetch(path)).text()).toBe(body);
  expect((await fetch(path, { method: "POST" })).status).toBe(405);
  expect((await fetch(`${server.url}api/arbitrary`)).status).toBe(404);
  expect((await fetch(`${path}?upstream=https://example.com`)).status).toBe(404);
  expect((await fetch(`${path}/authorizations/invalid`)).status).toBe(404);
});

test("provider failure is explicit and existing conflict status survives", async () => {
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch: () => new Response(null, { status: 409 }),
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const path = `${server.url}api/scopes/${"a".repeat(64)}`;
  expect((await fetch(path)).status).toBe(409);
  upstream.stop(true);
  expect((await fetch(path)).status).toBe(502);
});

test("historical slot reads preserve native u64, missing evidence and conflicts without fallback", async () => {
  let status = 200;
  const paths: string[] = [];
  const body = '{"snapshot":{"observation":{"slot":18446744073709551615}},"coverage_complete":false}';
  const upstream = Bun.serve({
    port: 0,
    fetch: (request) => {
      paths.push(new URL(request.url).pathname);
      expect(request.headers.get("Authorization")).toBeNull();
      return new Response(body, { status });
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const path = `${server.url}api/scopes/${"a".repeat(64)}/at/18446744073709551615`;
  for (status of [200, 404, 409, 500]) {
    const response = await fetch(path);
    expect(response.status).toBe(status);
    expect(await response.text()).toBe(body);
  }
  expect(paths).toEqual(Array(4).fill(`/scopes/${"a".repeat(64)}/at/18446744073709551615`));
  for (const suffix of ["-1", "18446744073709551616", "01", "invalid"]) {
    expect((await fetch(path.replace("18446744073709551615", suffix))).status).toBe(404);
  }
  expect((await fetch(path, { method: "POST" })).status).toBe(405);
  expect((await fetch(path + "?upstream=https://example.com")).status).toBe(404);
  expect(paths).toHaveLength(4);
});

test("retained transaction evidence is a bounded read path and preserves lossless RPC JSON", async () => {
  const body = '{"slot":18446744073709551615,"meta":{"err":null}}';
  const upstream = Bun.serve({
    port: 0,
    fetch: (request) => {
      expect(request.headers.get("Authorization")).toBeNull();
      return new Response(body);
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const path = `${server.url}api/activity/transactions/${"1".repeat(32)}/${"1".repeat(64)}`;
  expect(await (await fetch(path)).text()).toBe(body);
  expect((await fetch(path, { method: "POST" })).status).toBe(405);
  expect((await fetch(`${path}?upstream=https://example.com`)).status).toBe(404);
  expect((await fetch(path.replace("1".repeat(32), "invalid"))).status).toBe(404);
});

test("retained block evidence is read-only, bounded and preserves native integers and conflicts", async () => {
  let status = 200;
  const paths: string[] = [];
  const body =
    '{"slot":"18446744073709551615","position_status":"conflict","result":{"blockHeight":18446744073709551615}}';
  const upstream = Bun.serve({
    port: 0,
    fetch(request) {
      paths.push(new URL(request.url).pathname);
      return new Response(body, { status });
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const path = `${server.url}api/activity/blocks/${"1".repeat(32)}/18446744073709551615`;
  for (status of [200, 404, 409, 500]) {
    const response = await fetch(path);
    expect(response.status).toBe(status);
    expect(await response.text()).toBe(body);
  }
  expect(paths).toEqual(Array(4).fill(`/activity/blocks/${"1".repeat(32)}/18446744073709551615`));
  for (const slot of ["-1", "01", "18446744073709551616", "invalid"])
    expect((await fetch(path.replace("18446744073709551615", slot))).status).toBe(404);
  expect((await fetch(path.replace("1".repeat(32), "invalid"))).status).toBe(404);
  expect((await fetch(path + "?upstream=https://example.com")).status).toBe(404);
  expect((await fetch(path, { method: "POST" })).status).toBe(405);
  expect(paths).toHaveLength(4);
});

const revokePath = `/api/scopes/${"a".repeat(64)}/actions/revoke/11111111111111111111111111111111`;
const verifyPath = `/api/snapshots/${"b".repeat(64)}/actions/revoke/11111111111111111111111111111111/verify`;
const actionHeaders = { "X-Velon-Action": "revoke" };

test("revoke simulation forwards only the canonical request and preserves evidence bytes", async () => {
  const body = '{"amount":18446744073709551615,"signing_transaction":"unchanged"}';
  const received: string[] = [];
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      received.push(request.method, new URL(request.url).pathname, await request.text());
      expect(request.headers.get("Authorization")).toBeNull();
      return new Response(body);
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const response = await fetch(new URL(revokePath, server.url), {
    method: "POST",
    headers: { ...actionHeaders, Authorization: "must-not-forward" },
  });
  expect(response.status).toBe(200);
  expect(await response.text()).toBe(body);
  expect(response.headers.get("Content-Type")).toBe("application/json");
  expect(response.headers.get("Cache-Control")).toBe("no-store");
  expect(received).toEqual(["POST", revokePath.slice(4), ""]);
});

test("verification forwards signed bytes unchanged and retains pending, conflict and failure responses", async () => {
  const signed = '{ "signed_transaction" : "AQAB+/==" }';
  let upstreamStatus = 404;
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      expect(new URL(request.url).pathname).toBe(verifyPath.slice(4));
      expect(request.method).toBe("POST");
      expect(request.headers.get("Content-Type")).toBe("application/json");
      expect(await request.text()).toBe(signed);
      return new Response('{"slot":18446744073709551615}', { status: upstreamStatus });
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  for (const status of [404, 409, 422, 500, 200]) {
    upstreamStatus = status;
    const response = await fetch(new URL(verifyPath, server.url), {
      method: "POST",
      headers: { ...actionHeaders, "Content-Type": "application/json; charset=utf-8" },
      body: signed,
    });
    expect(response.status).toBe(status);
    expect(await response.text()).toBe('{"slot":18446744073709551615}');
  }
});

test("unsigned revalidation preserves request bytes, statuses and action validation", async () => {
  const path = verifyPath.replace("/verify", "/revalidate");
  const signed = '{ "reviewed_transaction" : "AQAB+/==" }';
  let calls = 0;
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      calls++;
      expect(new URL(request.url).pathname).toBe(path.slice(4));
      expect(await request.text()).toBe(signed);
      expect(request.headers.get("Content-Type")).toBe("application/json");
      return Response.json({ error: "authority evidence changed while signing" }, { status: 422 });
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  expect((await fetch(new URL(path, server.url))).status).toBe(405);
  expect(
    (await fetch(new URL(path, server.url), { method: "POST", headers: actionHeaders, body: signed })).status,
  ).toBe(415);
  const response = await fetch(new URL(path, server.url), {
    method: "POST",
    headers: { ...actionHeaders, "Content-Type": "application/json" },
    body: signed,
  });
  expect(response.status).toBe(422);
  expect((await response.json()).error).toBe("authority evidence changed while signing");
  expect(calls).toBe(1);
});

test("action allowlist rejects invalid requests before contacting the runtime", async () => {
  let calls = 0;
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch() {
      calls++;
      return new Response("unexpected");
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const post = { method: "POST", headers: actionHeaders };
  const cases: [string, RequestInit, number][] = [
    [revokePath, {}, 405],
    [revokePath, { method: "OPTIONS" }, 405],
    [revokePath, { method: "POST" }, 403],
    [revokePath, { ...post, body: "unexpected" }, 400],
    [verifyPath, { ...post, body: "{}" }, 415],
    [`${revokePath}/verify`, post, 404],
    [verifyPath.slice(0, -"/verify".length), post, 404],
    [`${revokePath}?rpc=https://example.com`, post, 404],
    [`${revokePath}/send`, post, 404],
    [revokePath.replace("a".repeat(64), "A".repeat(64)), post, 404],
    [revokePath.replace("11111111111111111111111111111111", "invalid"), post, 404],
    ["/api/scenarios?unexpected=1", {}, 404],
  ];
  for (const [path, options, expected] of cases) {
    const response = await fetch(new URL(path, server.url), options);
    expect(response.status).toBe(expected);
    expect(response.headers.get("Access-Control-Allow-Origin")).toBeNull();
  }
  const oversized = await fetch(new URL(verifyPath, server.url), {
    ...post,
    headers: { ...actionHeaders, "Content-Type": "application/json" },
    body: " ".repeat(4097),
  });
  expect(oversized.status).toBe(413);
  expect(calls).toBe(0);
});

test("live observation passes one validated address and nothing else to the collector", async () => {
  const received: string[][] = [];
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("unexpected") });
  let approvals = 0;
  const server = createServer(String(upstream.url), [], 0, "127.0.0.1", null, {
    observe: async (sources) => {
      received.push(sources);
      return new Response(null, { status: 204 });
    },
    discover: async () => new Response("[]"),
    approve: async () => {
      approvals++;
      return new Response(null, { status: 204 });
    },
  });
  const disabled = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server, disabled);
  const source = "11111111111111111111111111111111";
  const headers = { "X-Velon-Action": "observe", "Content-Type": "application/json" };
  const post = (body: string, init: RequestInit = {}, target = server) =>
    fetch(new URL("/api/live/spl/observe", target.url), { method: "POST", headers, body, ...init });
  expect((await post(JSON.stringify({ source }))).status).toBe(204);
  // A wallet's accounts can be observed together, each one validated.
  const other = "SysvarC1ock11111111111111111111111111111111";
  expect((await post(JSON.stringify({ sources: [source, other] }))).status).toBe(204);
  for (const body of [
    "",
    "not json",
    "null",
    `["${source}"]`,
    JSON.stringify({ source: "../../etc/passwd" }),
    JSON.stringify({ source: `${source}; rm -rf /` }),
    JSON.stringify({ source: `${source}\n--config=/tmp/x` }),
    JSON.stringify({ source: [source] }),
    JSON.stringify({ source, accounts: [source] }),
    JSON.stringify({ source, cluster: "other" }),
    JSON.stringify({ sources: [] }),
    JSON.stringify({ sources: source }),
    JSON.stringify({ sources: [source, source] }),
    JSON.stringify({ sources: [source, "../../etc/passwd"] }),
    JSON.stringify({ sources: Array.from({ length: 26 }, (_, index) => `${"1".repeat(31)}${index}`) }),
    JSON.stringify({ sources: [source], source }),
  ])
    expect((await post(body)).status).toBe(400);
  expect(
    (await post(JSON.stringify({ source }), { headers: { "Content-Type": "application/json" } })).status,
  ).toBe(403);
  expect((await post(JSON.stringify({ source }), { headers: { "X-Velon-Action": "observe" } })).status).toBe(
    415,
  );
  expect(
    (await post(JSON.stringify({ source }), { headers: { ...headers, "X-Velon-Action": "revoke" } })).status,
  ).toBe(403);
  expect((await fetch(new URL("/api/live/spl/observe", server.url))).status).toBe(405);
  expect((await post(JSON.stringify({ source }), {}, disabled)).status).toBe(404);
  expect(received).toEqual([[source], [source, other]]);
  // Discovery and the test bench exist only where the launcher wires them.
  const route = (path: string, init?: RequestInit, target = server) => fetch(new URL(path, target.url), init);
  expect(await (await route("/api/live/spl/delegated")).text()).toBe("[]");
  expect((await route("/api/live/spl/delegated", {}, disabled)).status).toBe(404);
  const test = { method: "POST", headers: { "X-Velon-Action": "test" } };
  expect((await route("/api/live/spl/approve", test)).status).toBe(204);
  expect((await route("/api/live/spl/approve", { ...test, body: "25" })).status).toBe(400);
  expect((await route("/api/live/spl/approve", { method: "POST" })).status).toBe(403);
  expect((await route("/api/live/spl/approve")).status).toBe(405);
  expect((await route("/api/live/spl/approve", test, disabled)).status).toBe(404);
  expect(approvals).toBe(1);
});

test("retained verification is read-only and forwards the exact evidence path", async () => {
  const path = `/api/verifications/revoke/${"b".repeat(64)}`;
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch(request) {
      expect(new URL(request.url).pathname).toBe(path.slice(4));
      return new Response('{"finalized_slot":18446744073709551615}');
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  expect(await (await fetch(new URL(path, server.url))).text()).toBe(
    '{"finalized_slot":18446744073709551615}',
  );
  expect((await fetch(new URL(path, server.url), { method: "POST" })).status).toBe(405);
  for (const invalid of [`${path}?x=1`, `${path}/extra`, path.replace("b".repeat(64), "b".repeat(63))])
    expect((await fetch(new URL(invalid, server.url))).status).toBe(404);
});

test("action redirects and provider failures cannot become a success or a second request", async () => {
  let calls = 0;
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch() {
      calls++;
      return new Response(null, { status: 307, headers: { Location: "/elsewhere" } });
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const post = { method: "POST", headers: actionHeaders };
  expect((await fetch(new URL(revokePath, server.url), post)).status).toBe(502);
  expect(calls).toBe(1);
  upstream.stop(true);
  expect((await fetch(new URL(revokePath, server.url), post)).status).toBe(502);
});

test("the RPC relay is POST only and exists only when configured", async () => {
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("{}") });
  const bodies: string[] = [];
  const relay = async (body: string) => (bodies.push(body), new Response('{"result":1}'));
  const server = createServer(String(upstream.url), [], 0, "127.0.0.1", null, { relay });
  const bare = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server, bare);
  const call = '{"jsonrpc":"2.0","id":1,"method":"getGenesisHash"}';
  const post = {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Velon-Action": "rpc" },
    body: call,
  };
  expect(await (await fetch(new URL("/rpc", server.url), post)).text()).toBe('{"result":1}');
  expect(bodies).toEqual([call]);
  expect((await fetch(new URL("/rpc", server.url))).status).toBe(405);
  expect((await fetch(new URL("/rpc?x=1", server.url), post)).status).toBe(404);
  expect((await fetch(new URL("/rpc", bare.url), post)).status).toBe(404);
  const plain = {
    method: "POST",
    headers: { "Content-Type": "text/plain", "X-Velon-Action": "rpc" },
    body: call,
  };
  expect((await fetch(new URL("/rpc", server.url), plain)).status).toBe(415);
  const unmarked = { method: "POST", headers: { "Content-Type": "application/json" }, body: call };
  expect((await fetch(new URL("/rpc", server.url), unmarked)).status).toBe(403);
  expect(bodies).toEqual([call]);
});

test("the wallet endpoint takes one owner address and an observe header", async () => {
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("{}") });
  const owners: string[] = [];
  const holdings = async (owner: string) => (
    owners.push(owner),
    Response.json({ lamports: "1", tokens: [] })
  );
  const server = createServer(String(upstream.url), [], 0, "127.0.0.1", null, { holdings });
  servers.push(upstream, server);
  const owner = "11111111111111111111111111111111";
  const post = (body: string, headers: Record<string, string> = actionHeaders) =>
    fetch(new URL("/api/live/wallet", server.url), {
      method: "POST",
      headers: { ...headers, "X-Velon-Action": "observe", "Content-Type": "application/json" },
      body,
    });
  expect(await (await post(JSON.stringify({ owner }))).json()).toEqual({ lamports: "1", tokens: [] });
  expect(owners).toEqual([owner]);
  expect((await post(JSON.stringify({ owner: "invalid" }))).status).toBe(400);
  expect((await post(JSON.stringify({ source: owner }))).status).toBe(400);
  const unmarked = await fetch(new URL("/api/live/wallet", server.url), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ owner }),
  });
  expect(unmarked.status).toBe(403);
  expect((await fetch(new URL("/api/live/wallet", server.url))).status).toBe(405);
});

test("a delegation's history is read only for one valid address with the observe header", async () => {
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("{}") });
  const asked: string[] = [];
  const history = async (delegation: string) => (asked.push(delegation), Response.json({ events: [] }));
  const server = createServer(String(upstream.url), [], 0, "127.0.0.1", null, { history });
  servers.push(upstream, server);
  const delegation = "11111111111111111111111111111111";
  const post = (body: unknown, action = "observe") =>
    fetch(new URL("/api/live/history", server.url), {
      method: "POST",
      headers: { "X-Velon-Action": action, "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
  expect(await (await post({ delegation })).json()).toEqual({ events: [] });
  expect(asked).toEqual([delegation]);
  expect((await post({ delegation: "invalid" })).status).toBe(400);
  expect((await post({ owner: delegation })).status).toBe(400);
  expect((await post({ delegation }, "revoke")).status).toBe(403);
  expect((await fetch(new URL("/api/live/history", server.url))).status).toBe(405);
});

test("a plan is read only for one valid address with the observe header", async () => {
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("{}") });
  const asked: string[] = [];
  const plan = async (address: string) => (asked.push(address), Response.json({ plan: address }));
  const server = createServer(String(upstream.url), [], 0, "127.0.0.1", null, { plan });
  servers.push(upstream, server);
  const address = "11111111111111111111111111111111";
  const post = (body: unknown, action = "observe") =>
    fetch(new URL("/api/live/plan", server.url), {
      method: "POST",
      headers: { "X-Velon-Action": action, "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
  expect(await (await post({ plan: address })).json()).toEqual({ plan: address });
  expect(asked).toEqual([address]);
  expect((await post({ plan: "invalid" })).status).toBe(400);
  expect((await post({ delegation: address })).status).toBe(400);
  expect((await post({ plan: address }, "revoke")).status).toBe(403);
});

test("token names are looked up for at most 80 valid mints with the observe header", async () => {
  const upstream = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("{}") });
  const asked: string[][] = [];
  const metadata = async (mints: string[]) => (asked.push(mints), Response.json({}));
  const server = createServer(String(upstream.url), [], 0, "127.0.0.1", null, { metadata });
  servers.push(upstream, server);
  const mint = "So11111111111111111111111111111111111111112";
  const post = (body: unknown, action = "observe") =>
    fetch(new URL("/api/live/tokens", server.url), {
      method: "POST",
      headers: { "X-Velon-Action": action, "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
  expect((await post({ mints: [mint, mint] })).status).toBe(200);
  expect(asked).toEqual([[mint]]);
  expect((await post({ mints: ["invalid"] })).status).toBe(400);
  expect((await post({ mints: [] })).status).toBe(400);
  expect((await post({ mints: Array(81).fill(mint) })).status).toBe(400);
  expect((await post({ mints: [mint] }, "revoke")).status).toBe(403);
});

test("a cancel takes the same path as a revoke, under its own action header only", async () => {
  const cancelPath = revokePath.replace("/actions/revoke/", "/actions/cancel/");
  const received: string[] = [];
  const upstream = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      received.push(request.method, new URL(request.url).pathname);
      return new Response("{}");
    },
  });
  const server = createServer(String(upstream.url), [], 0);
  servers.push(upstream, server);
  const as = (action: string) => ({ method: "POST", headers: { "X-Velon-Action": action } });
  // A revoke's header can't send a cancel, and an unknown action has no route.
  expect((await fetch(new URL(cancelPath, server.url), as("revoke"))).status).toBe(403);
  expect((await fetch(new URL(revokePath, server.url), as("cancel"))).status).toBe(403);
  expect(
    (await fetch(new URL(revokePath.replace("/revoke/", "/resume/"), server.url), as("resume"))).status,
  ).toBe(404);
  expect((await fetch(new URL(cancelPath, server.url), as("cancel"))).status).toBe(200);
  expect(received).toEqual(["POST", cancelPath.slice(4)]);
});

test("wallet activity validates owner and cursor without enabling arbitrary native commands", async () => {
  const calls: unknown[] = [];
  const server = createServer("http://127.0.0.1:1", [], 0, "127.0.0.1", null, {
    walletActivity: async (owner, before) => {
      calls.push([owner, before]);
      return Response.json({ complete: false });
    },
  });
  servers.push(server);
  const url = `${server.url}api/live/activity`;
  const post = (
    body: unknown,
    headers = { "X-Velon-Action": "observe", "Content-Type": "application/json" },
  ) => fetch(url, { method: "POST", headers, body: JSON.stringify(body) });
  const owner = "1".repeat(32),
    before = "1".repeat(64);
  expect((await post({ owner })).status).toBe(200);
  expect((await post({ owner, before })).status).toBe(200);
  for (const input of [
    { owner: "bad" },
    { owner, before: "--help" },
    { owner, limit: 10000 },
    null,
    [],
    { owner, before: null },
  ])
    expect((await post(input)).status).toBe(400);
  expect((await post({ owner }, { "X-Velon-Action": "", "Content-Type": "application/json" })).status).toBe(
    403,
  );
  expect((await post({ owner }, { "X-Velon-Action": "observe", "Content-Type": "text/plain" })).status).toBe(
    415,
  );
  expect((await fetch(url)).status).toBe(405);
  expect(calls).toEqual([
    [owner, undefined],
    [owner, before],
  ]);
});
