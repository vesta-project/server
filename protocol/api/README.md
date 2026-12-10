# Vesta API v1

The Host serves one canonical API under `/v1`. Host-wide resources use `/v1/host`,
managed servers use `/v1/servers`, and first-run setup uses `/v1/setup`. Discovery
at `GET /v1/host/discovery` returns `contractId: "vesta-api-v1"` alongside the
Host identity. Use advertised capabilities for features that are still rolling
out. When a route is retired, document its replacement and serve `410 Gone`
with problem code `legacy_endpoint_removed`.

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
an observed count. The old `GET /v1/host/servers` is retired (`410 legacy_endpoint_removed`).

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
`server-operations-v1` in `GET /v1/host`. The old `manage/lifecycle/*`
and `manage/operations` routes answer `410 legacy_endpoint_removed`. The
Host still answers the old `manage/enabled`, `manage/startup` and
`manage/default-access` routes.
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
  `actor=me`, `order` (`oldest`, the default, or `newest`), `limit` (1 to
  100, default 50) and `cursor`. Each parameter appears at most once.
  Filters apply before the page limit. With `kind=backup` (or one backup
  kind, below) the list is the server's backup jobs instead, which need
  `backups.view`; the unfiltered list stays the journal.
- `GET /v1/servers/{id}/operations/{opId}` returns one operation, or
  `404 operation_not_found`.
- `POST /v1/servers/{id}/operations/{opId}/cancel` asks it to stop. Only
  the caller who started the operation may cancel it. Returns `202` while
  it stops and `200` when there was nothing left to stop, with the
  operation. Cancelling is allowed while an update prepares.
- `POST /v1/servers/{id}/operations/{opId}/resolve` `{choice}` settles an
  operation in `recovery_required` (see Backups). Needs an
  `Idempotency-Key`; `409 operation_not_recoverable` otherwise.

Reads need `tasks.view`. An operation has `operationId`, `kind`, `state`,
`progressPercent`, `cancelRequested`, `cancellable` (a hint, since cancel
rechecks), timestamps, `actor`, `summary` (redacted as for the old
route), `summaryPurged`, `outcome` and `links.self`. Progress changes on
every read, so these reads carry no ETag. This is a read model over the
server's operations journal, plus backup jobs as `backup-<jobId>` and
software jobs as `software-<jobId>` (see Server software), and resource
pack builds and activations (see Server resource packs). Content and
automation jobs keep their own routes for now.

## Server files, trash and uploads

The Host advertises `server-files-v1` in `GET /v1/host`. The old
`manage/files*`, `manage/trash*` and `manage/files/uploads*` routes
answer `410 legacy_endpoint_removed`. File append streaming uses `GET
files/follow?path=&cursor=` (see Per-server streams).

A file is named by one `path` query parameter, a root-relative path with
`/` separators, percent-encoded once (`?path=config%2Fexample.toml`).
It is decoded once, a repeated parameter is `400`, and it is parsed with
the same `RelativePath` rules as before. The file layer keeps the root
containment, link and protected-path checks. Every parameter appears at
most once and unknown parameters are `400`. Capabilities are those of
the old routes (`files.list`, `files.read`, `files.create`,
`files.overwrite`, `files.mkdir`, `files.rename`, `files.delete`).
Reads run in the read pool. Every change is refused with
`409 host_update_preparing` while an update prepares.

Changes need an `Idempotency-Key` header (16 to 128 visible ASCII
characters) scoped to the caller's device, this server and the route's
intent (`400 idempotency_key_required`). Chunk uploads and upload
cancellation do not; the upload id makes them repeatable. A replay with
the same key and input returns the first result; another input with that
key is `409 idempotency_conflict`.

### Reading

- `GET files?path=&cursor=&limit=` lists a folder (no `path`, or an empty
  one, is the server root): `{path, type:"folder", items, next}`. Items
  carry `name`, `path`, `type` (`file` or `folder`), `size` (files),
  `modifiedAtMs` and `protected` (a Minecraft admission or properties
  document at the root, which the launcher warns about when editing).
  `limit` is 1 to 100, default 50. A cursor is bound to the server, the
  caller's device, the folder and the listing's exact contents. When
  entries change between pages, the next page is `409 cursor_stale` and
  the client starts again. The reply has a strong `ETag`. When `path`
  names a file, the reply is its metadata: `{name, path, type:"file",
  size, protected}`.
- `GET files/content?path=` returns the bytes.
  - A file up to 1 MiB is returned whole with `ETag: "<sha256>"`, the
    validator writes take, `X-Vesta-Sha256` (the same hash, so a client
    can tell it from a streamed read) and `X-Vesta-Encoding`. `If-None-Match` with
    that tag returns `304`.
  - A larger file, or `decompress=1` for a gzip log, is streamed whole
    with an opaque `ETag`.
  - `Range: bytes=N-` resumes a streamed read. With a matching `If-Range`
    it returns `206`, otherwise the whole file again. A closed range
    (`bytes=a-b`, at most 4 MiB) returns that part.
  - `lines=N` returns a JSON page of whole lines instead of bytes:
    `{bytesBase64, encoding, startByte, endByte, nextByte, prevByte,
    size, etag}`. It reads from the end by default, or from `fromByte`
    in `direction` (`forward` or `backward`). This replaces
    `files/tail` and `files/lines`.
- `GET files/preview?path=` returns a bounded image preview, or
  `415 unsupported_media_type`.

There is no folder download (`files/archive`): the old API has none.

### Changing

- `PUT files/content?path=` writes the body (up to 4 MiB; use an upload
  for more). `If-None-Match: *` creates a file and `If-Match: "<sha256>"`
  replaces exactly that version. One of them is required
  (`428 precondition_required`). A stale validator is
  `412 precondition_failed` with `currentSha256`. Returns
  `{path, sha256, size, trashId}` and the new `ETag`. `trashId` is the
  recoverable copy of replaced bytes. Raw edits of the admission and
  properties documents (`ops.json`, `whitelist.json`,
  `banned-players.json`, `banned-ips.json`, `server.properties`) take
  `If-Match`, need `config.edit`, are validated and audited as before,
  apply in this one request and add `restartNeeded: true`. There is no
  confirmation token.
- `PUT files/content?path=&uploadId=` with an empty body commits a
  finished upload. Its path and precondition must be the ones the upload
  declared (`409 upload_mismatch`). A short or mismatched upload is
  `409 upload_incomplete`.
- `POST files` `{path, type:"folder"}` creates a folder: `201`.
- `PATCH files?path=` `{path}` moves or renames a file, with
  `If-Match: "<sha256>"`. Returns the new location and validator.
- `DELETE files?path=` moves a file (`If-Match` required) or, with
  `recursive=true`, a folder to the trash: `{path, trashId}`.
  `DELETE files` with `{items:[{path, sha256?, recursive?}]}` (1 to 100
  items, `sha256` for files, `recursive: true` for folders) moves them in
  one batch with one receipt: `{batchId, items:[{path, trashId, error}]}`.
  Items fail independently; the batch is not atomic. Deletes are audited
  as `files.delete`.

### Trash

- `GET trash?cursor=&limit=` lists the caller's trashed copies, oldest
  first, paged as above: `{id, path, type, sha256, size, trashedAtMs,
  expiresAtMs, batchId}`. Copies expire by the Host's trash policy.
- `POST trash/{id}/restore` puts a copy back at its old path. Returns
  `{id, sha256, size}`. `404 trash_entry_not_found` when it is gone.
  Something now at that path is `409 restore_target_exists`. Restoring an
  admission document stays refused.
- `DELETE trash/{id}` removes a copy for good: `204`. It needs
  `files.delete` on the original path, is audited as `files.trash.purge`
  and is the only irreversible file call. A copy held by an unfinished
  change is `409 recovery_required`.

### Uploads

One mechanism stages large bodies in a Host-private file. It serves file
writes (`purpose: "file"`, below), the pack draft (`packDraftFile` and
`packArchive`, see Pack uploads) and the hosted resource pack
(`resourcePack`, see Resource pack uploads). File uploads keep the limits of the old
file uploads: 1 MiB chunks, 256 MiB per file, the per-device, global and
staged-byte reservations, and a fixed expiry that chunks do not extend.

- `POST uploads` `{purpose:"file", path, size, sha256, expectedSha256?}`
  reserves an upload for the file it will write. Without `expectedSha256`
  it can only create a file. The caller needs `files.create` (or
  `files.overwrite` with `expectedSha256`) on that path now, and again at
  every chunk and at the commit. Returns `201` with `{uploadId, purpose,
  path, size, received, chunkSize, expiresAt}` (ms) and `Location`.
  An unknown purpose is `400 upload_purpose_unsupported`.
- `PUT uploads/{uploadId}` with `Content-Range: bytes a-b/size` stages
  one chunk of at most `chunkSize` bytes at offset `a`. `size` must be
  the declared size. Bytes already staged may be sent again when they
  match, so a client resumes from `received` or simply resends its last
  chunk. A gap or different bytes are `409 upload_offset_conflict`.
  Returns the upload.
- `GET uploads/{uploadId}` returns the upload, so a client can resume.
- `DELETE uploads/{uploadId}` discards it: `204`.
- Uploads belong to the caller's device. Another caller's id is
  `404 upload_not_found`.

Later slices move the remaining upload paths onto this one. Each adds a
`purpose` and keeps its own staging and checks behind it:

- `serverCreate` on `POST /v1/host/uploads` (before a server exists),
  replacing the single streamed `POST /v1/host/creates/uploads` (up to
  2 GiB, owner only). Chunks keep that cap and stream to the same private
  file. `POST /v1/servers` with `source: upload` takes `uploadId`.

`POST uploads` dispatches on `purpose` to that consumer's reservation, and
`PUT`, `GET` and `DELETE` dispatch on the id to its chunk, status and
cancel. The consumer's commit names `uploadId`. The pack draft (`pack-`
ids) and the hosted resource pack (`rp-` ids) do this already; the wire
shape above does not change.

## Server backups

The Host advertises `server-backups-v1` in `GET /v1/host`. The old
`manage/backups*`, `manage/backups/jobs/*` and `manage/restore*` routes
answer `410 legacy_endpoint_removed`. Capabilities are those of the old
routes (`backups.view`, `backups.run`, `backups.restore`,
`backups.configure`, `recovery.export`). Reads run in the read
pool. Every change is refused with `409 host_update_preparing` while an
update prepares. POSTs need an `Idempotency-Key`, scoped as above.

A backup is a point in the server's repository, named by its 32-hex
`backupId`. Restore points come from backup profiles; safety snapshots are
taken by the Host before an in-place restore.

- `GET backups?kind=&cursor=&limit=` lists points, newest first.
  `kind` is `restorePoint` or `safety`; `limit` 1 to 200, default 50.
  Items: `{backupId, time, profile, kind, parentId, label, kept, pinned,
  head}`. The page adds `configured` and `recoveryRequired`. A server
  without backups answers `200` with `configured: false` and no items.
  A cursor whose point is gone is `409 cursor_stale`.
- `GET backups/{backupId}` returns one point, or `404 backup_not_found`.
- `GET backups/{backupId}/metadata` returns `{id, time, profile, safety,
  parentId, label, kept}` with a strong `ETag` over that document.
- `PATCH backups/{backupId}/metadata` `{label?, kept?}` with `If-Match`
  renames or keeps a point. Missing `If-Match` is `428`; a stale validator
  is `412 precondition_failed`. Needs `backups.restore`.
- `POST backups` `{profile?}` backs up now (the profile may be left out
  when the server has one). `202` with the operation and `Location`.
- `POST backups/{backupId}/verify` checks that point's data: `202`.
- `DELETE backups/{backupId}` removes a point for good: `204`. Needs
  `backups.configure` and is audited as `backups.delete`. A kept point is
  `409 backup_kept`; a safety snapshot backing an unresolved recovery is
  `409 backup_recovery_pinned`; a point a queued or running job uses is
  `409 backup_busy`. The id names immutable content, so there is no `If-Match`.

### Restore

`POST backups/{backupId}/restore` `{mode, paths?}` is one request.
`paths` (up to 64 server-relative paths) restores part of the point.

- `mode: "inPlace"` overwrites the server's files. The game must be
  stopped (`409 game_running`, checked at admission and again when the job
  runs). The job first takes a safety snapshot of the current files, then
  restores. There is no confirmation token: the launcher decides when to
  ask. The call is audited as `backups.restore_in_place` before it runs,
  even when refused. The finished operation's `result.safetySnapshotId` is
  the Undo: restoring that snapshot in place puts the files back.
- `mode: "asNew"` restores into a new server; `409
  backup_restore_target_unavailable` when this Host cannot.

Safety snapshots are kept per profile: the newest five, any marked kept,
and any backing an operation in `recovery_required`, which are never
pruned or deleted until that operation is resolved.

An interrupted in-place restore leaves its operation in
`recovery_required` with `recovery: {choices, safetySnapshotId}`.
`POST operations/backup-<jobId>/resolve` `{choice}` settles it:
`keepCurrent` accepts the files as they are (`200`);
`restoreSafetySnapshot` restores the safety snapshot in place (`202`,
audited like a restore). A missing safety snapshot is
`409 safety_snapshot_missing`.

### Backup operations

Backup jobs are operations `backup-<jobId>` in the server's operations
collection, with kinds `backup.create`, `backup.verify`,
`backup.restoreInPlace` and `backup.restoreAsNew`. `summary` is
`{profile, backupId}`, `result` the job's closed result (`backupId`,
`safetySnapshotId` and file counts for a restore), `recovery` as above.
Backup jobs cannot be cancelled: cancel answers `200` once finished and
`409 operation_not_cancellable` before.

### Settings, storage and export

- `GET backups/settings` returns one document with `ETag` equal to its
  `revision`: `{revision, source, configured, profiles, limits,
  repository:{kind, initialized}, scheduleOwner:"automation",
  safetySnapshots:{keepLast:5, keepsPinned:true}}`. `source` is `stored`
  or `hostConfig` (not yet edited). The repository location is not sent.
- `PATCH backups/settings` `{profiles?, limits?, initializeRepository?}`
  with `If-Match` applies in one step: the policy and the repository
  initialization share the backup service's policy lock, which checks the
  revision. Invalid settings are `422 settings_invalid`.
- `DELETE backups/settings` with `If-Match` returns to the Host config.
- `GET backups/storage` reports repository usage against its budgets. It
  reads the repository, so it is not part of the settings document or its
  revision. `503` while the repository is busy.
- `GET backups/export`, or `POST backups/export` `{passphrase}` for an
  encrypted copy, returns the repository recovery export. Needs
  `recovery.export`.

Schedules stay with automation, as before.

## Server worlds

The Host advertises `server-worlds-v1` in `GET /v1/host`. The old
`manage/world*` routes stay. Changes keep their
fence (held during cutover) and capabilities (`config.view`,
`config.edit`; creating and switching worlds is for the Host owner).
Changes need `If-Match` with the active world's `revision` and an
`Idempotency-Key`. A stale revision is `412 precondition_failed` with
`currentRevision`. Creating and switching worlds need the game stopped
(`409 game_running`).

- `GET worlds` returns `{items, next:null, active, revision}`. Items are
  the worlds in the server folder (the active one first, then by last
  played, at most 64): `{worldId, active, exists, lastPlayedAtMs,
  minecraftVersion}`. `active` describes the configured world, including
  `seed`, `configuredSeed` and `exists`.
- `POST worlds` `{seed?}` makes a fresh world active. The old one stays on
  disk. `201` with `{worldId, previousWorldId, revision}`. Audited as
  `world.new`.
- `PUT worlds/active` `{worldId}` makes a kept world active again (the
  Undo of a new world). `200` with `{worldId, previousWorldId, revision}`;
  `previousWorldId` is null when it was already active. Audited as
  `world.select`. `404 world_not_found` when the folder or its `level.dat`
  is missing.
- `GET worlds/active/datapacks` returns `{items, next:null, source,
  worldId, revision, live}`.
- `PATCH worlds/active/datapacks/{id}` `{enabled}` (the datapack id
  percent-encoded as one segment) toggles one datapack. While the game
  runs it is sent to the console and answers `202` with the operation;
  while stopped the world's data is edited and it answers `200` with
  `{id, enabled, revision}`. `404 datapack_not_found` when unknown.

## Server software

The Host advertises `server-software-v1` in `GET /v1/host`. The old
`manage/software*` routes (`plan`, `apply`, `rollback/plan`, `rollback`,
`custom-jar/plan`, `custom-jar/apply`, `restore-managed/plan`, `versions`,
`releases`, `jobs`) and their confirmation tokens answer `410 legacy_endpoint_removed`.
Software belongs to the Host owner: every route needs the owner
role and `content.install` (`403 management_forbidden` otherwise). Plans and
applies are refused with `409 host_update_preparing` while an update
prepares. A server whose launch Vesta does not manage answers `GET software`
with `available: false` and the other routes with
`503 software_runtime_unavailable`.

- `GET software` returns `{available, revision, current, previous,
  rollbackAvailable, recoveryRequired, catalog}` with a strong `ETag`. An
  installation is `{software, version, build, loaderVersion, customJar,
  managed}`; `customJar` is `{path}` when the server runs an owner-chosen
  jar, and `managed` is false then. `catalog` lists each software with
  `automatic`, `unavailableReason`, `source`, `licence`, `eula`, `caution`.
- `GET software/releases?kind=&version=&cursor=&limit=` lists what can be
  installed: the versions `kind` (a software id such as `paper`) offers, or
  with `version` that version's builds (`{id, build, loaderVersion}`).
  `{kind, version, items, next}`; `limit` 1 to 200, default 100. It asks the
  provider, so it can be slow or `503 server_install.*`.

### POST /v1/servers/{id}/software/plans

Body `{change, ...}`:

| change | members |
|---|---|
| `install` | `software`, `version`, `build?`, `loaderVersion?`, `experimental?` |
| `update` | as `install`, with the software the server runs now |
| `rollback` | none |
| `customJar` | `path` (a jar in the server folder) or `uploadId` |
| `restoreManaged` | none |

Unknown members are `400`. A custom jar from the launcher's disk goes
through the shared uploads: `POST uploads {purpose:"file", path, size,
sha256}` with a `.jar` path, its chunks, then `{change:"customJar",
uploadId}` once it is complete (`409 upload_incomplete` before). Planning
writes nothing; the plan's apply writes the upload to its path just before
the switch, and refuses (`412 plan_stale`) if the written jar is not the
uploaded one.

Returns `201` with `ETag: "<digest>"`:
`{planId, digest, expiresAt, change, revision, changes, warnings, risks,
applicable, details}`.

- `changes`: `from` and `to` (installations), `replace` (`launch`, and
  `java` when the plan switches the server to another installed Java),
  `download` (`{path, size}` of each file the install fetches), `write`
  (`{path, size, sha256, uploadId}` for an uploaded jar) and `keep`
  (`world`, `configuration`, `content`, and `customJarFile` when leaving a
  custom jar: the file stays).
- `details`: for installs `java` (`{major, evidence}`), `javaCompatible`,
  `selectedJavaMajor`, `managedDownloadMajor`, `javaSwitch` and
  `legacyChecksum`; for a custom jar `mainClass` (null for an upload until
  it is written).
- `applicable: false` when no Java on the Host runs the plan. It is shown
  for review; applying it is `409 software_java_incompatible`. Download
  that Java and plan again.
- `warnings` and `risks` are codes. Applying the plan accepts them: the
  digest covers them.
- `expiresAt` is in ms; a plan lasts 2 minutes. Plans live in the server's
  memory (lost on restart), at most 4 per caller and 32 in all, the oldest
  dropped first.

Refusals: `409 software_previous_unavailable` (nothing to roll back to or
no managed software to return to), `409 software_recovery_required` (a
change stopped part-way: only a rollback can be planned),
`409 software_busy`, `409 software_revision_conflict` (the software changed
while planning), `400 invalid_request`, `404 upload_not_found`.

### POST /v1/servers/{id}/software/plans/{planId}/apply

No body (or `{}`). `If-Match: "<digest>"` is required. There is no
confirmation token: the reviewed plan is the confirmation.

- `428 precondition_required` without `If-Match`; `412 precondition_failed`
  with another digest.
- `412 plan_stale` when the software changed since planning (another change
  ran, or one stopped part-way). Make a new plan.
- `410 plan_expired` for 30 minutes after it expires, then
  `404 plan_not_found`. An unknown plan, or another caller's or device's, is
  `404 plan_not_found`.
- Audited as `software.apply` before it runs, even when refused.

Returns `202` with the operation and `Location`. Applying the plan again
returns the same operation. The switch never starts or stops Minecraft; a
running game refuses activation (the job fails, nothing changes).

### Software operations

Software jobs are operations `software-<jobId>` in the server's operations
collection: `GET operations?kind=software` (or one kind:
`software.apply`, `software.rollback`, `software.customJar`,
`software.restoreManaged`, `software.javaSelect`, `software.javaDownload`),
with the same `state`, `actor`, `order`, `limit` and `cursor` parameters.
They need what every software call needs. An operation has the common
fields, `summary: {warnings}`, `outcome: {code}` on failure, and in
`recovery_required` `recovery: {choices:["rollback"]}`: recover by planning
and applying `{change:"rollback"}`. Software jobs cannot be cancelled
(`409 operation_not_cancellable` until finished, then `200`), and resolve
answers `409 operation_not_recoverable`.

The old routes map as follows: `software/plan` + `software/apply` →
`install`/`update`; `software/rollback/plan` + `software/rollback` →
`rollback`; `software/custom-jar/plan` + `custom-jar/apply` → `customJar`;
`software/restore-managed/plan` + `custom-jar/apply` → `restoreManaged`;
`software/versions` and `software/releases` → `software/releases`;
`software/jobs` → `operations?kind=software`. The old `apply`, `rollback`
and `custom-jar/apply` are now audited too (`software.apply`,
`software.rollback`, `software.custom_jar`).

## Server pack

The Host advertises `server-pack-v1` in `GET /v1/host`. The routes live
under `/v1/servers/{id}/pack`. The old `manage/pack*` routes and their
confirmation tokens answer `410 legacy_endpoint_removed`. Anonymous
Minecraft resource packs keep `/v1/servers/{id}/resource-packs/*`.

Capabilities are the old ones. The summary needs `status.view`, and its
`clientMode` member also needs `pack.edit` (null without it). Every draft,
link, plan and upload route needs `pack.edit`. A preview also needs
`pack.build`, a publish needs `pack.build` and `pack.publish`, and
`minimumRelease` needs `pack.force_update`. Installing needs the owner or
admin role, or `content.install`. A missing capability is
`403 management_forbidden`. Every change is refused with
`409 host_update_preparing` while an update prepares. Plans, applies and
`DELETE pack/link` need the server stopped
(`409 modpack_requires_stopped`).

Revisions and releases are decimal strings.

### Paired client-pack delivery

- `GET pack/sync?installed=<revision>&nonce=<32 hex digits>` needs a
  Host session with `pack.download`. It returns a bare
  `{payloadBase64, certificateBase64, signatureBase64}` statement, bound to
  the Host's TLS identity, server ID, installed revision and nonce. The
  signed payload and the `vesta-pack-sync-v1` signing context stay as
  before. Verify them before acting on the release, minimum revision and hash.
- `POST pack/ticket` with the same session returns `{ticket, artifactUrl}`.
  The ticket is single-use, lasts 30 seconds and is bound to the server and
  current grant generation. Send it as the bearer only to
  `GET pack/artifact?revision=<release>&sha256=<hash>`. A different offered
  release gives `412 pack_release_conflict`. A refused or interrupted
  download needs a fresh ticket. The existing artifact URL also serves the
  current release without a selector.
- The launcher's link check refreshes on Host `resource.changed` events
  with `resource: "packSync"`, after a reset, and on its periodic fallback.
  Each check reads a fresh signed statement. It does not download the pack.

| Older Host path | v1 used by the launcher |
|---|---|
| `GET manage/pack/sync` | `GET pack/sync` |
| `GET manage/pack/artifact` | `POST pack/ticket` then `GET pack/artifact` |
| `GET realtime?installed=` | `GET /v1/events` with `resource: "packSync"` |

### Summary

- `GET pack` returns `{status, release, minimumRelease, offeredRelease,
  clientMode}` with a strong `ETag`. `release` is the latest published
  release (`"0"` before the first), `status` is `published` or
  `unpublished`, and `offeredRelease` is the release players are offered
  now (null when the client pack is off).
- `PATCH pack` with `If-Match: "<ETag>"` and exactly one member:
  `{clientMode: {mode, requireUpdate, allowCustomContent}}` or
  `{minimumRelease}`. Returns the summary. Each member is a separate write,
  so send one per request.

### Draft

The draft's `revision` is its validator. Every change takes
`If-Match: "<revision>"`. Without it the answer is `428 precondition_required`;
with another revision it is `412 precondition_failed`. Draft writes answer
the new draft `{revision, manifest}` with `ETag: "<revision>"`. The same
request sent again with the same `If-Match` returns the first result, so a
lost reply can be retried; a different change against an old revision is
`412`.

- `GET pack/draft` returns the workspace: `{draft, clientPack,
  serverModpack, installProgress, installJob, publishedRevision, ...}`.
- `PATCH pack/draft` replaces the named manifest members: `name`,
  `summary`, `icon` (null clears it), `displayVersion`, `minecraftVersion`,
  `loader`, `loaderVersion`, `entries`, `overrideFiles`, `modpackLink`.
  Any other member is `400`.
- `GET pack/draft/files?root=&path=` returns `{revision, sha256,
  contentBase64}`. `root` is `overrides`, `client-overrides` or
  `server-overrides`.
- `PUT pack/draft/files?root=&path=` takes exactly one of these:
  `{contentBase64}` (small files), `{uploadId}` (a complete
  `packDraftFile` upload), `{sha256}` (bytes already in the draft),
  `{type:"folder"}`, or `{from}` (move the file at `from` here).
- `DELETE pack/draft/files?root=&path=` moves the file to the draft's trash.
- `GET pack/draft/icon` returns `{mimeType, contentBase64}`, or
  `404 pack_icon_not_found`. `PUT pack/draft/icon` takes `{contentBase64}`
  or `{uploadId}`.
- `POST pack/draft/imports` adds content to the draft. Its body is
  `{source, ...}`:
  - `provider`: `{provider, projectId, versionId}`
  - `published`: `{expectedPublishedRevision}`, the published release
  - `unlink`: `{choice}` (`keep_everything`, `keep_resources` or
    `remove_everything`): the draft stops following its client modpack
  - `upload`: `{uploadId}`, a complete `packArchive` upload
  - `content`: one provider project (`ProviderAdd`, as the old `draft/add`)
  - `entries`: entries (`DraftAdd`, as the old `draft/add`)

### Releases

- `POST pack/preview` with `{draftRevision, resolvedEntries?}` returns the
  review `{reviewSha256, valid, issues, diff, suggestions, ...}`. Nothing
  changes.
- `POST pack/releases` with `If-Match: "<release>"` (the summary's
  `release`) and `{draftRevision, resolvedEntries?, reviewSha256,
  requiredUpdate, acknowledgeLowerVersion?}` publishes the reviewed draft.
  It returns `201 {release, minimumRelease}`. Publishing is synchronous and
  is audited as `pack.publish`.
- `POST pack/releases/provider` works the same way, with `{draftRevision,
  provider, projectId, versionId, requiredUpdate,
  acknowledgeLowerVersion}`. It publishes a pointer to a provider's pack
  and is also audited as `pack.publish`.
- `GET pack/releases` returns `{items, next}`.

### Server modpack link

- `GET pack/link` returns the modpack the server follows, or
  `404 pack_link_not_found`.
- `GET pack/link/updates` asks the provider whether a newer version exists.
- `DELETE pack/link?removeOwnedFiles=true|false` stops following the
  modpack. Returns `{state, pendingIds}`. With `true`, the files the modpack
  installed are removed when the server next restarts. Audited as
  `pack.unlink`.

There is no `PUT pack/link`. A server starts following a modpack when an
install plan from that modpack is applied.

### Install: POST pack/plans, then POST pack/plans/{planId}/apply

`POST pack/plans` with `{source, ..., analyze?}` plans an install. Nothing
on the server changes. `source` is one of:

- `provider`: `{provider, projectId, versionId}`
- `draft`: `{revision}`
- `published`: `{revision}`
- `upload`: `{uploadId}`, a complete `packArchive` upload

`analyze: true` reads a provider pack's files now. Without it, a provider
plan is `deferred`: its files are read when it is applied.

Returns `201` with `ETag: "<digest>"`:
`{planId, digest, expiresAt, source, deferred, applicable, runtime,
changes, choicesRequired, warnings, backupRecommended}`.

- `runtime`: `{software, minecraftVersion, loaderVersion}` the pack needs.
- `changes.software`: null, or `{from, to}` when applying switches the
  server's software.
- `changes.world`: what happens to the world:
  - `keep`: the world is not touched.
  - `write`: the pack writes files into the world.
  - `replace`: the pack brings its own world. The world being played is
    moved aside (`worldsMovedAside: [{folder, movedTo}]`), never deleted.
  - `unknown`: a deferred plan; its files are not read yet.
- `changes.files` lists each file as `{path, sha256, expectedSha256,
  conflict, operation}`. `changes.removed` lists `{path, sha256}`.
  `changes.skipped` lists paths left out.
- `choicesRequired` lists the paths whose current file differs from the
  pack's. The apply answers each with `keep` or `replace`.
- `applicable: false` is shown for review. Applying it is
  `409 pack_install_invalid`.
- A plan lasts 15 minutes. Plans are kept in the server's memory (lost on
  restart): at most 4 per caller and 32 in all.

`POST pack/plans/{planId}/apply` takes `If-Match: "<digest>"` and an
optional body `{choices: [{path, choice}]}`. There is no confirmation token
and nothing to acknowledge: the reviewed plan is the confirmation, and the
digest covers its warnings and any software switch.

- No `If-Match` is `428 precondition_required`. Another digest is
  `412 precondition_failed`.
- If the server changed since planning, the answer is `412 plan_stale`.
  That covers another install, a different link, Minecraft version or
  software, or files that moved under the plan. Make a new plan.
- For 30 minutes after a plan expires, applying it is `410 plan_expired`.
  After that, and for an unknown plan or another caller's or device's, it
  is `404 plan_not_found`.
- Every apply call is audited as `pack.install` before it runs, even when
  it is refused.

Returns `202` with the operation and `Location`. Applying the same plan
again returns the same operation. An install is a software job, so its
operation is `software-<jobId>` of kind `software.apply` (see Software
operations). It never starts or stops Minecraft.

### Suggestions and archives

- `GET pack/suggestions` lists content on the server that the draft could
  include. It asks providers, so it can be slow.
- `POST uploads/{uploadId}/inspect` describes a complete `packArchive`
  upload, as the old `pack/archive/inspect` did. Nothing changes.

### Pack uploads

`POST uploads` with `{purpose: "packDraftFile" | "packArchive", size,
sha256}` and `Idempotency-Key` reserves a pack upload. It returns
`201 {uploadId, purpose, size, received, sha256, chunkSize, expiresAt:
null}`. Pack upload ids start with `pack-`. `PUT`, `GET` and `DELETE
uploads/{uploadId}` work as they do for files, with 512 KiB chunks.
Chunks must arrive in order: an offset other than `received` is
`409 upload_offset_conflict`. A draft file is at most 16 MiB.

The upload is used by the request that names its `uploadId`. A
`packDraftFile` upload becomes a draft blob when a draft file or icon write
consumes it, and its id is then gone. A `packArchive` upload stays for
imports, inspection and install plans. Naming an upload of the wrong
purpose is `409 upload_mismatch`. Naming an incomplete one is
`409 upload_incomplete`.

### Old routes

| old `manage/` route | v1 |
|---|---|
| `GET pack` | `GET pack` |
| `pack/client-mode` | `PATCH pack {clientMode}` |
| `pack/minimum` | `PATCH pack {minimumRelease}` |
| `GET pack/draft` | `GET pack/draft` |
| `POST pack/draft` | `PATCH pack/draft` |
| `pack/draft/add` | `POST pack/draft/imports {source:"entries"}` (entries) or `{source:"content"}` (a provider project) |
| `pack/draft/import` | `POST pack/draft/imports {source:"provider"\|"published"\|"unlink"\|"upload"}` |
| `pack/draft/delete` | `PATCH pack/draft {entries:[], minecraftVersion, loader:"none", loaderVersion:null}` |
| `pack/draft/icon` | `GET`/`PUT pack/draft/icon` |
| `pack/draft/upload` | `PUT pack/draft/files {contentBase64}` |
| `pack/draft/uploads/{begin,chunk,finish,cancel}` | `POST`/`PUT`/`DELETE uploads` with a pack `purpose` |
| `pack/files/read` | `GET pack/draft/files` |
| `pack/files/mutate` | `PUT`/`DELETE pack/draft/files` |
| `pack/preview` | `POST pack/preview` |
| `pack/publish` | `POST pack/releases` |
| `pack/provider/publish` | `POST pack/releases/provider` |
| `pack/history` | `GET pack/releases` |
| `pack/server-link` | `GET pack/link` |
| `pack/server-link/update` | `GET pack/link/updates` |
| `pack/server-link/unlink` | `DELETE pack/link` |
| `pack/install/plan` + `pack/install/apply` | `POST pack/plans` + `POST pack/plans/{planId}/apply` |
| `pack/suggestions` | `GET pack/suggestions` |
| `pack/archive/inspect` | `POST uploads/{uploadId}/inspect` |

The old `pack/install/apply`, `pack/publish`, `pack/provider/publish` and
`pack/server-link/unlink` are now audited too (`pack.install`,
`pack.publish`, `pack.unlink`).

## Server resource packs

The Host advertises `server-resource-packs-v1` in `GET /v1/host`. The
hosted resource pack is the pack Minecraft itself offers players when they
join, named in `server.properties`. The routes live under
`/v1/servers/{id}/resource-packs` and need a session. The old
`manage/resource-packs*` routes and their confirmation token
answer `410 legacy_endpoint_removed`.

The anonymous player download is unchanged:
`GET`/`HEAD /v1/servers/{id}/resource-packs/{sha256}.zip`, with no
credentials, serves the active release's bytes (`application/zip`,
`ETag: "<sha256>"`, `Cache-Control: public, max-age=31536000, immutable`).
Only a release that has been activated is served. The management names
(`draft`, `builds`, `plans`) are matched first and can never be a pack file
name, so a request for them without a session is `401`, not the
download's `404`. Put a public reverse proxy in front of the download
path only, never in front of the management routes.

Everything here belongs to the Host owner: every route needs the owner
role with `pack.edit` and `config.edit` (`403 management_forbidden`
otherwise). Every change is refused with `409 host_update_preparing` while
an update prepares. Revisions are decimal strings.

- `GET resource-packs` returns `{draftRevision, packId, configured,
  active, latestBuild, recoveryRequired, activationOperationId}` with a
  strong `ETag`. `active` is the release players are sent (null before the
  first activation), `latestBuild` the newest build operation, and
  `activationOperationId` names an activation that has not settled.

A release is `{releaseId, draftRevision, packId, url, sha256, sha1, size,
settings}`. `url` is what players are sent: the configured `publicOrigin`
followed by the download path above.

### Draft

- `GET resource-packs/draft` returns `{revision, packId, settings}` with
  `ETag: "<revision>"`. `settings` is null until the first edit.
- `PATCH resource-packs/draft` with `If-Match: "<revision>"` replaces the
  named members of `settings`: `publicOrigin` (an `https://host[:port]/`
  origin, nothing else), `minecraftVersion`, `format` (`{major, minor}`),
  `description`, `required`, `prompt` (plain text) and `layers` (lowest
  priority first, at most 16). The first edit names every member. Any
  other member is `400`. Invalid settings are
  `400 resource_pack_request_invalid`.
- A layer is `{id, source}`. `source` is `{type:"upload", uploadId}` (a
  complete `resourcePack` upload, used up by the edit), `{type:"upload",
  sha256}` (bytes already uploaded, as the draft shows them), or
  `{type:"provider", provider, projectId, versionId}` (`modrinth` or
  `curseforge`). An unknown `sha256` is `404 resource_pack_not_found`.

Without `If-Match` the answer is `428 precondition_required`; with another
revision it is `412 precondition_failed`. The same request sent again with
the same `If-Match` returns the first result, so a lost reply can be
retried.

### Builds

`POST resource-packs/builds` with `If-Match: "<draft revision>"`, an
`Idempotency-Key` and no body (or `{}`) builds the draft. It returns `202`
with the operation and `Location`. The same key returns the same
operation; a new key builds again. A build runs one at a time
(`409 resource_pack_busy`); a draft for another Minecraft version than the
server's is `409 resource_pack_target_changed`. Building changes nothing
players see.

### Activate: POST resource-packs/plans, then POST resource-packs/plans/{planId}/apply

`POST resource-packs/plans` `{releaseId}` plans activating a built
release. Nothing changes. It returns `201` with `ETag: "<digest>"`:
`{planId, digest, expiresAt, release, changes, restartNeeded}`.

- `changes.properties` are the `server.properties` values applying writes
  (`resource-pack`, `resource-pack-sha1`, and by version
  `require-resource-pack`, `resource-pack-prompt`, `resource-pack-id`).
- `changes.previousPackUrl` is the pack `server.properties` names now, or
  null.
- `changes.takesOverExternalPack` is true when that pack was not
  activated by Vesta: applying replaces a pack the owner set up by hand.
- A release built from an older draft is
  `409 resource_pack_revision_conflict`; build again.
- A plan lasts two minutes, as the old plans did. Plans are kept in
  memory (lost on restart): at most 4 per caller and device, 16 in all.

`POST resource-packs/plans/{planId}/apply` with `If-Match: "<digest>"` and
no body (or `{}`) writes exactly that plan. There is no confirmation
token and nothing to acknowledge: the reviewed plan is the confirmation,
and its digest covers the external takeover.

- No `If-Match` is `428 precondition_required`. Another digest is
  `412 precondition_failed`.
- `412 plan_stale` when the draft, the server's Minecraft version or
  `server.properties` changed since planning. Nothing is written; make a
  new plan.
- For 30 minutes after a plan expires, applying it is `410 plan_expired`.
  After that, and for an unknown plan or another caller's or device's, it
  is `404 plan_not_found`.
- The game must be stopped (`409 resource_pack_requires_stopped_game`); a
  running game never has its properties rewritten.
- While an activation is unsettled, `409 resource_pack_recovery_required`.
- Every apply call is audited as `resource_pack.apply` before it runs,
  even when refused (the old `manage/resource-packs/apply` too).

Activation finishes within the request: `200 {release, restartNeeded:
true}`. Players get the pack when the game next starts. Applying the same
plan again returns the same result without writing again.

### Resource pack operations

`GET operations?kind=resourcePack` (or `resourcePack.build`,
`resourcePack.activate`) lists them, with the same `state`, `actor`,
`order`, `limit` and `cursor` parameters as the other job lists. They need
what every resource pack route needs.

- A build is `resource-pack-build-<jobId>`: `summary: {step}`,
  `outcome: {code}` on failure, `result: {release}` once it succeeds.
  Builds cannot be cancelled (`409 operation_not_cancellable` until
  finished, then `200`) and have no recovery
  (`409 operation_not_recoverable`).
- An activation that has not settled is
  `resource-pack-activation-<id>`, `running` while it writes and
  `recovery_required` when it was interrupted and `server.properties` is
  neither what it was nor what the plan wrote. Starts stay blocked until it
  is settled. `recovery` is `{choices:["keepCurrent"], propertiesSha256}`.
  `POST operations/{id}/resolve` `{choice:"keepCurrent",
  propertiesSha256}` keeps `server.properties` as it is (the hash names the
  file the owner looked at; another is `412 precondition_failed`) and stops
  tracking the activation: nothing is written, deleted or started, and no
  release is active afterwards. Returns `200` with the settled operation;
  the id is then gone (`404`). An activation cannot be cancelled.

### Resource pack uploads

`POST uploads` with `{purpose: "resourcePack", size, sha256}` and
`Idempotency-Key` reserves an upload. It returns `201 {uploadId, purpose,
size, received, sha256, chunkSize, expiresAt: null}`. Ids start with
`rp-`. `PUT`, `GET` and `DELETE uploads/{uploadId}` work as for files, with
256 KiB chunks that must arrive in order (`409 upload_offset_conflict`).
An archive is at most 64 MiB; at most 4 uploads are staged at once, and
staged and kept inputs share 256 MiB (`507 resource_pack_storage_limit`).
A draft edit that names the upload uses it up; naming an incomplete one is
`409 upload_incomplete`.

### Old routes

| old `manage/` route | v1 |
|---|---|
| `GET resource-packs` | `GET resource-packs` (summary), `GET resource-packs/draft`, `GET operations?kind=resourcePack` |
| `resource-packs/draft` | `PATCH resource-packs/draft` |
| `resource-packs/uploads/{begin,chunk,finish,cancel}` | `POST`/`PUT`/`DELETE uploads` with `purpose: "resourcePack"`; the draft edit finishes it |
| `resource-packs/build` | `POST resource-packs/builds` |
| `resource-packs/plan` + `resource-packs/apply` | `POST resource-packs/plans` + `POST resource-packs/plans/{planId}/apply` |
| `resource-packs/recovery/abandon` | `POST operations/resource-pack-activation-<id>/resolve {choice:"keepCurrent"}` |

## Server settings documents

Each area is its own document under `/v1/servers/{id}` with its own
revision, and the Host advertises one capability per area in `GET /v1/host`:
`server-appearance-v1`, `server-motd-v1`, `server-sleep-v1`,
`server-eula-v1`, `server-properties-v1`, `server-java-v1`,
`server-audit-v1` and (with Host storage) `server-storage-v1`. Revisions
are opaque strings. A read returns `revision` in the body and, where the
body is the whole document, as a strong `ETag`. Every write takes
`If-Match: "<revision>"`: without it the answer is
`428 precondition_required`, and over an old revision it is
`412 precondition_failed` with `currentRevision`. A write sent again with
the same `If-Match` and body returns the first result for appearance, the
launcher icon, MOTD, EULA and properties. Sleep keeps no receipt, so a
repeat after success is `412`. Unknown members are `400 invalid_request`
and values outside the rules are `422 settings_invalid`. A stranger gets
`404 server_not_found`. A role without the right permission gets
`403 management_forbidden`. Writes are refused with `409` while a Host
update prepares or cuts over, as on the old routes.

There are no confirmation tokens. The EULA is accepted only by a request
that says `accepted: true`. A security-weakening `server.properties` change
applies in one request, and the launcher warns while it is being edited.

- `GET appearance` returns `{revision, name, description, iconSource,
  iconRevision}`. `PATCH appearance {name?, description?, iconSource?}`
  returns the document. It needs `config.edit`.
- `GET appearance/icon` returns the launcher icon as `image/png` with its
  `ETag` (`304` on `If-None-Match`), or `404 icon_not_found`. `PUT
  appearance/icon` takes the PNG as the body (at most 256 KiB, no upload).
  Use `If-None-Match: *` to add one, or `If-Match: "<iconRevision>"` to
  replace it. The reply is `{iconRevision}`; an image that isn't a valid
  icon is `422 icon_invalid`. `DELETE appearance/icon` with `If-Match`
  returns `204`.
- `GET appearance/game-icon` returns the in-game `server-icon.png` (needs
  `status.view`).
- `GET motd` returns `{revision, states, normalIconPng, loginMessage,
  placeholders}`. `states` is keyed by lifecycle state, named as the server
  summary's `lifecycle` does (`sleeping`, `crash_loop`, ...). Each is
  `{template, versionName, maximumPlayers, iconPng}`. `revision` is `"0"`
  until the first save. `PATCH motd {states?, normalIconPng?,
  loginMessage?}` replaces each named state whole and keeps the rest.
- `POST motd/preview {state, document?}` renders one state. `document` is
  an unsaved MOTD patch over the saved document. It changes nothing, so it
  needs no `Idempotency-Key`. The reply is `{preview, placeholders}`.
- `GET sleep` returns `{revision, enabled, offlineStatus, wakeOnJoin,
  idleSeconds, warningSeconds, startCooldownSeconds, gamePortKnown,
  blocker}`. `PATCH sleep` takes any of the first six members. Whether the
  server starts with the Agent stays in the server settings.
- `GET eula` returns `{accepted, revision}`. `revision` is the SHA-256 of
  `eula.txt`, or `"absent"` without one. `PUT eula {accepted}` writes
  exactly that answer.
- `GET properties` returns `{values, revision}`, where `revision` is the
  file's SHA-256. `PATCH properties {values: {...}}` (1 to 32 keys) returns
  the document and `restartNeeded: true`. It is audited as
  `config.server_properties`.
- `GET java` returns the Java inventory and the software `revision`. `PUT
  java {runtime}` takes `If-Match` on that revision. `runtime` is exactly
  one of `{id}` (an installed runtime), `{path}` or `{major}` (8 to 99).
  `{major}` picks the installed managed runtime of that version, or
  downloads one first. The reply is
  `202` with an operation (`software-<jobId>`, kind `software.javaSelect`
  or `software.javaDownload`) that downloads, then selects. `POST
  java/download {major}` queues the same managed download without changing
  the selected runtime (`Idempotency-Key` required; kind
  `software.javaDownload`). Java belongs to the Host owner with
  `content.install`. A server whose launch Vesta doesn't manage answers
  `503 software_runtime_unavailable`.
- `GET access-sources` returns the auto-whitelist document with its
  `revision` (and `ETag`). `PATCH access-sources` with `If-Match` changes
  only the fields sent. Needs `access-sources.manage`.
- `GET audit?cursor=&limit=` returns `{items: [{atMs, action, outcome,
  actor, target}], next}`. `limit` is 1 to 200 (default 50). Actors and
  targets are redacted as on the old route.
- `GET storage` returns this server's storage (`bytes`, `parts`, `largest`,
  `volume`, `measuredAt`). It needs `storage.view`.

SFTP belongs to the Host. Through a Host, a server's SFTP is refused for
everyone, owner included (`403 management_forbidden`), as the old
`manage/sftp*` routes already are. The `sftp`, `sftp/keys` and
`sftp/keys/{id}` paths are kept so that a later Host-level design can use
them. No capability is advertised for them. A `DELETE sftp/keys/{id}` is
still recorded as `sftp.key.revoke`, and so is the old route's.

### Old routes

| old `manage/` route | v1 |
|---|---|
| `PATCH server` | `PATCH appearance` |
| `server/icon` | `GET`/`PUT`/`DELETE appearance/icon` |
| `server/game-icon` | `GET appearance/game-icon` |
| `motd/policy` | `GET`/`PATCH motd` |
| `motd/preview` | `POST motd/preview` |
| `sleep/policy` | `GET`/`PATCH sleep` (startup stays in the server settings) |
| `GET eula`, `POST eula` | `GET eula`, `PUT eula` |
| `config/server-properties` | `GET`/`PATCH properties` (no confirmation token) |
| `java`, `java/select`, `java/download` | `GET java`, `PUT java {runtime}`, `POST java/download {major}` |
| `access-sources` | `GET`/`PATCH access-sources` with `If-Match` |
| `sftp`, `sftp/keys`, `sftp/keys/{id}` | same paths; Host-owned, refused through a Host |
| `audit` | `GET audit` |
| `storage` | `GET storage` |

The old routes answer `410 legacy_endpoint_removed`, except the old
`storage` route, which the Host still answers.

## Players, moderation, console and metrics

The Host advertises `server-players-v1`, `server-console-v1` and
`server-metrics-v1` in `GET /v1/host`. All paths are under
`/v1/servers/{id}`. Lists are `{items, next}`. A stranger gets
`404 server_not_found` and a role without the permission gets
`403 management_forbidden`. Changes are refused with `409` while a Host
update cuts over, as on the old routes.

There are no confirmation tokens. A command for the running game names
the run it is for in `expectedGeneration` (the summary's
`status.generation`). Any other run is refused with
`412 precondition_failed`. Commands need an `Idempotency-Key` (16 to 128
characters; `400 idempotency_key_required` without one) and answer `202`
with the journal operation, kind `players.moderate` or `console.command`,
and its `Location`. An operator grant is one request: the Host confirms it
for the caller, and both steps recheck the live run.

### Players

- `GET players?limit=&cursor=` returns `{known, generation, revision,
  playerCount, items: [{name}], next}`. Without a running game, `known` is
  false and `items` is empty. A join or leave ends the cursor's page.
- `GET players/activity?limit=&cursor=` returns `{items: [{id, atMs,
  generation, name, kind}], next}`, oldest first, from the game's log.
  `limit` is 1 to 100 (default 50).
- `POST players/{player}/kick {expectedGeneration, reason?}`,
  `POST players/{player}/kill {expectedGeneration}` and
  `POST players/{player}/lightning {expectedGeneration}`. Lightning before
  Minecraft 1.13 is `409 lightning_unsupported_version`. These are audited
  as `players.kick`, `players.kill` and `players.lightning`.

### Whitelist, ops and bans

The three lists take the same verbs: `GET <list>`, `PUT <list>/{player}`
and `DELETE <list>/{player}`. Taking someone off a list is undone by
putting them back, so the launcher asks for no confirmation.

- `GET ops` and `GET bans` return the game's files as last written.
- `PUT ops/{player} {expectedGeneration}` (audited `players.op`) and
  `DELETE ops/{player} {expectedGeneration}` (audited `players.deop`).
- `PUT bans/{player} {expectedGeneration, reason?, durationSeconds?}`
  (audited `players.ban`) and `DELETE bans/{player} {expectedGeneration}`
  (pardon).
- `GET whitelist` returns `{items, next, revision, enforced,
  settingsRevision}`. `items` includes changes kept for the running game.
  `revision` is `whitelist.json`'s SHA-256 (`"absent"` before there is
  one), shown to callers who may edit that file and `null` otherwise.
  `enforced` is the game's `white-list` setting and `settingsRevision` is
  `server.properties`' SHA-256; both are `null` without `config.view`.
- `PUT` (add) and `DELETE` (remove) `whitelist/{player}` take exactly one
  precondition, which says which game state the change is for:
  - While the game is stopped: `If-Match: "<revision>"` (or `"absent"`)
    and no body. The file is edited at once and the reply is `200` with
    the list. An old revision is `412` with `currentRevision`. A running
    game is `409 game_not_stopped`. The same request sent again returns
    the first result. In online mode an add looks the player up first.
  - While the game runs: `{expectedGeneration}` and an `Idempotency-Key`.
    The Host keeps the change for that run and applies it. The reply is
    `202 {changeId, status, player}` with `Location:
    whitelist/changes?ids=<changeId>`.
  - Neither is `428 precondition_required`; both is `400`.
- `GET whitelist/changes?ids=a,b` returns `{items, next}` with what became
  of each kept change (`queued`, `applied`, `cancelled`, `superseded`,
  `failed` or `unknown`). Without `ids`, the caller's latest 128.
- `PATCH whitelist {enforced}` with `If-Match: "<settingsRevision>"` turns
  the game's whitelist on or off at its next start (audited as
  `config.server_properties`). "Offline" and "on startup" are not settings:
  they are the two preconditions above.

### Console

- `GET console?before=&limit=` returns `{items, next, forwardCursor,
  latestCursor}`. `next` reads the page before this one; `?cursor=
  <forwardCursor>` reads what arrived after it. The live stream is
  `GET console/stream`.
- `POST console {command, expectedGeneration}` sends one line. It is
  audited as `console.command`.

### Metrics

- `GET metrics?series=a,b&from=&to=&step=&after=` returns `{timestamps,
  series: {name: column}, gaps, tickSource, resolution, bucketMillis,
  cursor, retentionGap}`. Times are Unix milliseconds; `to` defaults to
  now. `step` (1 second to 30 days) picks the stored resolution: raw below
  five minutes over at most 7 days, five-minute buckets below a day, daily
  above. At most 2000 points come back. Pass `cursor` back as `after` to
  read only what changed. The strong `ETag` follows the metrics revision,
  and `If-None-Match` reads only that revision before answering `304`.
- Current values are in the server summary (`metrics: {sample, revision,
  lastAtMs}` for callers with `metrics.view`) and on
  `GET metrics/stream`.
- `GET metrics/settings` returns `{revision, source, settings,
  commandPolling, storageBytes, commandPollingWritesConsole}` with its
  `ETag` (`revision` is `"0"` until the first save; needs `config.view`).
  `PATCH metrics/settings {settings?, commandPolling?}` with `If-Match`
  replaces the named fields of each group given (needs `config.edit`).
  Unknown fields are `400` and values outside the rules are
  `422 settings_invalid`.
- `GET metrics/capture?series=&from=&to=&step=` downloads a one-off
  diagnostic snapshot (`vesta-performance-capture.json`). It starts no
  profiler and holds no player names.

### Members, roles and invitations

The Host advertises `server-members-v1`. These routes are answered by the
Host, as the old ones are, and keep today's rules; only the paths and the
precondition change. Every change takes the Host revision in
`If-Match: "<revision>"` instead of `expected_version` in the body
(`428` without it, `412` with `currentRevision` when it is stale). Each
reply carries the new `revision`.

- `GET members?limit=&cursor=` returns `{items, next, revision}`, one row
  per member (`id`, `displayName`, `minecraftAccounts`, `roles`,
  `overrides`, `rank`, `deviceCount`, `machineOwner`). `limit` is 1 to 100
  (default 50).
- `PUT members/{id}/roles {add, remove}` (at most one of each) grants or
  takes a role; audited `member.roles`. `PUT members/{id}/overrides
  {overrides}` replaces the member's overrides; audited `member.overrides`.
  Both return the member's row.
- `GET roles` returns `{items, next, revision}`. `GET roles/capabilities`
  returns the capability catalogue as `{items, next}`.
- `POST roles {name, rank, capabilities}` creates a custom role (`201
  {role, revision}`). `PATCH roles/{id}` changes a custom or built-in role
  (audited `role.update`). `POST roles/{id}/reset` puts a built-in role back
  to its preset (audited `role.reset`). `DELETE roles/{id}` deletes a custom
  role (audited `role.delete`; built-in roles are `403`, and a role still
  granted is `409 role_in_use`).
- `GET invitations` returns `{items, next}`. `POST invitations {role,
  expiresMinutes, multiUse?, maxUses?}` returns `201` with the invitation
  and its code. `DELETE invitations/{id}` returns `204` (again after it is
  gone) and is audited `invitation.revoke`.
- `GET devices` and `GET members/{id}/devices` answer
  `404 not_supported`, as the old routes do.

### Old routes

| old `manage/` route | v1 |
|---|---|
| `GET players` | `GET players` |
| `players/activity` | `GET players/activity` |
| `POST players/moderate {action: kick, kill, lightning}` | `POST players/{player}/kick`, `/kill`, `/lightning` |
| `POST players/moderate {action: op, deop}` + `operations/{id}/confirm` | `PUT`/`DELETE ops/{player}` (one request) |
| `POST players/moderate {action: ban, pardon}` | `PUT`/`DELETE bans/{player}` |
| `GET players/moderation` | `GET operations?kind=players.moderate` |
| `GET players/ops`, `players/bans`, `players/whitelist` | `GET ops`, `GET bans`, `GET whitelist` |
| `players/whitelist/offline` | `GET whitelist` (`revision`), `PUT`/`DELETE whitelist/{player}` with `If-Match` |
| `players/whitelist/startup` | `PUT`/`DELETE whitelist/{player}` with `expectedGeneration`, `GET whitelist/changes` |
| `config/server-properties` (`white-list`) | `PATCH whitelist {enforced}` |
| `GET console` | `GET console` |
| `POST console/command {expected_generation, line}` | `POST console {expectedGeneration, command}` |
| `GET metrics?resolution=&max_points=` | `GET metrics?step=` |
| `metrics/current` | the server summary's `metrics` |
| `metrics/policy` | `GET`/`PATCH metrics/settings` |
| `metrics/capture` | `GET metrics/capture` |
| `users`, `users/{id}/roles`, `users/{id}/overrides` | `members`, `members/{id}/roles`, `members/{id}/overrides` |
| `roles`, `roles/capabilities`, `roles/{id}`, `roles/{id}/reset` | same paths; `If-Match` instead of `expected_version` |
| `invitations`, `invitations/{id}` | same paths, camelCase bodies |
| `devices`, `users/{id}/devices` | `devices`, `members/{id}/devices` |
| `access-sources` | `GET`/`PATCH access-sources` with `If-Match` (revision) |

The old routes answer `410 legacy_endpoint_removed`, except the old
`users`, `roles`, `invitations` and `devices` routes, which the Host still
answers.

### Per-server streams

Use a Host session bearer to open the WebSocket. Console and metrics have
no query. File follow requires a form-encoded relative `path` and accepts
the last byte `cursor`. The routes still check `console.read`, `metrics.view`
and `files.read` respectively. Framing, redaction, cursor and reconnect
behavior stay the same. Wrong methods return `405` with `Allow: GET`.

| Older Host path | v1 used by clients |
|---|---|
| `GET manage/console/stream` | `GET console/stream` |
| `GET manage/files/follow` | `GET files/follow` |
| `GET manage/metrics/stream` | `GET metrics/stream` |

## Content, automations and notifications

The Host advertises `server-content-v1`, `server-automation-v1` and
`server-notifications-v1` in `GET /v1/host`. All paths are under
`/v1/servers/{id}`. Lists are `{items, next}`. A stranger gets
`404 server_not_found` and a role without the permission gets
`403 management_forbidden`. Changes are held while a Host update cuts over,
as on the old routes.

### Content

Content is mods, plugins, resource packs, shaders and datapacks. An item is
named by its path, percent-encoded as one segment (`itemId`
`mods%2Fsodium.jar`). Every call needs `content.install`; a change also
needs the file permission it uses on that path.

- `GET content?view=&limit=&cursor=` returns `{items, next,
  minecraftVersion, software, deferredWrites, needsRestart, truncated,
  capabilities}` with a strong `ETag`. An item is `{itemId, kind, path,
  filename, size, enabled, sha256, provider, displayProvider, declared,
  modpackOwned, pending, pendingOperationId, pendingError}`. `view=summary`
  skips hashing and archive metadata (fast first paint); the default is
  `full`. `limit` is 1 to 500 (default 200). A file added, removed or
  renamed between pages makes the cursor `409 cursor_stale`.
- `GET content/{itemId}` returns one item in full; its `ETag` is the
  item's SHA-256.
- `POST content {kind?, provider, projectId, versionId}` with an
  `Idempotency-Key` downloads a provider's file and adds it.
- `PATCH content/{itemId} {enabled}` with `If-Match: "<sha256>"` and an
  `Idempotency-Key` renames a file to or from `.disabled`. Datapacks are
  toggled through the world (`409 content_datapack_toggle_requires_world`);
  asking for the state it is already in is `409 content_unchanged`.
- `DELETE content/{itemId}` with `If-Match: "<sha256>"` and an
  `Idempotency-Key` moves the file to the trash (`result.trashId`; Undo is
  `POST trash/{trashId}/restore`) or a datapack folder to `content-trash/`
  (`result.trashPath`). Audited as `content.remove`.
- `POST content/{itemId}/identify` returns `{itemId, provider}` (`null` when
  no provider knows the file).
- Without `If-Match` a change is `428 precondition_required`; a stale hash
  is `412 precondition_failed` with `currentSha256`. The hash is checked
  before anything is staged. The same request sent again with the same
  key returns the first result.

Each change is one operation, `content-<changeId>` (kind `content.install`,
`content.update`, `content.remove`, `content.enable` or `content.disable`).
While the game is stopped it applies at once and the reply is `200` with
the operation (`state` `succeeded`). While the game runs it waits for the
game to stop: `202` with the operation (`state` `queued`) and its
`Location`. `POST operations/{id}/cancel` drops a waiting change; once
applied, cancelling answers `200` with nothing to stop. A waiting change
whose last try failed stays `queued` with `outcome.code` and is tried again
at the next stop. Content changes keep no timestamps (`createdAtMs` is
`null`). `GET operations?kind=content` (or one of the kinds above) lists
them with the usual `state`, `actor=me`, `order` and `cursor` filters.

#### Updates: POST content/plans, then POST content/plans/{planId}/apply

`POST content/plans {updates: [{itemId, sha256, provider, projectId,
versionId}]}` (1 to 32 items) changes nothing. It returns `201 {planId,
digest, expiresAt, changes: [{itemId, path, contentKind, from: {sha256},
to: {provider, projectId, versionId, filename, size}}]}` with the digest as
its `ETag`. An item whose hash is not `sha256` is `412 precondition_failed`
with `itemId` and `currentSha256`. The launcher shows `changes` as the
review; the review is the confirmation.

`POST content/plans/{planId}/apply` with `If-Match: "<digest>"` updates
exactly the reviewed items, each as a `content.update` operation, and
returns `{planId, operations}` (`202` if any waits for the game to stop,
else `200`). It is audited as `content.update`. Without `If-Match` it is
`428`; another digest is `412 precondition_failed`; an item changed since
the review is `412 plan_stale`. A plan lasts 10 minutes; after that it is
`410 plan_expired` for 30 more, then `404 plan_not_found`. Only its maker
can apply it. Applying again returns the same operations. Plans live in
the Agent's memory: at most 4 per caller and 32 per server, lost on
restart.

### Automations

- `GET automations?limit=&cursor=` returns `{items, next}`, each
  `{automationId, name, enabled, executionPrincipalId, trigger,
  createdAtMs, updatedAtMs, revision, links}`. Needs `automation.view`.
- `GET automations/{id}` adds `definition`; its `ETag` is the revision.
- `POST automations {name, executionPrincipalId, definition, enabled?}`
  with an `Idempotency-Key` returns `201` with the automation and its
  `Location`.
- `PATCH automations/{id}` with `If-Match: "<revision>"` changes any of
  `{name, executionPrincipalId, definition, enabled}` in one change.
  Sending the same change under the same revision again answers the same.
- `DELETE automations/{id}` with `If-Match: "<revision>"` returns `204`.
  It is audited as `automation.delete`; its runs stay in the operations
  collection.
- `POST automations/{id}/run` with an `Idempotency-Key` starts a manual
  automation: `202` with the run and its `Location`. A paused or
  non-manual automation is `409 automation_conflict`; one whose last run is
  still going is `409 automation_run_skipped`.
- Changes need `automation.manage`. A stale revision is
  `412 precondition_failed`; without `If-Match` it is `428`.

A definition is the same schema as before with camelCase member names
(`utcOffsetMinutes`, `missedPolicy`, `timeoutSecs`, `retries.maxRetries`,
`retries.backoffSecs`, `onSuccess`, `onFailure`, `stepId`, `thenStep`).
Values (such as `kind` names) are unchanged, and script `params` and a
branch's `value` pass through as given. A snake_case member name is `400`.

Runs are operations, `automation-<runId>`, kind `automation`:
`GET operations?kind=automation&workflow=<automationId>` lists them
(`actor=me` means runs that act as the caller). The summary carries
`automationId`, `automationRevision`, `trigger`, `currentStep`, `attempt`
and `nextWakeAtMs`; reading one run adds `details.definition`, the
definition it ran. `GET operations/{id}/steps?limit=&cursor=` returns the
step attempts `{index, attempt, state, operationReference, output,
errorCode, startedAtMs, finishedAtMs}`. A suspended run is
`recovery_required` with `recovery.choices: ["discard"]`;
`POST operations/{id}/resolve {"choice": "discard"}` drops it (audited as
`automation.discard`). A run cannot be cancelled part-way
(`409 operation_not_cancellable`); once it has finished, cancelling answers
`200`.

### Notifications

- `GET notifications?unread=&limit=&cursor=` returns `{items, next, resume,
  unreadCount, oldestCursor}`, oldest first. An item is `{id, cursor,
  createdAtMs, severity, title, body, source, read, acknowledged}`.
  `next` continues a full page; ask with `cursor=<resume>` later for newer
  entries. `oldestCursor` above an item you last saw means retention
  removed some. `unread=true` lists only unread ones. Needs
  `notifications.view`.
- `POST notifications/read {upTo}` marks everything up to and including
  that item `cursor` read for the caller, on all their devices, and
  returns `{upTo, unreadCount}`. Sending it again changes nothing.
- `GET notifications/settings` returns `{configurable: false, delivery}`:
  how external alerts are being delivered. Alert sinks are set up on the
  Host itself, so there is no `PATCH` (`405`, `Allow: GET`).
- Notifications are made by the Agent and by automation `notify` steps;
  there is no route to post one.

### Old routes

| old `manage/` route | v1 |
|---|---|
| `GET content` | `GET content` (paged, camelCase) |
| `POST content/install` | `POST content` |
| `POST content/update {path, expected_sha256, ...}` | `POST content/plans`, then `POST content/plans/{planId}/apply` |
| `POST content/mutate {action: enable, disable}` | `PATCH content/{itemId} {enabled}` with `If-Match` |
| `POST content/mutate {action: remove}` | `DELETE content/{itemId}` with `If-Match` |
| `POST content/cancel {id}` | `POST operations/content-<id>/cancel` |
| `POST content/identify {path}` | `POST content/{itemId}/identify` |
| `automation/workflows` | `GET`/`POST automations` |
| `PUT`/`DELETE automation/workflows/{id}` (`expected_revision`) | `PATCH`/`DELETE automations/{id}` with `If-Match` |
| `POST automation/workflows/{id}/enabled` | `PATCH automations/{id} {enabled}` |
| `POST automation/workflows/{id}/run` | `POST automations/{id}/run` |
| `automation/runs`, `automation/workflows/{id}/runs` | `GET operations?kind=automation[&workflow=]` |
| `automation/runs/{id}`, `automation/runs/{id}/steps` | `GET operations/automation-<id>`, `GET operations/automation-<id>/steps` |
| `POST automation/runs/{id}/discard` | `POST operations/automation-<id>/resolve {"choice": "discard"}` |
| `GET notifications`, `notifications/unread` | `GET notifications` (`unreadCount`, `unread=true`) |
| `POST notifications/read {ids}` | `POST notifications/read {upTo}` |
| `GET notifications/delivery` | `GET notifications/settings` |
| `POST notifications/acknowledge {ids}` | retired on the Host (`410 legacy_endpoint_removed`); mark-read covers the inbox |

The old routes answer `410 legacy_endpoint_removed`.

## Removed servers

The Host advertises `removed-servers-v1` in `GET /v1/host`. The old
`DELETE /v1/host/servers/{id}` (with `confirmName` and `permanently`) and
`/v1/host/servers/removed*` routes are retired (`410 legacy_endpoint_removed`).
Errors are problem details.

### DELETE /v1/servers/{id}

Removes a server. Always soft: there is no body, no typed name and no
`permanently`. The Host stops the server's worker, moves its folder to the
removed servers and keeps it for the Host's retention (`removedServerRetentionDays`).
Needs `host.servers.remove` (and, for someone who is not an owner, a role on
that server), is refused with `409 host_update_preparing` while an update
prepares, and is audited as `server.remove` before it runs. A body or query
is `400 invalid_request`. An optional `Idempotency-Key` (a UUID) makes a
retry return the same removal; without one a repeat answers
`404 server_not_found`. The old busy codes (`409 server_busy`) stay.

Returns `200` with the removal:
`{removalId, serverId, revision, removedAt, purgeAfter}`. `removalId` is the
server's id (a server has at most one removal at a time). `revision` names
this removal: removing the same server again after a restore gives a new one.
`purgeAfter` is when the Host deletes it for good. The launcher offers Undo,
which is the restore below.

### GET /v1/removed-servers

Lists removed servers, newest first: `{items, next}`, `cursor=` for the next
page (100 per page). Needs `host.servers.purge`. Items:
`{removalId, serverId, revision, name, removedAt, purgeAfter, removedBy,
state, bytes, minecraftVersion, software}`. `state` is `restorable` or
`purging`. `revision` is the item's validator for restore and purge.

### POST /v1/removed-servers/{removalId}/restore

The Undo. Brings the server back stopped. Body: none, or
`{name?, gamePort?}`; the Host picks a free name (`Name (restored)`) and port
when the old ones are taken. Needs an `Idempotency-Key` (a UUID,
`400 idempotency_key_required`); the same key returns the same receipt.
`If-Match: "<revision>"` is optional; when given, a different removal is
`412 precondition_failed`. Host owners only: removal drops the server's
memberships, so a restored server has only its owners until roles are given
again. Returns `200 {removalId, serverId, name, gamePort, restoredAt}`.
`404 removal_not_found`, `410 removal_gone` once purged, `409 purging`.

### DELETE /v1/removed-servers/{removalId}

Deletes a removed server for good (purge). Needs `host.servers.purge`, its
own Host capability: owners hold it, and it can be delegated apart from
`host.servers.remove`. `If-Match: "<revision>"` is required (missing:
`428 precondition_required`; another removal: `412 precondition_failed`), and
is checked in the Host write that queues the purge, so a purge read before a
restore cannot reach a later removal of the same server. `keepBackups=false`
in the query also deletes the server's local backup repository; by default
it is kept under `retained-backups`. No body. Audited as `server.purge`
before it runs, even when refused.

Returns `202 {removalId, serverId, revision, purgeStartedAt, keepBackups,
bytes}`; the Host deletes the files in the background. A repeat finds it
`409 purging`, or `410 removal_gone` when done: both mean the purge
happened.

## Storage cleanup

The Host advertises `storage-cleanup-v1` in `GET /v1/host`. Host owners only.
`GET /v1/host/storage` (usage from the last background measurement) and
`POST /v1/host/storage/measure` are unchanged. The old
`POST /v1/host/storage/cleanup` is retired (`410 legacy_endpoint_removed`): its live run
measured again and cleaned whatever was there then, while v1 applies the plan
that was reviewed.

### POST /v1/host/storage/plans

Body: `{targets}` (1 to 100), each one of
`{kind:"removed", serverId}`, `{kind:"trash", serverId}`,
`{kind:"logs", serverId, olderThanDays}` or `{kind:"cache", cache}`
(`java`, `softwareDownloads`, `catalogue`, `packStaging`, `temp`).
`serverId` is a server id or `all`. There is no typed name. Nothing changes.

Returns `201 {planId, digest, expiresAt, changes, bytes}` with
`ETag: "<digest>"`. `all` is resolved now, so `changes` names each server:
`{target, name, bytes, skipped?}` with `skipped` one of `inUse`, `notFound`,
`busy`. Log ages count from the moment of planning. `expiresAt` is in ms; a
plan lasts 10 minutes. Plans live in the Host's memory (lost on restart) and
are bounded: 4 per account, 32 in all, the oldest dropped first.

### POST /v1/host/storage/plans/{planId}/apply

No body (or `{}`). `If-Match: "<digest>"` is required
(`428 precondition_required`; another digest `412 precondition_failed`).
Synchronous: `200 {planId, changes, bytes}`. Purging removed servers is
queued as above and finishes in the background; trash and logs are deleted
before the reply. Audited as `storage.cleanup` before it runs.

- The apply cleans exactly the plan's targets. In the same Host write it
  measures them again; if anything differs from the plan's `changes` (a
  removed server restored, trash added, a server busy), it is
  `412 plan_stale` and nothing changes. Make a new plan.
- An expired plan is `410 plan_expired` for 30 minutes after it expires, then
  forgotten (`404 plan_not_found`). Make a new plan.
- An unknown plan, or another account's, is `404 plan_not_found`.
- Applying a plan again returns the first result and does nothing more.

## Creating and importing servers

The Host advertises `server-create-v1` in `GET /v1/host` when it can import
folders, and `catalogue-v1` when it can also create servers. The old
`/v1/host/creates/*`, `/v1/host/imports/*`, `/v1/host/folders/{roots,resolve,list,check}`
and `/v1/host/catalogue/*` routes are retired (`410 legacy_endpoint_removed`).
Errors are problem details. The EULA is never part of a create request: it
is accepted, or not, when the reviewed operation is applied.

### POST /v1/servers

Starts one Host operation that plans, waits for review and then applies.
Needs `host.servers.create` (owners hold it); importing a folder stays with
Host owners. Refused with `409 host_update_preparing` while an update
prepares. Needs an `Idempotency-Key` (16 to 128 visible ASCII characters,
`400 idempotency_key_required`): the same key and body return the same
operation, another body is `409 idempotency_conflict`. Receipts live in
the Host's memory for 24 hours (lost on restart).

The body is camelCase with no unknown fields; fields of another source are
`400 invalid_request`.

| `source` | fields |
|---|---|
| `new` | `name`, `minecraftVersion`, `software`, `gamePort`, `memoryMiB` |
| `modpack` | `name`, `provider`, `projectId`, `versionId`, `gamePort`, `memoryMiB` |
| `upload` | `name`, `uploadId` (a finished Host upload below), `gamePort`, `memoryMiB` |
| `restore` | `name`, `sourceId` (from `GET /v1/catalogue/restore-sources`), `gamePort`, `memoryMiB` |
| `import` | `name`, `path` (absolute) or `folderToken`, `launchChoice?`, `gamePort`, `memoryMiB` |

An import `path` is checked as `GET /v1/host/folders?path=` would; a
folder that is not ok is `400` with its folder code. Returns `202` with the
operation and `Location: /v1/host/operations/{operationId}`.

### Host operations: /v1/host/operations/{operationId}

`operationId` is `create-<uuid>` or `import-<uuid>`. An unknown or
malformed id is `404 operation_not_found`. Jobs stay bound to the account
and device that planned them, as before. Import operations stay with Host
owners.

`GET` returns `{operationId, kind, state, phase, error, progress, review,
serverId, cancellable, links}`. `kind` is `server.create` or
`server.import`. `state` is `planning`, `review`, `applying`, `ready`,
`starting`, `online`, `blocked`, `failed`, `cancelled` or `interrupted`.
`review` (in `review`) holds the plan's `summary`, `warnings`, `expiresAt`
and its `digest`.

- `POST apply` with `If-Match: "<digest>"` (missing: `428
  precondition_required`; another digest or a used one: `412
  precondition_failed`) and an `Idempotency-Key`. Body:
  `{acknowledgedWarnings, eulaAccepted, sourceStoppedConfirmed?}`
  (`sourceStoppedConfirmed` for imports only). `400 eula_required`,
  `400 warnings_unacknowledged`, `400 source_stop_confirmation_required`;
  an expired review is `410 plan_expired`. Returns `202` with the
  operation. A retry with the same key is the same apply.
- `POST start` starts the created server (`202`); before it exists,
  `409 operation_conflict`.
- `POST resolve {choice:"resume"}` resumes an interrupted operation
  (`202`). Other choices are `409 recovery_choice_unavailable`. Resuming
  is not audited: it continues work the owner already applied.
- `POST cancel` (no body or `{}`) returns `200` with the operation. It is
  allowed while an update prepares; apply, start and resolve are not.

There is no list of operations yet: the job store has none.

### Host uploads: /v1/host/uploads

Uploads before a server exists, for `source:"upload"`. Host owners only,
never held by an update fence (the create that uses it is). Same steps as
the per-server uploads:

- `POST /v1/host/uploads {purpose:"serverCreate", size, sha256?}` returns
  `201` with the upload and `Location`. Other purposes are
  `400 upload_purpose_unsupported`; more than 2 GiB is
  `413 request_too_large`. At most 4 unfinished uploads per device, and the
  Host's 16 staging slots; when full, `503 create_jobs_saturated` with
  `Retry-After`.
- `PUT /v1/host/uploads/{uploadId}` with `Content-Range: bytes a-b/size`
  and up to 16 MiB of body, streamed to a private file. A chunk may repeat
  bytes already received if they match; a gap or different bytes are
  `409 upload_offset_conflict`, as is a chunk while another is streaming.
  The last byte finishes the upload; a `sha256` that does not match drops
  it (`409 upload_incomplete`).
- `GET` returns `{uploadId, purpose, size, received, complete, sha256,
  chunkSize, expiresAt}` (ms); `DELETE` discards it (`204`).

An unfinished upload lives in the Host's memory for 6 hours (lost on
restart). A finished one is kept for 24 hours for the device that sent it.
Another device sees `404 upload_not_found`.

### GET /v1/host/folders

The import picker. Host owners only. Query, one form at a time:

- none: the import roots, `{items:[{rootId, label, path, readable, kind}], next, revision}`;
- `root=<rootId>&path=<relative>?` or `folderToken=<token>`, with `cursor`:
  a folder, `{path, status, folderToken, remediationCommand, items, next}`,
  100 entries a page. Items are `{name, path, folderToken, readable,
  looksLikeServer, remediationCommand}`;
- `path=<absolute>`: a typed path, the same shape.

For a typed `path`, `status` is `ok`, `permission_needed`, `not_found`,
`not_directory` or `protected` (as the old `folders/check`), and a folder
that is not ok is `200` with no items. With `root` or `folderToken` the
folder must be there: refusals are problems as on the old
`folders/resolve` and `folders/list` (`404 folder_not_found`,
`400 folder_protected`, `400 folder_token_expired`, ...). A relative
`path` on its own, `..` or a bad cursor are `400` (`folder_path_invalid`,
`folder_cursor_invalid`); an unknown root is `404 import_root_unknown`.
Repeated or unknown parameters are `400 invalid_request`. Folder tokens
are bound to the owner's account and device.

Also for imports, Host owners only:
`GET /v1/host/folders/candidates` (`{items, warnings, next}`),
`GET /v1/host/folders/inspection?path=|folderToken=&gamePort=` and
`GET /v1/host/resources?gamePort=&memoryMiB=` (`{memory, port}`).

### Catalogue: /v1/catalogue/*

For whoever may create servers (`host.servers.create`).

| v1 | old |
|---|---|
| `GET /v1/catalogue/minecraft` → `{items, next, latestStable}`, strong `ETag` | `GET /v1/host/catalogue/minecraft` |
| `GET /v1/catalogue/software?minecraftVersion=` → `{minecraftVersion, items, next}`, strong `ETag` | `GET /v1/host/catalogue/software` |
| `GET /v1/catalogue/defaults` | `GET /v1/host/creates/defaults` |
| `GET /v1/catalogue/restore-sources` → `{items, next}` | `GET /v1/host/creates/restore-sources` |

### Mapping

| old | v1 |
|---|---|
| `POST creates/plan`, `POST imports/plan` | `POST /v1/servers` |
| `POST creates/apply`, `POST imports/apply` (`confirmation` in the body) | `POST /v1/host/operations/{id}/apply` (`If-Match: "<digest>"`) |
| `GET creates/jobs/{id}`, `GET imports/jobs/{id}` | `GET /v1/host/operations/{id}` |
| `POST …/jobs/{id}/cancel` | `POST /v1/host/operations/{id}/cancel` |
| `POST …/jobs/{id}/resume` | `POST /v1/host/operations/{id}/resolve {choice:"resume"}` |
| `POST …/jobs/{id}/start` | `POST /v1/host/operations/{id}/start` |
| `POST creates/uploads` (one streamed body) | `POST /v1/host/uploads`, then `PUT` chunks |
| `GET folders/roots`, `POST folders/resolve`, `POST folders/list`, `POST folders/check` | `GET /v1/host/folders` |
| `GET imports/candidates`, `POST imports/inspect`, `POST imports/resources` | `GET /v1/host/folders/candidates`, `GET /v1/host/folders/inspection`, `GET /v1/host/resources` |

## Host people and roles

The Host advertises `host-people-v1`. Same permissions as the old
`/v1/host/manage/*` routes, which now answer `410 legacy_endpoint_removed`:
the handler checks Host access (`host.view`, `host.access.manage`,
`host.presets.manage`), and a refusal is `403 management_forbidden`. A
query is `400 invalid_request`.

| v1 | old |
|---|---|
| `GET /v1/host/people` → `{items, next, revision}`, `ETag` | `GET manage/people` |
| `PUT /v1/host/people/{accountId}/capabilities {capabilities}` → `{person, revision}` | `PUT manage/people/{id}/capabilities` |
| `GET /v1/host/people/{accountId}/memberships` → `{items, next, revision}` | `GET manage/people/{id}/memberships` |
| `PUT /v1/host/people/{accountId}/memberships/{serverId} {roleId}` (null removes) → `{serverId, roleId, revision}` | `PUT manage/people/{id}/memberships/{serverId}` |
| `GET /v1/host/roles` → `{items, next, revision}` | `GET manage/role-presets` |
| `GET /v1/host/roles/capabilities` → `{items, next}` | `GET manage/capabilities` |
| `POST /v1/host/roles {serverId, roleId, defaultForNewServers?}` → `201 {role, revision}` | `POST manage/role-presets` |
| `PATCH /v1/host/roles/{id}` → `{role, revision}` | `PATCH manage/role-presets/{id}` |
| `DELETE /v1/host/roles/{id}` → `{id, revision}` | `DELETE manage/role-presets/{id}` |
| `POST /v1/host/roles/{id}/apply {serverId}` → `{serverId, serverRole, revision}` | `POST manage/role-presets/{id}/apply` |

Every change takes the Host revision in `If-Match: "<revision>"` instead of
`expectedVersion` (missing: `428 precondition_required`; stale:
`412 precondition_failed` with `currentRevision`). Changing a person's
capabilities, a membership and deleting a role are audited before they run
(`host.person.capabilities`, `host.person.membership`, `host.role.delete`).
An id that is not a UUID is `404 person_not_found` or `404 role_not_found`.

## GET /v1/host/audit

The Host advertises `host-audit-v1`. Host owners only: there is no Host
capability for it yet (`audit.view` is per server). Lists the destructive
calls the Host recorded before running them and the Host's change log,
newest first: `{items, next}`. `limit` 1 to 100 (default 50), `cursor=`
from `next`. Items: `{id, source, action, actor, deviceId, target, at,
status, revision}`. `source` is `call` (a destructive call, with its
`status`; refused calls are listed too) or `change` (a Host change, with
its `revision`). The call record keeps the newest 10,000.
`503 audit_unavailable` when the Host state cannot be read.

## Unchanged Host paths

Devices, link codes, owners and ownership keep their paths and success
bodies, except that `GET /v1/host/owners` and `GET /v1/host/devices` answer
`{items,next}` like every other list. Their errors are now problem details
(the old `{"error":{"code"}}` envelope's fields become extension members).
Link status errors (`/v1/host/links/*`) are problem details too; a caller
without a session (a PAKE link capability, or nothing) gets just `code` and
a generic `title`. Sessions, PAKE, accounts, claim, invites, sign-in,
discovery, `/v1/here` and updates are unchanged.

## Host events: GET /v1/events

The Host advertises `host-events-v1`. One Server-Sent Events stream per Host
session carries small change facts so a launcher can keep its snapshot (card
list, workspace summary, operations) fresh without polling. It replaces the
`/v1/host/realtime` stub (now `410 legacy_endpoint_removed`). The older
`GET /v1/host/update/events` is retired (`410 legacy_endpoint_removed`); its
notices arrive here as `host.update`. Console, file-follow and metrics samples stay on
their per-server streams.

Request: `GET /v1/events` with a Host session bearer, no query and no body,
and optionally `Last-Event-ID: <cursor>`. Other methods are `405` with
`Allow: GET`. A bad session is `401 invalid_session`. More than 64 open
streams on the Host, or 4 for one device, is `503 events_busy` with
`Retry-After`. Errors are problem details. Updates never hold the stream.

Each frame has an `id` (an opaque cursor), an `event` name and JSON `data`.
Cursors name the Host's run (epoch) and are bound to the device. Treat them
as opaque.

| event | data | who receives it |
|---|---|---|
| `ready` | `{resumed}` | everyone, once, after any replay |
| `reset` | `{reason}`: `gap`, `restart`, `cursor` or `permissions` | everyone; refetch the snapshot |
| `keepalive` | `{}` | everyone, every 15 s when idle |
| `server.state` | `{serverId, name, state, enabled, lifecycle, players: {online, max}, revision}` | callers who see the server; `players` counts are null without `status.view` |
| `server.added` | `{serverId, name}` | callers who see the server |
| `server.removed` | `{serverId}` | callers who saw the server |
| `operation.progress` | `{serverId, operationId, kind, state, progressPercent}` | `tasks.view` on the server |
| `operation.finished` | `{serverId, operationId, kind, state, outcome}` | `tasks.view` on the server |
| `resource.changed` | `{serverId, resource, revision}` | `status.view` on the server, or `pack.download` for `packSync` |
| `host.update` | `{event, data}`: what `/v1/host/update/events` sends | `host.view` |

`server.state` holds the card fields of `GET /v1/servers` that change by
themselves. Its `revision` increases on each change within one Host run: use
it to tell whether an open workspace summary (`GET /v1/servers/{id}`) is
stale. `resource` is one of `appearance`, `accessSources`, `roles`, `members`,
`properties`, `files`, `sleep`, `motd`, `backupSettings`, `backups`,
`software`, `java`, `pack`, `packSync`, `content`, `automations`, `players` and
`worlds`. Unknown names may be added; ignore them. Operations are the
server's operations journal (power, console commands, moderation and other
journal work). Detail stays on `GET operations/{opId}`. No event carries a
credential, an actor or a summary.

Starting and resuming:

- Without `Last-Event-ID`, the first frame is `ready` with the current
  cursor. Open the stream first, then read the snapshot. Apply events that
  arrive meanwhile on top of it. Every event can be applied more than once.
- With a cursor from this device in this Host run, the events after it
  that the caller may now see are replayed in order, then `ready
  {resumed:true}`. The Host keeps the last 512 events for up to 10 minutes.
  Superseded `server.state`, `operation.progress` and update status events are
  dropped from replay; only the latest is kept.
- A cursor beyond replay (`gap`), from before a Host restart (`restart`), or
  from another device or malformed (`cursor`) gets `reset` instead of
  `ready`. Refetch, then apply events from there.
- `reset {reason:"gap"}` also arrives mid-stream when the stream fell behind
  the Host's live fan-out.

Authority: a cursor proves ordering, never authority. Every delivery is
checked against the caller's current session and grants. When the caller
gains or loses a server, the stream sends `server.added` or `server.removed`
for them. When what they may do on a server they still see changes, or
their `host.view` changes, it sends `reset {reason:"permissions"}` and
filters later events by the new grants. A logout, an expired session or a
revoked device closes the stream promptly.

Bounds: one shared sampler per Host reads the registry, card status, the
newest operations and resource revisions once a second (sooner after a
change made through the API). It runs only while a stream is open.
Subscribers never sample. Each stream ends after 5 minutes; reconnect with
`Last-Event-ID`. A stream whose frame is not taken within 5 seconds is
dropped instead of buffered. A Host shutdown ends every stream.

| old | v1 |
|---|---|
| `GET /v1/host/realtime` (501) | `GET /v1/events` |
| `GET /v1/host/update/events` | `host.update` on `GET /v1/events` (old path retired: `410 legacy_endpoint_removed`) |
| polling `GET /v1/servers` and `GET /v1/servers/{id}` for status | `server.state`, with polling as the fallback |
| per-server `resources.changed` notices | `resource.changed` |
