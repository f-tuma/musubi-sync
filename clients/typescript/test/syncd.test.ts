// The client against a real musubi-syncd with the fake DAV server, through
// `client_fixture` (crates/musubi-testkit/src/bin/client_fixture.rs). Build
// both first: `cargo build -p musubi-syncd -p musubi-testkit --bin musubi-syncd
// --bin client_fixture`; `MUSUBI_TARGET` is their directory (default
// ../../target/debug).

import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { createMusubi, type MusubiClient, retryAfter, type Schemas, StreamError } from "../src/index.js";

interface Fixture {
  url: string;
  admin: string;
  read: string;
  dav: { server_url: string; username: string; password: string; calendar: string };
}

const target =
  process.env.MUSUBI_TARGET ?? fileURLToPath(new URL("../../../../target/debug", import.meta.url));
let fixture: ChildProcess;
let f: Fixture;
let log = "";
let admin: MusubiClient;

before(async () => {
  fixture = spawn(`${target}/client_fixture`, ["--syncd", `${target}/musubi-syncd`], {
    stdio: ["pipe", "pipe", "pipe"],
  });
  fixture.stderr!.on("data", (b: Buffer) => (log += b.toString()));
  const [line] = (await once(createInterface({ input: fixture.stdout! }), "line")) as [string];
  f = JSON.parse(line) as Fixture;
  admin = createMusubi({ baseUrl: f.url, credential: f.admin });
});

after(async () => {
  fixture.stdin!.end();
  await once(fixture, "exit");
});

/** Polls `get` every 100 ms until it gives a value, for at most 30 s. */
async function until<T>(what: string, get: () => Promise<T | undefined>): Promise<T> {
  const end = Date.now() + 30_000;
  for (;;) {
    const v = await get();
    if (v !== undefined) return v;
    assert.ok(Date.now() < end, `timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 100));
  }
}

const basic = () => `Basic ${Buffer.from(`${f.dav.username}:${f.dav.password}`).toString("base64")}`;

test("create, edit, conflict, re-read and disconnect through the generated client", async () => {
  try {
    await walk();
  } catch (e) {
    // The node's log, for the failure only.
    console.error(log.slice(-20_000));
    throw e;
  }
});

async function walk() {
  // Connect the DAV account and find its calendar.
  const connected = await admin.POST("/v1/accounts/dav", {
    body: { profile: "generic", server_url: f.dav.server_url, username: f.dav.username, password: f.dav.password },
  });
  assert.equal(connected.response.status, 200, JSON.stringify(connected.error));
  const account: Schemas["Account"] = connected.data!;
  // A full read is followed by one delta sync at once, and then none for
  // minutes (the adaptive poll): once that delta ran, the provider's
  // changes below reach the node only through our own deliveries.
  const collection = await until("the calendar and the delta after its first read", async () => {
    const { data } = await admin.GET("/v1/collections");
    const c = data?.collections?.find((c) => c.account === account.id);
    return c?.full_read_at != null && c.synced_at != null && Date.parse(c.synced_at) > Date.parse(c.full_read_at)
      ? c
      : undefined;
  });

  // The stream reports the journal head after each commit.
  const reader = createMusubi({ baseUrl: f.url, credential: f.read });
  const abort = new AbortController();
  const heads = reader.stream({ query: {} }, abort.signal);
  const first = await heads.next();
  assert.equal(first.done, false);

  // Create.
  const created = await admin.POST("/v1/mutations", {
    params: { header: { "Idempotency-Key": "create-1" }, query: { wait: "all" } },
    body: {
      op: "create",
      kind: "event",
      collection: collection.id,
      patch: { uid: "c1@musubi.test", title: "Created", start: "2026-12-01T10:00:00", timeZone: "Etc/UTC", duration: "PT1H" },
    },
  });
  assert.equal(created.data?.state, "synced", JSON.stringify(created.data ?? created.error));
  const id = created.data!.entity!;
  const next = await heads.next();
  assert.ok(!next.done && next.value.cursor > (first.value as Schemas["StreamEvent"]).cursor);
  abort.abort();
  await assert.rejects(heads.next(), { name: "AbortError" });

  const rev = async () => {
    const { data } = await admin.GET("/v1/entities/{id}", { params: { path: { id } } });
    return data!;
  };

  // Edit.
  const before = await rev();
  const edited = await admin.POST("/v1/mutations", {
    params: { header: { "Idempotency-Key": "edit-1" }, query: { wait: "all" } },
    body: { op: "update", kind: "event", entity: id, base_rev: before.rev!, patch: { title: "Edited" } },
  });
  assert.equal(edited.data?.state, "synced", JSON.stringify(edited.data ?? edited.error));

  // An edit read at an old revision: a typed 409 that names the current one.
  const stale = await admin.POST("/v1/mutations", {
    params: { header: { "Idempotency-Key": "edit-stale" } },
    body: { op: "update", kind: "event", entity: id, base_rev: before.rev!, patch: { title: "Late" } },
  });
  assert.equal(stale.response.status, 409);
  assert.equal(stale.error?.error, "stale_revision");
  assert.equal(stale.error?.current, (await rev()).rev);

  // A conflict: the title changes at the provider before our next edit
  // reaches it; the provider's value stays, ours is kept as a conflict.
  const items = await admin.GET("/v1/items", { params: { query: { collection: collection.id } } });
  const item = items.data!.items!.find((i) => i.entity === id && !i.tombstone)!;
  const href = new URL(item.key!, f.dav.calendar).href;
  const object = await fetch(href, { headers: { Authorization: basic() } });
  assert.equal(object.status, 200);
  const theirs = (await object.text()).replace(/^SUMMARY:.*$/m, "SUMMARY:Theirs");
  const put = await fetch(href, {
    method: "PUT",
    headers: { Authorization: basic(), "Content-Type": "text/calendar" },
    body: theirs,
  });
  assert.ok(put.ok, `PUT ${href}: ${put.status}`);
  const lost = await admin.POST("/v1/mutations", {
    params: { header: { "Idempotency-Key": "edit-2" }, query: { wait: "all" } },
    body: { op: "update", kind: "event", entity: id, base_rev: (await rev()).rev!, patch: { title: "Ours" } },
  });
  assert.equal(
    lost.data?.state,
    "conflict",
    `${lost.response.status} ${lost.response.headers.get("retry-after")} ${JSON.stringify(lost.data ?? lost.error)}`,
  );
  const conflicts = await admin.GET("/v1/conflicts", { params: { query: { entity: id } } });
  const [c] = conflicts.data!.conflicts!;
  assert.deepEqual([c?.field, c?.ours, c?.theirs], ["title", "Ours", "Theirs"]);

  // Re-read the calendar whole: the entity keeps its id.
  const reread = await admin.POST("/v1/reread", { body: { collection: collection.id } });
  assert.equal(reread.response.status, 202);
  assert.deepEqual(reread.data?.collections, [collection.id]);
  await until("the full read", async () => {
    const { data } = await admin.GET("/v1/collections");
    const now = data?.collections?.find((x) => x.id === collection.id);
    return now?.full_read_at != null && now.full_read_at !== collection.full_read_at ? now : undefined;
  });
  const kept = await rev();
  assert.equal(kept.id, id);
  assert.equal((kept.canonical as { title?: string }).title, "Theirs");

  // A read that must include a mutation the node never accepted: 503 with Retry-After.
  const ahead = "9".repeat(18);
  const lagging = await admin.GET("/v1/changes", { params: { query: { since: 0, position: ahead } } });
  assert.equal(lagging.response.status, 503, JSON.stringify(lagging.error));
  assert.equal(lagging.error?.error, "projection_lagging");
  assert.ok((retryAfter(lagging.response) ?? 0) >= 1);

  // Disconnect: the account goes, and its entity with it.
  const removed = await admin.DELETE("/v1/accounts/{id}", { params: { path: { id: account.id } } });
  assert.equal(removed.response.status, 202, JSON.stringify(removed.error));
  assert.equal(removed.data?.state, "removing");
  await until("the removal", async () => {
    const { response } = await admin.GET("/v1/accounts/{id}", { params: { path: { id: account.id } } });
    return response.status === 404 ? true : undefined;
  });
  const gone = await admin.GET("/v1/entities/{id}", { params: { path: { id } } });
  assert.ok(gone.response.status === 404 || gone.data?.tombstone === true, `${gone.response.status}`);

  // A refused stream throws with its typed body.
  const stranger = createMusubi({ baseUrl: f.url, credential: "mk_unknown" });
  await assert.rejects(stranger.stream().next(), (e: unknown) => {
    assert.ok(e instanceof StreamError);
    assert.equal(e.status, 401);
    assert.ok(typeof e.body === "object");
    assert.equal(e.body.error, "unauthorized");
    return true;
  });
}

test("retryAfter reads seconds and HTTP dates and refuses the rest", () => {
  const of = (v: string) => retryAfter(new Response(null, { headers: { "Retry-After": v } }));
  assert.equal(retryAfter(new Response(null)), undefined);
  assert.equal(of("7"), 7);
  const inTen = of(new Date(Date.now() + 10_000).toUTCString()) ?? -1;
  assert.ok(inTen >= 9 && inTen <= 11, `${inTen}`);
  assert.equal(of(new Date(Date.now() - 60_000).toUTCString()), 0);
  for (const bad of ["-1", "1.5", "soon", "12abc", ""]) assert.equal(of(bad), undefined, bad);
});
