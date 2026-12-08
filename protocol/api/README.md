# Vesta API v1

The Host serves one canonical API under `/v1`. Host-wide resources use `/v1/host`,
managed servers use `/v1/servers`, and first-run setup uses `/v1/setup`. Discovery
at `GET /v1/host/discovery` returns `contractId: "vesta-api-v1"` alongside the
Host identity. Use advertised capabilities for features that are still rolling
out. When a route is retired, document its replacement and serve `410 Gone`
with problem code `legacy_endpoint_removed` during the transition.

- Success responses are bare camelCase JSON. Lists have `items` and an opaque
  `next` cursor, null on the final page.
- Errors use RFC 9457 `application/problem+json`. They carry `type`, `title`,
  `status`, `code` and `requestId`. Branch on `code` and log `requestId`
  for support. Vesta problem IDs use `urn:vesta:problem:<code>`.
- Unsupported methods on known resources return `405` with `Allow`.
  Reads can return a strong `ETag` and honor `If-None-Match` with `304`
  after authorization. For writes requiring `If-Match`, check the validator
  under the mutation lock. A missing header returns `428`, a mismatch `412`.
- Retryable commands take an `Idempotency-Key` header scoped to the actor,
  target and intent. The same key and input return the original receipt.
  A different input with that key returns `409`. Long-running work returns
  `202` with a link to its operation. Cancellation is a separate POST.
- The UI asks for confirmation when needed. The API enforces permissions,
  preconditions, soft deletion with undo, and auditing. Purge targets a
  particular removal. Ownership changes keep device-key proof.

## Server reads

Both reads require a Host session bearer. They accept no body or query
parameters and run in the read pool during updates. The Host advertises
`server-reads-v1` in `GET /v1/host`.

### GET /v1/servers

Returns `200 {"items":[...],"next":null}`. Only servers visible to the
caller appear. Each card carries `serverId`, `name`, `role`, `gamePort`,
registry `state`, `enabled`, `authRevision`, `minecraftVersion`, `software` (`kind`
and `version`), and `iconEtag`, `gameIconEtag`, `iconSource`. Icon
validators reflect the Host's latest sample. `lifecycle` is the latest
public game state or null. `players` contains `online` and `max`. Counts
are null when unknown or when the caller lacks `status.view`. Zero is
an observed count. The transitional `GET /v1/host/servers` keeps its
existing `servers` and `nextCursor` fields.

### GET /v1/servers/{id}

Returns `200` with `serverId`, `name`, the caller's `role`, `principalId`,
effective `capabilities`, public `lifecycle`, and `players` as above.
Returns `404 server_not_found` when the server is missing or inaccessible.

- `public.info` allows `gamePort` and an explicit `joinAddress` when
  configured. Otherwise both are null. Clients may combine their Host
  address with a visible port.
- `status.view` allows `status` with process state, readiness, generation,
  uptime and bounded diagnostics. It also allows `agentVersion`,
  `minecraftVersion` and `packVersion`. Runtime facts can be null.
- `backups.view` or `backups.configure` allows `backupsConfigured`, a
  boolean for whether a profile exists, or null when unknown.
- A pack access, download or edit grant allows `pack.available`, which
  reports whether there is an offered pack source. Only pack editors
  see `pack.mode`. This read does not prepare an artifact.

Content inventory, pack drafts, history and backup rows have their own reads.

## Server settings, power and operations

The Host advertises `server-settings-v1`, `server-power-v1` and
`server-operations-v1` in `GET /v1/host`. The old `manage/enabled`,
`manage/startup`, `manage/default-access`, `manage/lifecycle/*` and
`manage/operations` routes stay until older launchers are retired.
Native errors are problem details. A refusal may carry a `reason`
extension (for example `actor_mismatch`) and update refusals keep their
`targetVersion` and `blockers`. A missing or inaccessible server is
`404 server_not_found`.

### PATCH /v1/servers/{id}

Edits the Host-held settings. `GET /v1/servers/{id}` returns them as
`settings`. `enabled` is visible to every member. `startup`
(`onAgentStart`: `restorePrevious`, `stayStopped`, `sleep` or `start`;
`startDelaySeconds` 0 to 3600) needs `status.view`. `defaultAccess`
(`defaultRoleId`, `visibility`: `private` or `public`) is visible to owners
and access-source managers. `settings.revision` is a strong validator
over what the caller can see.

- `If-Match: <settings.revision>` is required. Missing returns
  `428 precondition_required`, stale returns `412 precondition_failed`.
  The check runs under the Host's server admission lock, and the write
  also requires the Host state it was checked against.
- Missing members stay unchanged. `null` is refused, except
  `defaultAccess.defaultRoleId: null`, which removes the default role.
  Unknown members, empty objects and an empty body are
  `400 invalid_request`.
- `startup` and `defaultAccess` apply in one transaction. Each keeps its
  own permission (`config.edit` plus the matching lifecycle capability for
  startup; Host owner or access-source manager for default access, owner
  for visibility). If either is refused, neither applies.
- `enabled` starts or stops the server's worker, which no transaction
  covers. It must be sent alone (otherwise `400 settings_not_atomic`). It
  needs `lifecycle.enable`, is refused with `409 host_update_preparing`
  while an update prepares, and keeps the old route's busy codes.
- Success returns `200` with the new `settings` representation and its
  `ETag`.

### POST /v1/servers/{id}/power

Body: `{"action": ..., "expectedGeneration"?: "<hex>"}` with unknown
members refused. An `Idempotency-Key` header is required
(`400 idempotency_key_required`). The key is scoped to the caller's
device and this server across all actions. The same key and body return
the original operation, and another body with that key returns
`409 idempotency_conflict`.

| action | generation | capability | notes |
|---|---|---|---|
| `start` | none | `lifecycle.start` | `409 lifecycle_state_conflict` while sleeping (use `wake`) |
| `wake` | none | `lifecycle.start` | `409 lifecycle_state_conflict` unless sleeping |
| `stop` | required for a running game; none stops a sleeping server | `lifecycle.stop` | |
| `sleep` | required | `lifecycle.stop` | `409 sleep_listener_not_configured` without a sleep listener |
| `restart` | required | `lifecycle.restart` | |
| `forceStop` | required | `lifecycle.force_kill` | destructive: audited as `lifecycle.kill` before it runs |

A generation that does not name the running game, or a start while one
runs, is `412 precondition_failed`. Accepted actions return `202` with
`operationId`, `kind`, `state`, `progressPercent`, `cancelRequested`,
timestamps, `links.self` and a matching `Location`. Power is fenced while
an update prepares.

`forceStop` is one request. There is no acknowledgement string or
confirmation token on the wire. The Host admits the force stop, then
issues and consumes the runtime's confirmation itself. Admission and both
confirmation steps check the live generation in the runtime's
transaction, so a game that restarted since the caller read its
generation is not stopped.

### Operations

- `GET /v1/servers/{id}/operations` lists `{items, next}` in admission
  order. Query: `state` (`active`, `finished`, or one state such as
  `running`), `kind` (`lifecycle.start`, `lifecycle.wake`,
  `lifecycle.stop`, `lifecycle.sleep`, `lifecycle.restart`,
  `lifecycle.kill`, `console.command`, `players.moderate`, `other`),
  `actor=me`, `limit` (1 to 100, default 50) and `cursor`. Each parameter
  appears at most once. Filters apply before the page limit.
- `GET /v1/servers/{id}/operations/{opId}` returns one operation, or
  `404 operation_not_found`.
- `POST /v1/servers/{id}/operations/{opId}/cancel` asks it to stop. Only
  the caller who started the operation may cancel it. Returns `202` while
  it stops and `200` when there was nothing left to stop, with the
  operation. Cancelling is allowed while an update prepares.

Reads need `tasks.view`. An operation has `operationId`, `kind`, `state`,
`progressPercent`, `cancelRequested`, `cancellable` (a hint, since cancel
rechecks), timestamps, `actor`, `summary` (redacted as for the old
route), `summaryPurged`, `outcome` and `links.self`. Progress changes on
every read, so these reads carry no ETag. This is a read model over the
server's operations journal. Software, backup, content and automation jobs
keep their own routes for now.
