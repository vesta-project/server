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
