# Fake Google server: fidelity

`src/google.rs` mimics Google Calendar API v3 and Google's OAuth token
endpoint closely enough for the Google adapter's transport tests (K4) and the
crash tests (plan 6.2). This file lists every place where it knowingly
behaves differently from Google's public documentation. Behaviour the
documentation does not settle is listed too, marked *undocumented*. K8
(12. 11. 2026) measured some of them against a real account; those are
marked *verified (K8)*, and its recorded bodies are in
`crates/musubi-google/tests/fixtures/live/` (report:
`docs/research/phase1/live-google.md`).

Sources: the API reference for `calendarList.list`, `events.list`,
`events.get`, `events.watch`, `channels.stop`, the "Synchronize resources
efficiently" and "Push notifications" guides, and the OAuth 2.0
"Using OAuth 2.0 for Web Server Applications" guide.

## Scope

- **One account per server.** The primary calendar is always
  `fake.user@example.com`. Tests with several accounts start several servers.
- **Read, watch and event write endpoints.** `events.insert/patch/delete`
  are modelled (see "Writes (K5)"); no `events.update/move/import`,
  `calendars.*`, `acl.*`, `colors`, `settings` or `freebusy`. Seeding goes
  through the Rust API (`put_event`, `delete_event`, `apply`, `run_script`).
- **Plain HTTP/1.1 on 127.0.0.1**, no TLS, no gzip, no HTTP/2.
- **Dropping `FakeGoogle` does not close open keep-alive connections.** It
  stops accepting new ones and stops sending notifications; a connection a
  client already holds keeps being answered until the client closes it.
- **No permissions model.** A `reader` calendar answers like an `owner` one;
  `accessRole` is only reported.

## Query parameters

- Parameters the fake does not model are rejected with `400 badRequest`
  instead of being honoured: `singleEvents=true`, `q`, `orderBy`,
  `updatedMin`, `iCalUID`, `privateExtendedProperty`,
  `sharedExtendedProperty`, `maxAttendees`, `showHiddenInvitations`,
  `eventTypes`, and `syncToken` on `calendarList.list`. This keeps the
  adapter from relying on behaviour nobody tests.
- `alt`, `prettyPrint`, `fields`, `quotaUser` and `timeZone` are accepted
  and **ignored**. In particular `fields` does not trim the response, and
  `timeZone` does not change the zone of the output.
- `calendarList.list` accepts `showDeleted`, `showHidden` and
  `minAccessRole` but ignores them.
- `events.get` ignores all query parameters.

## Paging and sync tokens

- `maxResults`: the default is 250 and the cap is 2500 for events; the
  default is 100 and the cap is 250 for the calendar list. This matches the
  docs. `Config::max_page_size` lowers the events page further, which Google
  is documented to do at will.
- **Page tokens carry the original query.** Parameters sent next to
  `pageToken` are ignored. Google documents that the same parameters must
  be repeated, but live Google answered `200` to a valid page token sent
  again, with different parameters too (*verified (K8)*).
- **Page tokens never expire.** Google's can (*undocumented* lifetime).
- **Sync tokens expire only when scripted** (`Change::ExpireSyncTokens`).
  Google expires them after an unspecified time, or after ACL and other
  server-side changes.
- **An unreadable sync token, or one for another calendar, answers `410
  fullSyncRequired`**, the same as an expired one; Google answers a bogus
  sync token so (*verified (K8)*). A malformed page token answers `400
  invalid` "Invalid page token value", as Google answers a bogus or
  corrupted one (*verified (K8)*).
- **Delta passes are snapshot-bounded.** An event changed after the first
  page of a delta pass is not served in that pass; it shows up in the next
  delta. Google gives no guarantee either way, so a correct client copes
  with both.
- **The `nextSyncToken` of a full read covers changes from the read's
  start.** A change made during paging can arrive twice: once in the read,
  once in the next delta. This is consistent with Google's documented
  at-least-once delta behaviour.
- `Config::empty_first_page` makes the first response of every pass (full,
  window or delta) an empty page with `nextPageToken`, and
  `Config::empty_page_every = n` adds one after every `n` pages with items,
  so empty pages also appear in the middle of a read. Google returns empty
  pages at arbitrary points; the fake's are at fixed ones.
- **A window read (`timeMin`/`timeMax`) ends with a `nextSyncToken`**, like
  a full read. Whether Google returns one there, and what a delta from it
  covers, is *undocumented*.
- **`calendarList.list` never returns `nextSyncToken`**, on its last page
  either; Google does. The fake also rejects `syncToken` there (above), so
  calendar-list deltas are not modelled. K8 records Google's last page.

## Time windows

- `timeMin` bounds an event's end (exclusive) and `timeMax` bounds its start
  (exclusive). Both must be RFC 3339 timestamps with an offset. This matches
  the docs.
- **Recurring masters are treated as unbounded** (they match any window
  that ends after their first start). Google matches a master only if some
  instance falls in the window, which needs RRULE expansion.
- **All-day dates are read as UTC midnight** for windowing. Google uses the
  calendar's time zone.
- A `dateTime` without an offset is resolved in the event's `timeZone`
  (IANA name, bundled tz database), as Google documents.
- **Every `dateTime` is served in the calendar's offset**, whatever offset it
  was written with: `start`, `end` and `originalStartTime`. The event's zone
  stays in `timeZone`, and `originalStartTime` always carries one (the
  start's, else the calendar's). Live Google does this, cancelled
  occurrences included (*verified (K8)*: an event in `America/New_York` came
  as `…T16:30:00+01:00` on a Prague calendar). A UTC calendar gets `+00:00`;
  whether Google writes `Z` there is *undocumented*. A non-cancelled
  event whose start is not a `date`, a `dateTime` with an offset, or a
  local `dateTime` with a known `timeZone` is a test bug: `put_event` panics.
- A cancelled instance spans one second at its `originalStartTime`.

## Events and deletions

- `etag`, `created` and `updated` come from a logical clock (`Config::epoch`
  plus one millisecond per change), not the wall clock, so they are
  reproducible from the seed. Etags have Google's shape, a quoted decimal
  number, but no relation to Google's values.
- Server-filled defaults: `status`, `htmlLink`, `iCalUID`, `sequence`,
  `creator`, `organizer` (both the account's primary address with
  `self:true` on every calendar), `reminders`, `eventType`. `sequence` never
  increments; Google raises it when a series moves (M1), and musubi does not
  read it. Live Google sends the same `creator`/`organizer` shape and
  `eventType:"default"` for an event without attendees (*verified (K8)*).
- **`visibility` is never filled in**, as live Google leaves it out for the
  default visibility (*verified (K8)*). The adapter maps a missing
  `visibility` to privacy `public`, which is JSCalendar's default, so the
  canonical event omits it too.
- **Deleted events keep only `kind`, `etag`, `id` and `status:"cancelled"`**,
  plus `recurringEventId` and `originalStartTime` for an instance. The docs
  guarantee only `id`. A cancelled occurrence from live Google had exactly
  these fields, with no `start` (*verified (K8)*).
- **Tombstones are kept forever.** Google drops them after an *undocumented*
  time (about 30 days observed), after which a sync token from before the
  deletion must get `410`.
- With `showDeleted=false`, cancelled instances of a series are still
  listed. This matches the documented behaviour for `singleEvents=false`.
- `events.get` returns `200` with `status:"cancelled"` for a deleted event
  and `404 notFound` for an unknown one. Google may also answer `410` for an
  event deleted long ago.
- **Deleting a recurring master cancels its exceptions**, and a delta lists
  them as cancelled instances.
- The events list `description` is always `""` and `updated` is the time of
  the calendar's last change.
- Seeded timed events alternate between `UTC`, `Europe/Prague` and
  `America/New_York`. They are written with that zone's offset, or (every
  tenth) as a local time resolved through `timeZone`, and served in the
  calendar's offset like any other event.

## Push channels

- **`http://` callback addresses are accepted and delivered to.** Google
  requires HTTPS with a valid certificate. Other schemes fail delivery.
- **Deliveries go only to loopback hosts** (`localhost`, `127.0.0.0/8`,
  `[::1]`), so a test can never reach the network. A watch with any other
  address is accepted, but each of its deliveries is recorded as failed
  without connecting. Google delivers to any public HTTPS host.
- Expiration is `min(requested expiration, now + params.ttl or
  default_watch_ttl, now + max_watch_ttl)`. Both default to 604 800 s
  (7 days). Live Google granted exactly 7 days without `expiration`, and the
  full 30 days when asked for now + 30 days (T8, *verified (K8)*), so the
  fake's 7-day cap is stricter than Google; its real maximum is still
  *undocumented*. `channels.stop` answers `204` there.
  Channel expiration uses the wall clock, not the logical clock.
- `type` accepts both `web_hook` and `webhook`. A repeated channel id
  answers `400`.
- Messages: `sync` (number 1) right after the watch, then one `exists` per
  change, **never coalesced, delayed or reordered**. Google may coalesce or
  delay. Messages go to one channel after another, in change order, from a
  single sender.
- **One delivery attempt, no retry.** Google retries some failures with
  exponential backoff. Every attempt is recorded in `FakeGoogle::deliveries`.
- Expired channels are forgotten, as by Google: they leave
  `FakeGoogle::channels`, their id can be reused, and stopping one answers
  `404 notFound`.
- Every watch on one calendar gets the same `resourceId`, and
  `channels.stop` of a channel with the `resourceId` of another watch on the
  same calendar answers `204` and stops it. Stopping an already stopped or
  never created channel id answers `404 notFound`. All three *verified (K9)*
  live on 12. 11. 2026; the engine relies on them to stop a channel whose
  watch reply it lost (plan ch. 9 item 5).
- `channels.stop` with a channel id and a `resourceId` of another calendar
  answers `404 notFound` (*not verified*). Stopping does not need the token.
- Headers sent: `X-Goog-Channel-ID`, `X-Goog-Channel-Token` (when set),
  `X-Goog-Channel-Expiration` (RFC 1123), `X-Goog-Resource-ID`,
  `X-Goog-Resource-URI`, `X-Goog-Resource-State`, `X-Goog-Message-Number`.
  `X-Goog-Changed` is never sent; Calendar does not send it either.
- Removing a calendar drops its channels without a `not_exists` message.

## OAuth token endpoint

- Grants: `refresh_token` and `authorization_code`; anything else answers
  `unsupported_grant_type`. `client_secret` and `scope` are not validated;
  `client_id` is checked only against the authorization code.
- **The consent screen grants at once.** `GET /o/oauth2/v2/auth` answers
  `302` to `redirect_uri?code=…&state=…` without a login or consent page. It
  requires `response_type=code` and PKCE with `code_challenge_method=S256`
  (Google also accepts `plain` and no PKCE) and ignores `scope`,
  `access_type`, `prompt` and `login_hint`. Errors answer the token
  endpoint's JSON `400`; Google shows an HTML error page instead.
- **Authorization codes are spent by their first redemption**, failed ones
  included, and never expire by time (Google: about 10 minutes,
  *undocumented*). A wrong `redirect_uri` answers `redirect_uri_mismatch`, a
  wrong `code_verifier` `invalid_grant`.
- **The `id_token` is not signed** (the signature part is a placeholder).
  Its claims are `iss`, `aud`, `sub` (`Config::subject`), `iat` and `exp`;
  Google adds `azp`, `at_hash`, `email` and more depending on the scopes.
  The response always carries the current `refresh_token`; Google returns
  one only on first consent or with `prompt=consent`.
- **Access tokens never expire by time.** `expires_in` is always `3599`;
  `FakeGoogle::expire_access_tokens` invalidates all of them at once.
- `scope` in the response is always `calendar.readonly`.
- Errors, scripted faults included, use OAuth's shape
  `{"error","error_description"}`. A scripted fault's `reason` (for example
  `rateLimitExceeded`) becomes `error` and its message `error_description`;
  Google's OAuth server uses its own codes for overload, *undocumented*.
- Rotation (`Config::rotate_refresh_tokens`) returns a new `refresh_token`
  and revokes the old one at once. Google rarely rotates and keeps the old
  token valid for a while.

## Errors

- Error bodies use the classic shape `{"error":{"errors":[{"domain",
  "reason","message"}],"code","message"}}`. Google also sends
  `error.status` (for example `UNAUTHENTICATED`) and, for some errors,
  `location`/`locationType` in `errors[0]`. The fake omits them; they are
  the `DOCUMENTED` allow-list in `tests/google_fixtures.rs`.
- Unknown paths and wrong methods answer Google's JSON `404 notFound`. They
  are logged in `FakeGoogle::requests` but skip latency and faults.
- **Requests the HTTP layer cannot parse get axum's plain-text answers**,
  not Google's JSON: a query string that does not decode answers `400`, and
  a token request without `application/x-www-form-urlencoded` answers `415`.
  These are not logged and skip latency and faults. They mean a broken
  client, which Google would also reject.
- Rate limits, backend errors and their `Retry-After` happen **only when
  scripted** with `FakeGoogle::fail`. Organic quotas are not modelled.
- `Config::latency` is added before the fault check, so a scripted error
  is just as slow as a success.

## Quirks

A subscribed public holiday calendar (`accessRole: reader`) put the engine
into a full-read loop against real Google (12. 11. 2026). `FakeGoogle::quirk`
makes one calendar behave in each of the suspected ways. K8 recorded what
`en-gb.czech#holiday@group.v.calendar.google.com` actually does:

- `Quirk::RefuseWatch`: `events.watch` answers `400 push
  pushNotSupportedForRequestedResource`. *Verified (K8)*, status and reason,
  on the holiday calendar.
- `Quirk::ExpireEverySyncToken`: every `syncToken` answers `410
  fullSyncRequired`, even the one the full read just returned. *Verified
  (K8)*: the holiday calendar's full read (209 items) ends with a
  `nextSyncToken`, and that token answers `410` at once.
- `Quirk::NoSyncToken`: the last page of a read has no `nextSyncToken`. Not
  seen in K8: the holiday calendar sends one. Kept so the adapter's
  full-read-only cursor stays tested.
- `Quirk::RejectPageTokens`: every `pageToken` of `events.list` answers
  `400 invalid`, as Google answers a bogus one (*verified (K8)*). Google was
  not seen rejecting a valid token; the quirk tests the adapter's bounded
  restart.

## Tasks API and People API (K6)

`src/google/tasks.rs` and `src/google/people.rs` add Google Tasks API v1
(`tasklists.list`, `tasks.list`, `tasks.get`) and People API v1
(`people.connections.list`, `people.get`). Shapes follow T10's live
recordings in `musubi-google/tests/fixtures/live/t10/`;
`tests/google_server.rs` compares the fake with them (keys and value types,
error reasons). What T10 did not record follows the API reference and the
People "sync" guide and is marked below.

- **Read endpoints, plus the writes of "Writes (K5)".** Seeding goes
  through the Rust API:
  `put_task_list`, `put_task`, `delete_task`, `put_contact`,
  `seed_contacts`, `delete_contact`, `expire_people_sync_tokens`, and
  `advance`, which moves the logical clock so that `updatedMin` filters.
- `tasklists.list`: `maxResults` defaults to 1000, which is also the cap. The
  page token is an index into the lists. A list's `updated` moves when a task
  is inserted, not when one is renamed (T10), so it is no cheap change check.
  It also changed over the delete, complete and clear steps, but T10 cannot
  say which one moved it; the fake moves it only on insert.
- `tasks.list`:
  - Defaults: `showCompleted=true`, `showDeleted=false`, `showHidden=false`,
    `showAssigned=false`.
  - `maxResults` is capped at 100.
  - `updatedMin` keeps tasks with `updated >= updatedMin`. Deleted and hidden
    tasks come back only with `showDeleted=true` and `showHidden=true`, with
    `updatedMin` too (T10). A future `updatedMin` answers `items: []`.
  - Order is by id, not `position`.
  - A page token is bound to the list and the filters that issued it. Any
    other token answers the same `400 invalid` as a bogus Calendar page token.
    *Undocumented*: Google's answer to a stale or foreign Tasks page token.
  - `completedMin/Max` and `dueMin/Max` are rejected with `400`.
  - A task with `assignmentInfo` (assigned from Docs or Chat) is listed only
    with `showAssigned=true`, as documented; T10 recorded no assigned task.
- `tasks.get` returns a deleted task too, with `deleted: true` (*undocumented*).
- Task fields set by the fake: `kind`, `etag`, `updated` (the logical clock),
  `selfLink`, `webViewLink`, `position`, `status`, `links`, and `completed`
  (defaults to `updated`) on a completed task. `put_task` with the `id` of a
  task in the list replaces it; any other `id` is ignored, as live
  `tasks.insert` ignores a client id (T10). A deletion sets `deleted: true`
  and a new `etag`/`updated` and keeps `status` (T10). Tasks never expire out
  of `showDeleted`.
- `people.connections.list`:
  - `personFields` is required: `400` without it.
  - `pageSize` 1–1000, default 100.
  - Every page must repeat every parameter; a page token from other parameters
    answers `400 invalid`.
  - The response carries only the requested fields plus `resourceName` and
    `etag`. A tombstone in a delta has only `resourceName`, `etag` and
    `metadata` (one source with `updateTime` `1970-01-01T00:00:00Z`,
    `deleted: true`, `objectType`), regardless of the mask (T10).
  - `totalPeople` and `totalItems` count what the pass lists: live contacts in
    a full read, changes in a delta (T10 saw `1` for a delta with one
    deletion). An empty `connections` and zero totals are left out, so a
    delta without changes is only `{nextSyncToken}` (T10).
  - With `requestSyncToken=true`, the last page carries `nextSyncToken`.
  - A delta returns every contact changed since the token, deletions included.
  - A token can be used again and accepts other `personFields` (T10).
  - A token the server cannot read answers `400 INVALID_ARGUMENT` with
    `message: "Request contains an invalid argument."` and no `details` (T10).
- **Expired sync token:** `400` with `error.status: FAILED_PRECONDITION` and
  `ErrorInfo.reason: EXPIRED_SYNC_TOKEN`, in the AIP-193 error shape (`code`,
  `message`, `status`, `details[]`, no `errors[]`). *Unverified until K10*:
  the live shape, and whether Google answers `400` or `410`. `Fault { status: 410, ..Fault::expired_sync_token() }`
  covers the other case. Google expires tokens after seven days; the fake
  expires them only through `expire_people_sync_tokens`.
- `people.get` answers `404` for a deleted or unknown contact.
- Resource names are `people/c<number>`. The `etag` starts with `%Eg`, and
  `metadata.sources[]` holds one `CONTACT` source with `updateTime`.
- **Scope errors (T10):** both APIs answer an ungranted scope with the
  AIP-193 `403 PERMISSION_DENIED` and `ErrorInfo.reason:
  ACCESS_TOKEN_SCOPE_INSUFFICIENT`; Tasks also sends `errors[].reason:
  insufficientPermissions`. `Fault::insufficient_permissions()` is the Tasks
  shape, `Fault::scope_insufficient()` the People one. A project without the
  API enabled gets `ErrorInfo.reason: SERVICE_DISABLED`, from Tasks also with
  `errors[].reason: accessNotConfigured`: `Fault::tasks_api_disabled()` and
  `Fault::api_disabled()` (People). `Fault::legacy` adds the `errors[]` entry
  to an AIP-193 fault. The adapter treats both like a missing scope. Without a
  scripted fault every scope is granted: the token endpoint reports
  `calendar.readonly`, `tasks.readonly` and `contacts.readonly`.

## Writes (K5)

`src/google/write.rs` adds Calendar `events.insert`, `events.patch` and
`events.delete`, Tasks `tasks.insert`, `tasks.patch` and `tasks.delete`, and
People `people:createContact`, `people/{id}:updateContact` and
`people/{id}:deleteContact`. Error bodies are T13's live ones
(`musubi-google/tests/fixtures/live/t13/`, report
`docs/research/phase3/live-t13.md`); `tests/google_server.rs`
(`write_errors_match_recorded_t13_bodies`) compares them.

- **Preconditions** *verified (T13)*: a stale `If-Match` on `patch` answers
  `412` with `reason failedPrecondition` and `status FAILED_PRECONDITION`, on
  `delete` `412` with `reason conditionNotMet`, `location If-Match`,
  `locationType header` and no `status`, for Calendar and Tasks alike.
  `If-Match: *` and a missing `If-Match` always pass (*undocumented*).
- **Calendar insert** *verified (T13)*: a client `id` must be base32hex
  (`a-v0-9`), 5–1024 characters, else `400 invalid`. An `id` held by any
  event, a `cancelled` tombstone included, answers `409 duplicate` "The
  requested identifier already exists.". `sendUpdates` accepts `all`,
  `externalOnly` and `none` and is logged in `requests()`; the fake sends no
  invitations. *Deliberate difference:* `none` on an event with attendees
  (insert, patch or delete) answers `400`, which Google does not: musubi
  never writes such an event silently (plan 5.5).
- **Instances** of a series are answered for a plain `FREQ=DAILY` or
  `FREQ=WEEKLY` rule with `INTERVAL`, `COUNT` and `UNTIL` only, with `RDATE`
  and `EXDATE` lines beside it. Any other rule panics in the handler, and the
  test fails at its next use of the fake.
- **A series and its occurrences share one etag**, and a write of either
  changes it for all; a delta then lists the series and the written
  occurrence (*verified*, E1 to E4 of `docs/research/google-series-move.md`).
- **A change of `start`, `end` or `recurrence` keeps an exception** while its
  original start is still an occurrence of the series, and drops it
  otherwise: its id answers `events.get` as `cancelled` with its last content,
  without `recurringEventId` and `originalStartTime` (*verified*, M1 to M10
  there). *Undocumented and not measured:* what a delta lists. The fake lists
  the dropped ones as deleted events, or with
  `Quirk::DroppedExceptionsUnlisted` not at all.
- **Calendar patch** is a JSON Merge Patch (RFC 7386): objects merge, `null`
  removes, arrays replace. The response is the stored event with its new
  `etag`. A missing event is `404`. A patch that moves `start` or `end` sets
  every attendee's `responseStatus` but the organizer's to `needsAction`
  (*verified (T9)*, `docs/research/phase3/live-t9.md`). The fake applies
  every reply a patch writes; whose reply a client may write is musubi's
  check (plan 5.5).
- **Calendar delete** keeps a `cancelled` tombstone with the same id
  (*verified (T13)*); deleting it again is `410 deleted`. The fake does not
  model `calendars.delete`'s ~26 s of eventual consistency.
- **Tasks insert** ignores a client `id` (T10); `patch` merges like Calendar;
  `delete` answers `204`, and a later `get` still returns the task with
  `deleted: true`.
- **People createContact** stores the body (`clientData` included) and
  answers the full person, masked by `personFields` when given. The contact
  is listed at once; live Google listed it after 0.1 s (T13), the documented
  delay is up to minutes.
- **People updateContact** *verified (T13)*: the body's `etag` decides:
  missing `400 INVALID_ARGUMENT`, stale `400 FAILED_PRECONDITION`, both
  without `errors[]`. Each field named in `updatePersonFields` is replaced
  whole; an absent or empty one is removed. The fake does not check that
  only updatable fields are named.
- **People deleteContact** answers `200 {}`; a missing contact `404
  NOT_FOUND` without T13's `details`. It takes no etag.
- **Lost answers**: `lose_answers(endpoint, n)` commits the next `n` writes
  to `endpoint` and then drops the connection without an answer, as a
  timeout after the server stored the write. `garble_answers(endpoint, n)`
  commits and answers `200` with a body that is not JSON. `fail` faults
  still answer before anything is stored.
- **Concurrency probes**: `hold`/`release` keep every request waiting
  before its answer; `reached(n)` waits until `n` requests wait (in the
  latency or held) and `max_in_flight()` is the most that ever waited at
  once.
- **Write scopes are not modelled**: any valid access token may write;
  `calendar.app.created`'s limit to app-created calendars (T13) is not
  checked. A missing scope comes from `fail` with
  `Fault::insufficient_permissions` or `Fault::scope_insufficient`.

# Fake DAV server: fidelity

`src/dav.rs` (plan 8.2) mimics a CalDAV and CardDAV server (RFC 4918, 4791,
6352, 6578, 6764) closely enough for the DAV adapter (K4, K7) and the
conformance runner. This section lists where it knowingly differs from the
RFCs or from real servers. `tests/dav_server.rs` pins every response shape
listed here.

- **Writes are `PUT` and `DELETE` of objects only** (K6). `MKCOL`,
  `PROPPATCH`, `MOVE` and the rest answer `405`; collections change through
  the Rust API (`add_collection`, …). Profile `generic` follows RFC 7232:
  `If-None-Match: *` on an existing object and a failed `If-Match` (ETag or
  `*`) answer `412`. A `PUT` answers `201` or `204` with an `ETag` and no
  body, and stores the body byte for byte; a body without `BEGIN:VCALENDAR`
  / `BEGIN:VCARD` is `415`, a missing collection `409` (RFC 4918 9.7.1), the
  inbox `403`. A `DELETE` of a missing object is `404`. Real servers differ
  in how they check content (UID clashes, `valid-calendar-data`); the fake
  checks none of it. `Fault::TimeoutAfterCommit` commits a write and drops
  the connection without an answer.
- **Every host serves the whole tree.** The partition and CardDAV hosts are
  separate listeners over one state. Only the principal's home sets differ
  per host, and the outside host always answers `404` (it only logs the
  request). A real iCloud partition serves only its own homes.
- **`allprop` is a subset:** `resourcetype`, `displayname`, `getetag` and
  `getcontenttype` (where the resource has them). `propname` is answered like
  `allprop`. Unknown properties in `D:prop` go to a `404` propstat, as RFC
  4918 says.
- **Hrefs are percent-encoded** like Radicale 3.9.0 encodes them: every byte
  except unreserved characters and `/` (`a@b c.ics` → `a%40b%20c.ics`).
  Request paths and request hrefs are decoded, so encoded and unencoded
  hrefs both work in a multiget. Other servers may leave `@` or other
  sub-delimiters unencoded.
- **Sync tokens** are `http://musubi.test/sync{collection path}{n}`, where `n`
  is a server-wide change counter, not a per-collection one: a change in
  another collection moves every collection's current token. A token is valid while `n` is not older
  than the last `expire_sync_tokens`. Expired, foreign and malformed tokens
  answer `403` with `D:valid-sync-token` (RFC 6578 3.2), or `412` on an icloud
  address book. A request with a
  Depth other than `0`, or without `D:sync-level`, answers `400`. Some servers answer
  `409` instead; `Fault::InvalidSyncToken { status: 409 }` covers that.
- **Truncation (RFC 6578 3.6)** ends the multistatus with a `507` response
  for the collection's href and a token that continues the delta. A client
  `DAV:limit` truncates the same way (3.7).
- **`Quirk::NoSync`** drops `D:sync-token` and `sync-collection` from
  `supported-report-set`, and the report answers `403` with
  `D:supported-report`. Servers without sync differ in how they answer here;
  the adapter must take its cue from `supported-report-set`, not from the
  error.
- **`calendar-query` is a small subset:** one comp-filter (`VEVENT` or
  `VTODO`) under `VCALENDAR`, optionally with a `time-range`. Overlap follows
  RFC 4791 9.9, but a recurring object matches every range from its start
  on. A `TZID` is resolved as an IANA name. Which zone a server reads a date
  or a floating time in is not modelled: RFC 4791 leaves it to
  `calendar-timezone` or the server, and there is no recording of iCloud's
  answer. An item for which it would decide the answer (at most 14 h
  from an edge of the range) panics. A time or duration the fake cannot resolve, a custom `TZID`
  included, panics; a range bound that is not a UTC date-time answers `400`.
  Property and text filters are ignored.
- **ETags** are `"e{n}"` per object version; `Quirk::WeakEtag` makes them
  `W/"e{n}"`, and `Quirk::NoEtag` leaves them out of `PROPFIND`, `REPORT` and
  `GET`.
- **Profile `icloud`** follows T11 (`docs/research/phase2/live-icloud.md`,
  fixtures in `fixtures/dav/icloud-t11/`):
  - Home sets are absolute URLs on the partition hosts. The CalDAV entry's
    principal reports only `calendar-home-set` and the CardDAV entry's only
    `addressbook-home-set`. The calendar home has a `CS:notification`
    collection.
  - `current-user-privilege-set` is T11's: calendars `read`, `write`,
    `write-content`, `write-properties`, `bind`, `unbind`, `read-free-busy`;
    notifications `read`, `unbind`; address books `read`, `write`, `bind`,
    `read-acl` (each plus `read-current-user-privilege-set`).
    `supported-address-data` is a `404`. `put` of a vCard that is not 3.0
    panics: the fixture is wrong, not the adapter.
  - An initial `sync-collection` lists the collection itself with `200` and a
    `getetag`, calendars with the trailing slash, address books without it.
    A bad token is `412` with `D:valid-sync-token` on address books and
    `403` on calendars. An `addressbook-multiget` naming the collection
    answers `400` for the whole request (one T11 sample).
  - Differs from iCloud: paths are the fake's (`/principals/alice/`, not
    `/DSID/principal/`), the hosts are `http://127.0.0.1`, so no home set
    carries an explicit `:443`, and well-known answers `301` to `/` (T11 did
    not try it; iCloud's root answers `current-user-principal` directly,
    which the fake's root does too). Report sets match T11 (no
    `addressbook-query`); a calendar's components come from the seed, so the
    fixture decides whether VEVENT and VTODO are split as on iCloud.
  - Writes follow T14 (`docs/research/phase3/live-t14.md`): calendars ignore
    `If-None-Match: *` and `If-Match: *`; address books answer
    `If-None-Match: *` on an existing card `403` and `If-Match: *` `412` or
    `404`. An ETag in `If-Match` holds on `PUT` everywhere and on calendar
    `DELETE`; a card `DELETE` ignores it and answers `204` even for a
    missing card. A stale card `PUT` is `412` with the body `Persist Error`,
    a new card `201` with `Created`. A calendar `PUT` replaces every
    `VTIMEZONE` without `X-LIC-LOCATION` by a longer one with it (one extra
    LMT `STANDARD` at the zone's first `TZOFFSETFROM`, not iCloud's full
    history) moved to the end; the ETag is
    the rewritten body's. `MKCOL` is `405`, not T14's `403`.
  - Not measured by T11 or T14, so the fake keeps its usual behaviour:
    `multiget` size limits, `507` truncation, deltas after a change.
- **Plain HTTP/1.1 on 127.0.0.1**, Basic auth only, no TLS, no gzip.
