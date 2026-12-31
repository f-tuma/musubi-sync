# musubi-syncd TypeScript client

A typed client for the musubi-syncd HTTP API. It is not published; use it
from this repository.

The types in `src/schema.ts` are generated from
[`crates/musubi-syncd/openapi.yaml`](../../crates/musubi-syncd/openapi.yaml)
by [openapi-typescript](https://openapi-ts.dev) and never edited by hand.
Requests go through [openapi-fetch](https://openapi-ts.dev/openapi-fetch/),
a thin layer over `fetch` that is the only runtime dependency (about 6 KB).
`src/index.ts` adds the bearer credential, the change stream and
`Retry-After`. Node 20 or newer, or any runtime with `fetch` and
`TextDecoderStream`.

```ts
import { createMusubi, retryAfter, StreamError } from "./clients/typescript/src/index.js";

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const musubi = createMusubi({ baseUrl: "https://sync.example.org", credential: process.env.MUSUBI_KEY! });

const { data, error, response } = await musubi.POST("/v1/mutations", {
  params: { header: { "Idempotency-Key": crypto.randomUUID() }, query: { wait: "primary" } },
  body: { op: "update", kind: "event", entity, base_rev: rev, patch: { title: "Moved" } },
});
if (error?.error === "stale_revision") console.log("read again at revision", error.current);
if (response.status === 503) console.log("retry in", retryAfter(response), "s");

// The stream ends when the node closes it (token expiry, a revoked key, a
// stop) and throws when the connection is cut: both mean reconnect from `last`.
for (;;) {
  try {
    for await (const { cursor } of musubi.stream({ query: { since: last } })) {
      // GET /v1/changes?since=<last> says what changed; then last = cursor.
    }
  } catch (e) {
    if (e instanceof StreamError && e.status === 401) throw e; // a new credential is needed
    await sleep(((e instanceof StreamError && e.retryAfter) || 1) * 1000);
  }
}
```

An unknown `error` code is possible from a newer node; handle it by the
HTTP status.

Every path, parameter, body and answer, errors included, is typed by its
status: `error` is the `Error` body of the statuses the operation lists.

## Working on it

```sh
npm ci
npm run generate   # after a change to openapi.yaml; commit src/schema.ts
npm run verify     # fails when src/schema.ts differs from what openapi.yaml gives
cargo build -p musubi-syncd -p musubi-testkit --bin musubi-syncd --bin client_fixture
npm test           # type-checks, then runs the test against a real node
```

The test (`test/syncd.test.ts`) starts musubi-syncd with a fake DAV server.
It connects an account and then creates, edits, conflicts, re-reads and
disconnects. `scripts/ci.sh` runs `verify` in every mode and the test in
`--full`.
