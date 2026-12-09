//! Durable content intents. Live effects reuse the file journal and its trash.
use super::*;
use crate::content::{
    ContentCapabilities, ContentChange, ContentEntry, ContentInventory, ContentKind,
    ContentMutation, ContentProvider, DeclaredMetadata, UreqProviderClient,
};
use crate::packs::payload::{Payload, Store};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, io::Seek};

const MAX_PENDING: i64 = vesta_protocol::pack::catalogue::MAX_FILES as i64;
static CONTENT_ADMISSION: std::sync::Mutex<()> = std::sync::Mutex::new(());
const IDENTIFICATION_BATCH: usize = 32;
const IDENTIFICATION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
const INVENTORY_HASH_BYTES: u64 = 64 * 1024 * 1024;
const INVENTORY_HASH_FILES: usize = 128;

pub(super) struct HashWork {
    path: String,
    version: String,
    offset: u64,
    digest: Sha256,
}

#[derive(Default)]
pub(super) struct IdentificationState {
    running: bool,
    completed: Option<std::time::Instant>,
}

struct ContentObservation {
    path: RelativePath,
    identity: String,
    modified: SystemTime,
    size: u64,
    sha256: String,
    sha512: String,
}

impl ContentObservation {
    fn matches(&self, file: &std::fs::File) -> Result<bool> {
        let metadata = file.metadata().map_err(io_error)?;
        Ok(metadata.len() == self.size
            && metadata.modified().map_err(io_error)? == self.modified
            && native::file_identity(file)? == self.identity)
    }
}
const MAX_STAGED: i64 = 128 * 1024 * 1024;
const MAX_CONTENT_STAGED_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(test)]
thread_local! {
    pub(super) static METADATA_AFTER_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}
pub(super) fn initialize(db: &StateDatabase) -> Result<()> {
    db.write(|c| c.execute_batch("CREATE TABLE IF NOT EXISTS server_content_changes (
        id TEXT PRIMARY KEY, principal TEXT NOT NULL, device TEXT NOT NULL, request_key TEXT NOT NULL,
        request_hash TEXT NOT NULL, change_json TEXT NOT NULL, bytes BLOB NOT NULL,
        state TEXT NOT NULL, error TEXT, UNIQUE(principal,device,request_key));
        CREATE TABLE IF NOT EXISTS server_content_provenance(path TEXT PRIMARY KEY, sha256 TEXT NOT NULL, provider_json TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS server_content_hashes(hash TEXT PRIMARY KEY, provider_json TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS server_content_validators(path TEXT PRIMARY KEY, version TEXT NOT NULL, sha256 TEXT NOT NULL);").map_err(Into::into))?;
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
struct Change {
    #[serde(default)]
    pack_file: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload: Option<crate::packs::payload::Payload>,
    #[serde(default)]
    folder: bool,
    kind: ContentKind,
    action: String,
    path: String,
    target: Option<String>,
    expected: Option<String>,
    provider: Option<ContentProvider>,
}
impl Change {
    fn authority(&self) -> Vec<(String, String)> {
        let cap = match self.action.as_str() {
            "remove" => Capability::FilesDelete,
            "enable" | "disable" | "rotate" => Capability::FilesRename,
            "update" => Capability::FilesOverwrite,
            _ => Capability::FilesCreate,
        };
        let mut authority = vec![
            (Capability::ContentInstall.id().into(), String::new()),
            (cap.id().into(), self.path.clone()),
        ];
        if let Some(target) = &self.target {
            authority.push((cap.id().into(), target.clone()));
        }
        authority
    }
}
impl FileBrowser {
    pub(crate) fn pack_jar_side_reader(
        reader: impl std::io::Read + std::io::Seek,
    ) -> Option<String> {
        jar_metadata(reader).ok().flatten().and_then(|m| m.side)
    }

    pub(crate) fn pack_admission(&self) -> Result<std::sync::MutexGuard<'static, ()>> {
        CONTENT_ADMISSION.lock().map_err(|_| FileError::Unavailable)
    }
    // Parent admission needs the directory itself, not a listing of every sibling
    // for every file in a pack. Resolve and authorize afresh; never cache path trust.
    pub(super) fn pack_parent(&self, subject: &Subject, path: &RelativePath) -> Result<()> {
        self.db
            .read_with(|snapshot| {
                let policy = identity::policy_in(
                    snapshot.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(subject),
                )?;
                authorize(&policy, Capability::FilesList, &path.resource())?;
                let checked = self.root.resolve(Some(path))?;
                authorize(&policy, Capability::FilesList, &checked.resource)?;
                if !checked.metadata.is_dir() {
                    return Err(FileError::NotDirectory);
                }
                Ok(())
            })
            .map_err(FileError::from)
    }
    /// Insert a reviewed pack atomically with its receipt; always wait for restart.
    #[allow(clippy::type_complexity)]
    pub(crate) fn stage_pack_in(
        &self,
        c: &rusqlite::Connection,
        subject: &Subject,
        key: &str,
        files: &[(String, Option<String>, Vec<u8>, Option<ContentProvider>)],
    ) -> Result<Vec<String>> {
        self.stage_pack_bytes_in(c, subject, key, files, None)
    }
    #[allow(clippy::type_complexity)]
    pub(crate) fn stage_pack_payloads_in(
        &self,
        c: &rusqlite::Connection,
        subject: &Subject,
        key: &str,
        files: &[(
            String,
            Option<String>,
            crate::packs::payload::Payload,
            Option<ContentProvider>,
        )],
    ) -> Result<Vec<String>> {
        let rows: Vec<_> = files
            .iter()
            .map(|(p, e, _, r)| (p.clone(), e.clone(), Vec::new(), r.clone()))
            .collect();
        let payloads: Vec<_> = files.iter().map(|(_, _, b, _)| b.clone()).collect();
        self.stage_pack_bytes_in(c, subject, key, &rows, Some(&payloads))
    }
    #[allow(clippy::type_complexity)]
    fn stage_pack_bytes_in(
        &self,
        c: &rusqlite::Connection,
        subject: &Subject,
        key: &str,
        files: &[(String, Option<String>, Vec<u8>, Option<ContentProvider>)],
        payloads: Option<&[crate::packs::payload::Payload]>,
    ) -> Result<Vec<String>> {
        let (count, size): (i64, i64) = c.query_row("SELECT count(*),coalesce(sum(length(bytes)),0) FROM server_content_changes WHERE state='pending'", [], |r| Ok((r.get(0)?,r.get(1)?)))?;
        // Spooled pack plans already carry acknowledged count/size warnings.
        // Keep the interactive in-memory staging limits for other callers.
        if payloads.is_none()
            && (count + files.len() as i64 > MAX_PENDING
                || size + files.iter().map(|f| f.2.len() as i64).sum::<i64>() > MAX_STAGED)
        {
            return Err(FileError::IntentsFull);
        }
        let mut ids = Vec::new();
        for (index, (path, expected, bytes, provider)) in files.iter().enumerate() {
            let change = Change {
                payload: payloads.map(|values| values[index].clone()),
                folder: false,
                pack_file: true,
                kind: ContentKind::Mod,
                action: if expected.is_some() {
                    "update"
                } else {
                    "install"
                }
                .into(),
                path: path.clone(),
                target: None,
                expected: expected.clone(),
                provider: provider.clone(),
            };
            self.validate_content_change(&change)?;
            if bytes.len() > MAX_WRITE_BYTES {
                return Err(FileError::TooLarge);
            }
            self.remote_authorize(c, subject, &change.authority())?;
            let busy: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM server_content_changes WHERE state='pending' AND json_extract(change_json,'$.path')=?)",[path],|r|r.get(0))?;
            if busy {
                return Err(FileError::Conflict(None));
            }
            let id = uuid::Uuid::new_v4().to_string();
            let raw = serde_json::to_string(&change).map_err(|_| FileError::Unavailable)?;
            c.execute(
                "INSERT INTO server_content_changes VALUES(?,?,?,?,?,?,?,'pending',NULL)",
                params![
                    id,
                    subject.principal.as_str(),
                    subject.device.as_str(),
                    format!("{key}-{index}"),
                    hex::encode(Sha256::digest([raw.as_bytes(), bytes].concat())),
                    raw,
                    bytes
                ],
            )?;
            content_audit(c, &self.audit, subject, "content.stage", &id)?;
            ids.push(id);
        }
        if !ids.is_empty() {
            self.content_barrier(true)?;
        }
        Ok(ids)
    }
    pub(crate) fn stage_pack_rotations_in(
        &self,
        c: &rusqlite::Connection,
        subject: &Subject,
        key: &str,
        rotations: &[(String, String, String)],
    ) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for (index, (path, target, hash)) in rotations.iter().enumerate() {
            let staged = self.stage_pack_in(
                c,
                subject,
                &format!("{key}-world-{index}"),
                &[(path.clone(), Some(hash.clone()), Vec::new(), None)],
            )?;
            let change = Change {
                payload: None,
                pack_file: true,
                folder: true,
                kind: ContentKind::Mod,
                action: "rotate".into(),
                path: path.clone(),
                target: Some(target.clone()),
                expected: Some(hash.clone()),
                provider: None,
            };
            RelativePath::parse(target)?;
            self.remote_authorize(c, subject, &change.authority())?;
            for id in &staged {
                c.execute(
                    "UPDATE server_content_changes SET change_json=? WHERE id=?",
                    params![
                        serde_json::to_string(&change).map_err(|_| FileError::Unavailable)?,
                        id
                    ],
                )?;
            }
            ids.extend(staged);
        }
        Ok(ids)
    }
    pub(crate) fn stage_pack_removals_in(
        &self,
        c: &rusqlite::Connection,
        subject: &Subject,
        key: &str,
        removals: &[(String, String)],
    ) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for (index, (path, hash)) in removals.iter().enumerate() {
            let change = Change {
                payload: None,
                pack_file: true,
                folder: false,
                kind: ContentKind::Mod,
                action: "remove".into(),
                path: path.clone(),
                target: None,
                expected: Some(hash.clone()),
                provider: None,
            };
            self.remote_authorize(c, subject, &change.authority())?;
            let batch = vec![(path.clone(), Some(hash.clone()), Vec::new(), None)];
            let staged = self.stage_pack_in(c, subject, &format!("{key}-{index}"), &batch)?;
            for id in &staged {
                c.execute(
                    "UPDATE server_content_changes SET change_json=? WHERE id=?",
                    params![
                        serde_json::to_string(&change).map_err(|_| FileError::Unavailable)?,
                        id
                    ],
                )?;
            }
            ids.extend(staged);
        }
        Ok(ids)
    }
    pub(crate) fn content_tree(&self, subject: &Subject, path: &str) -> Result<(String, u64)> {
        let mut work = vec![path.to_owned()];
        let mut entries = Vec::new();
        let mut total = 0u64;
        while let Some(path) = work.pop() {
            if entries.len() + work.len() > 4000 {
                return Err(FileError::TooLarge);
            }
            for entry in self
                .list(subject, Some(&RelativePath::parse(&path)?))?
                .entries
            {
                let path = format!("{path}/{}", entry.name);
                if entry.kind == EntryKind::Directory {
                    work.push(path.clone());
                    entries.push((path, String::new()));
                } else {
                    total = total.saturating_add(entry.size);
                    if total > 64 * 1024 * 1024 {
                        return Err(FileError::TooLarge);
                    }
                    let mut stream = self.open_stream(subject, &RelativePath::parse(&path)?)?;
                    let hash = hex::encode(stream.snapshot_digest(0, stream.size())?);
                    entries.push((path, hash));
                }
            }
        }
        entries.sort();
        let raw = serde_json::to_vec(&entries).map_err(|_| FileError::Unavailable)?;
        Ok((hex::encode(Sha256::digest(raw)), total))
    }
    /// Explicit opt-in observation, maximum one 16 MiB JAR and one 5s network call.
    pub fn content_identify(
        &self,
        subject: &Subject,
        path: &str,
    ) -> Result<Option<ContentProvider>> {
        self.check_global_authority(subject, Capability::ContentInstall)?;
        if content_path_kind(path).is_none() {
            return Err(FileError::InvalidPath);
        }
        let relative = RelativePath::parse(path)?;
        let mut stream = self.open_stream(subject, &relative)?;
        if stream.size() > MAX_WRITE_BYTES as u64 {
            return Err(FileError::TooLarge);
        }
        let mut sha512 = sha2::Sha512::new();
        let mut sha256 = Sha256::new();
        let mut cursor = 0;
        while cursor < stream.size() {
            let bytes = stream.read_chunk(cursor, FILE_CHUNK_BYTES)?;
            cursor += bytes.len() as u64;
            sha512.update(&bytes);
            sha256.update(&bytes);
        }
        if !stream.unchanged()? {
            return Err(FileError::Conflict(None));
        }
        let hash = hex::encode(sha512.finalize());
        let digest = hex::encode(sha256.finalize());
        let provider = self
            .providers_for_hashes([hash.as_str()])?
            .remove(hash.as_str());
        self.reauthorize_stream(subject, &stream)?;
        if !stream.unchanged()? {
            return Err(FileError::Conflict(None));
        }
        self.record_provenance(path, &digest, provider.as_ref())?;
        Ok(provider)
    }

    /// Look up only uncached hashes. A stored null is a completed catalogue miss.
    fn providers_for_hashes<'a>(
        &self,
        hashes: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, ContentProvider>> {
        let hashes = hashes
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let cached = self.db.read(|c| {
            let mut query =
                c.prepare("SELECT provider_json FROM server_content_hashes WHERE hash=?")?;
            hashes
                .iter()
                .map(|&hash| {
                    query
                        .query_row([hash], |row| row.get::<_, String>(0))
                        .optional()
                        .map(|raw| (hash, raw))
                        .map_err(Into::into)
                })
                .collect::<vesta_state::Result<Vec<_>>>()
        })?;
        let mut found = BTreeMap::new();
        let mut uncached = Vec::new();
        for (hash, stored) in cached {
            if let Some(stored) = stored {
                if let Some(provider) =
                    serde_json::from_str(&stored).map_err(|_| FileError::Unavailable)?
                {
                    found.insert(hash.to_owned(), provider);
                }
            } else {
                uncached.push(hash);
            }
        }
        if !uncached.is_empty() {
            let checked = UreqProviderClient::new(None)
                .identify_sha512_batch(&uncached)
                .map_err(|_| FileError::Unavailable)?;
            self.db.write(|c| {
                for hash in uncached {
                    let raw = serde_json::to_string(&checked.get(hash))
                        .map_err(|_| vesta_state::StateError::new("content_metadata_invalid"))?;
                    c.execute("INSERT OR IGNORE INTO server_content_hashes VALUES(?,?)", params![hash, raw])?;
                }
                c.execute("DELETE FROM server_content_hashes WHERE rowid IN (SELECT rowid FROM server_content_hashes ORDER BY rowid LIMIT max(0,(SELECT count(*) FROM server_content_hashes)-1024))", [])?;
                Ok(())
            })?;
            found.extend(checked);
        }
        Ok(found)
    }

    fn record_provenance(
        &self,
        path: &str,
        digest: &str,
        provider: Option<&ContentProvider>,
    ) -> Result<()> {
        if let Some(provider) = provider {
            self.db.write(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO server_content_provenance VALUES(?,?,?)",
                    params![
                        path,
                        digest,
                        serde_json::to_string(provider).map_err(|_| {
                            vesta_state::StateError::new("content_metadata_invalid")
                        })?
                    ],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Start a server-owned identification pass for entries from the full inventory.
    pub fn identify_unknown_in_background(&self, inventory: &ContentInventory) {
        let Ok(mut state) = self.content_identification.lock() else {
            return;
        };
        if state.running
            || state
                .completed
                .is_some_and(|at| at.elapsed() < IDENTIFICATION_INTERVAL)
        {
            return;
        }
        let paths: Vec<_> = inventory
            .items
            .iter()
            .filter(|item| {
                content_path_kind(&item.path) == Some(item.kind)
                    && item.provider.is_none()
                    && item.display_provider.is_none()
                    && item.pending.is_none()
                    && item
                        .size
                        .parse::<u64>()
                        .is_ok_and(|size| size <= MAX_WRITE_BYTES as u64)
            })
            .map(|item| item.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        state.running = true;
        let files = self.clone();
        let spawned = std::thread::Builder::new()
            .name("content-identify".into())
            .spawn(move || {
                for batch in paths.chunks(IDENTIFICATION_BATCH) {
                    if files.identify_inventory_batch(batch).is_err() {
                        break;
                    }
                }
                if let Ok(mut state) = files.content_identification.lock() {
                    state.running = false;
                    state.completed = Some(std::time::Instant::now());
                }
            });
        if spawned.is_err() {
            state.running = false;
        }
    }

    fn identify_inventory_batch(&self, paths: &[String]) -> Result<()> {
        let observed = paths
            .iter()
            .filter_map(|path| self.observe_content(path).ok())
            .collect::<Vec<_>>();
        let found =
            self.providers_for_hashes(observed.iter().map(|entry| entry.sha512.as_str()))?;
        let matches = observed
            .into_iter()
            .filter_map(|entry| {
                let provider = found.get(&entry.sha512)?;
                let file = self.open_identification_file(&entry.path).ok()?;
                entry.matches(&file).ok()?.then_some((entry, provider))
            })
            .collect::<Vec<_>>();
        if matches.is_empty() {
            return Ok(());
        }
        self.db.write_with(|tx| -> Result<()> {
            for (entry, provider) in matches {
                tx.connection().execute(
                    "INSERT INTO server_content_provenance VALUES(?,?,?)
                     ON CONFLICT(path) DO UPDATE SET sha256=excluded.sha256, provider_json=excluded.provider_json
                     WHERE server_content_provenance.sha256<>excluded.sha256",
                    params![entry.path.as_str(), entry.sha256,
                        serde_json::to_string(provider).map_err(|_| FileError::Unavailable)?],
                )?;
            }
            Ok(())
        })?;
        Ok(())
    }

    fn open_identification_file(&self, path: &RelativePath) -> Result<std::fs::File> {
        if content_path_kind(path.as_str()).is_none() {
            return Err(FileError::InvalidPath);
        }
        let root = self.root.clone().remote(false);
        let checked = root.resolve(Some(path))?;
        let file = native::open_regular(&checked.path)?;
        let actual = native::actual_path(&file, &checked.path)?;
        if root.resource(&actual)? != path.resource() {
            return Err(FileError::LinkedPath);
        }
        #[cfg(target_os = "linux")]
        if !native::same_volume(root.raw_path(), &actual).unwrap_or(false) {
            return Err(FileError::LinkedPath);
        }
        Ok(file)
    }

    fn observe_content(&self, path: &str) -> Result<ContentObservation> {
        let relative = RelativePath::parse(path)?;
        let mut file = self.open_identification_file(&relative)?;
        let before = file.metadata().map_err(io_error)?;
        if before.len() > MAX_WRITE_BYTES as u64 {
            return Err(FileError::TooLarge);
        }
        let mut observed = ContentObservation {
            path: relative,
            identity: native::file_identity(&file)?,
            modified: before.modified().map_err(io_error)?,
            size: before.len(),
            sha256: String::new(),
            sha512: String::new(),
        };
        let mut sha512 = sha2::Sha512::new();
        let mut sha256 = Sha256::new();
        let mut buffer = vec![0u8; FILE_CHUNK_BYTES];
        let mut remaining = observed.size;
        while remaining > 0 {
            let length = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..length]).map_err(io_error)?;
            sha512.update(&buffer[..length]);
            sha256.update(&buffer[..length]);
            remaining -= length as u64;
        }
        if !observed.matches(&file)? {
            return Err(FileError::Conflict(None));
        }
        observed.sha512 = hex::encode(sha512.finalize());
        observed.sha256 = hex::encode(sha256.finalize());
        Ok(observed)
    }
    pub fn content_inventory(
        &self,
        subject: &Subject,
        software: Option<String>,
        minecraft_version: String,
        world: &crate::world::WorldStatus,
    ) -> Result<ContentInventory> {
        self.content_inventory_view(subject, software, minecraft_version, world, false)
    }

    fn inventory_validators(&self, subject: &Subject, items: &mut [ContentEntry]) -> Result<()> {
        let cached = self.db.read(|c| {
            let mut query =
                c.prepare("SELECT path,version,sha256 FROM server_content_validators")?;
            query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                    ))
                })?
                .collect::<rusqlite::Result<BTreeMap<_, _>>>()
                .map_err(Into::into)
        })?;
        let mut work = self.content_hash_work.try_lock().ok();
        let mut updated = Vec::new();
        let mut bytes_left = INVENTORY_HASH_BYTES;
        let mut files_left = INVENTORY_HASH_FILES;
        let pending = work
            .as_ref()
            .and_then(|slot| slot.as_ref())
            .and_then(|partial| items.iter().position(|item| item.path == partial.path));
        if pending.is_none()
            && let Some(slot) = &mut work
        {
            **slot = None;
        }
        // A large file can span requests. Resume it first, then spend the
        // remaining budget on misses in inventory order.
        let indices = pending
            .into_iter()
            .chain((0..items.len()).filter(|i| Some(*i) != pending));
        for index in indices {
            let item = &mut items[index];
            if item.sha256.is_some() {
                continue;
            }
            let relative = RelativePath::parse(&item.path)?;
            let can_hash = work.is_some() && bytes_left != 0 && files_left != 0;
            if !can_hash && !cached.contains_key(&item.path) {
                continue;
            }
            let Ok(mut stream) = self.open_content_stream(subject, &relative) else {
                continue;
            };
            if stream.size().to_string() != item.size {
                continue;
            }
            let observed = stream.content_version().ok();
            let Some(version) = observed.as_ref().filter(|version| version.reusable) else {
                // Recent change times and unavailable change times can still
                // serve a fresh digest within the request budget.
                if can_hash && stream.size() <= bytes_left {
                    bytes_left -= stream.size();
                    files_left -= 1;
                    item.sha256 = stream
                        .snapshot_digest(0, stream.size())
                        .ok()
                        .filter(|_| {
                            observed.as_ref().is_none_or(|before| {
                                stream
                                    .content_version()
                                    .is_ok_and(|after| after.key == before.key)
                            })
                        })
                        .map(hex::encode);
                }
                continue;
            };
            let version = &version.key;
            if let Some((known_version, hash)) = cached.get(&item.path)
                && known_version == version
            {
                item.sha256 = Some(hash.clone());
                continue;
            }
            if !can_hash {
                continue;
            }
            let Some(slot) = &mut work else { continue };
            let mut partial = slot
                .take()
                .filter(|partial| partial.path == item.path && &partial.version == version)
                .unwrap_or_else(|| HashWork {
                    path: item.path.clone(),
                    version: version.clone(),
                    offset: 0,
                    digest: Sha256::new(),
                });
            files_left -= 1;
            let end = partial.offset + bytes_left.min(stream.size() - partial.offset);
            let result = (|| -> Result<()> {
                while partial.offset < end {
                    let count = (end - partial.offset).min(FILE_CHUNK_BYTES as u64) as usize;
                    bytes_left -= count as u64;
                    let bytes = stream.read_chunk(partial.offset, count)?;
                    partial.digest.update(bytes);
                    partial.offset += count as u64;
                }
                Ok(())
            })();
            if result.is_err()
                || !stream
                    .content_version()
                    .is_ok_and(|current| &current.key == version)
            {
                continue;
            }
            if partial.offset == stream.size() {
                let hash = hex::encode(partial.digest.finalize());
                item.sha256 = Some(hash.clone());
                updated.push((item.path.clone(), version.clone(), hash));
            } else {
                **slot = Some(partial);
            }
        }
        if !updated.is_empty() {
            self.db.write(|c| {
                let mut insert = c.prepare("INSERT OR REPLACE INTO server_content_validators(path,version,sha256) VALUES (?1,?2,?3)")?;
                for (path, version, hash) in &updated {
                    insert.execute(params![path, version, hash])?;
                }
                c.execute(
                    "DELETE FROM server_content_validators WHERE rowid IN
                     (SELECT rowid FROM server_content_validators ORDER BY rowid DESC LIMIT -1 OFFSET ?1)",
                    [2 * vesta_protocol::pack::catalogue::MAX_FILES as i64],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Display-only listing: omit byte verification and JAR parsing on first paint.
    pub fn content_inventory_view(
        &self,
        subject: &Subject,
        software: Option<String>,
        minecraft_version: String,
        world: &crate::world::WorldStatus,
        summary: bool,
    ) -> Result<ContentInventory> {
        self.check_remote_surface(subject, &[Capability::FilesList, Capability::FilesRead])?;
        let mut items = Vec::new();
        let mut truncated = false;
        for (kind, dir) in [
            (ContentKind::Mod, "mods"),
            (ContentKind::Plugin, "plugins"),
            (ContentKind::ResourcePack, "resourcepacks"),
            (ContentKind::Shader, "shaderpacks"),
        ] {
            let listing = match self.list(subject, Some(&RelativePath::parse(dir)?)) {
                Ok(value) => value,
                Err(FileError::NotFound) => continue,
                Err(error) => return Err(error),
            };
            for entry in listing.entries {
                if entry.kind != EntryKind::File
                    || content_path_kind(&format!("{dir}/{}", entry.name)) != Some(kind)
                {
                    continue;
                }
                if items.len() >= vesta_protocol::pack::catalogue::MAX_FILES {
                    truncated = true;
                    break;
                }
                let path = format!("{dir}/{}", entry.name);
                let relative = RelativePath::parse(&path)?;
                let provider = None;
                // Declared side/name come from a bounded ZIP metadata read, independently
                // of the full-file hash budget used for provider provenance.
                let declared = if summary {
                    None
                } else {
                    self.content_metadata(subject, &relative).ok().flatten()
                };
                items.push(ContentEntry {
                    modpack_owned: false,
                    kind,
                    path,
                    filename: entry.name.clone(),
                    size: entry.size.to_string(),
                    enabled: Some(!entry.name.ends_with(".disabled")),
                    sha256: None,
                    provider,
                    display_provider: None,
                    declared,
                    pending: None,
                    pending_id: None,
                    pending_error: None,
                });
            }
        }
        for pack in &world.details.datapacks {
            let Some(path) = &pack.path else {
                continue;
            };
            let relative = RelativePath::parse(path)?;
            let checked = self.root.resolve(Some(&relative))?;
            let mut size = checked.metadata.len();
            let hash = if summary {
                None
            } else if checked.metadata.is_dir() {
                match self.content_tree(subject, path) {
                    Ok((hash, bytes)) => {
                        size = bytes;
                        Some(hash)
                    }
                    Err(FileError::TooLarge) => None,
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            let provider = None;
            items.push(ContentEntry {
                modpack_owned: false,
                kind: ContentKind::Datapack,
                path: path.clone(),
                filename: pack.name.clone(),
                size: size.to_string(),
                enabled: pack.enabled,
                sha256: hash,
                provider,
                display_provider: None,
                declared: None,
                pending: None,
                pending_id: None,
                pending_error: None,
            });
        }
        if !summary {
            self.inventory_validators(subject, &mut items)?;
        }
        // Reuse one read transaction and prepared statement for all verified
        // files. Never hold the database read while hashing or reading ZIPs.
        let provenance = self.db.read(|c| {
            let mut query = c.prepare(
                "SELECT sha256, provider_json FROM server_content_provenance WHERE path=?",
            )?;
            let mut rows = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let recorded = query
                    .query_row(params![item.path], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .optional()?;
                if let Some((hash, raw)) = recorded
                    && item.sha256.as_ref().is_none_or(|current| current == &hash)
                {
                    rows.push((index, raw));
                }
            }
            Ok(rows)
        })?;
        for (index, raw) in provenance {
            let provider = serde_json::from_str(&raw).map_err(|_| FileError::Unavailable)?;
            if items[index].sha256.is_some() {
                items[index].provider = Some(provider);
            } else {
                items[index].display_provider = Some(provider);
            }
        }
        let changes = self.db.read_with(|tx| {
            let mut q = tx.connection().prepare("SELECT id,change_json,error FROM server_content_changes WHERE state='pending' ORDER BY rowid LIMIT 65536")?;
            q.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?)))?.collect::<std::result::Result<Vec<_>,_>>().map_err(FileError::from)
        }).map_err(FileError::from)?;
        let mut positions: BTreeMap<_, _> = items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.path.clone(), index))
            .collect();
        let deferred_writes = changes.len();
        for (id, raw, error) in changes {
            let mut change: Change =
                serde_json::from_str(&raw).map_err(|_| FileError::Unavailable)?;
            if change.pack_file {
                let Some(kind) = content_path_kind(&change.path) else {
                    continue;
                };
                change.kind = kind;
            }
            // Pending paths and provider IDs obey the same scopes as live files.
            self.validate_content_change(&change)?;
            self.db
                .read_with(|tx| {
                    self.remote_authorize(
                        tx.connection(),
                        subject,
                        &[(Capability::FilesRead.id().into(), change.path.clone())],
                    )
                })
                .map_err(FileError::from)?;
            let index = positions.get(&change.path).copied();
            let item = if let Some(index) = index {
                &mut items[index]
            } else {
                positions.insert(change.path.clone(), items.len());
                items.push(ContentEntry {
                    modpack_owned: false,
                    kind: change.kind,
                    filename: change.path.rsplit('/').next().unwrap_or_default().into(),
                    path: change.path.clone(),
                    size: change
                        .payload
                        .as_ref()
                        .map_or_else(|| "0".into(), |p| p.size.to_string()),
                    enabled: None,
                    sha256: None,
                    provider: change.provider.clone(),
                    display_provider: None,
                    declared: None,
                    pending: None,
                    pending_id: None,
                    pending_error: None,
                });
                items.last_mut().ok_or(FileError::Unavailable)?
            };
            if !summary
                && is_jar(&change.path)
                && let Some(payload) = &change.payload
            {
                let store = crate::packs::payload::Store::open(&self.db)?;
                let _lease = store.lease()?;
                item.declared = store
                    .open_file(payload)
                    .ok()
                    .and_then(|file| jar_metadata(file).ok().flatten());
            }
            item.pending = Some(change.action);
            item.pending_id = Some(id);
            item.pending_error = error;
        }
        let ownership: BTreeMap<String,String> = self.db.read(|c| {
            let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='server_modpack_files')",[],|r|r.get(0))?;
            if !exists {return Ok(BTreeMap::new())}
            let mut q=c.prepare("SELECT path,sha256 FROM server_modpack_files")?;
            q.query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<std::result::Result<_,_>>().map_err(Into::into)
        })?;
        for item in &mut items {
            item.modpack_owned = ownership.contains_key(&item.path);
        }
        let policy = self
            .db
            .read_with(|tx| {
                identity::policy_in(
                    tx.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(subject),
                )
                .map_err(FileError::from)
            })
            .map_err(FileError::from)?;
        let content = policy.check(Capability::ContentInstall, None).allowed();
        // File capabilities are path-scoped: a check without a resource is always denied.
        // These flags only steer the UI; each write still checks its exact path.
        let has = |cap: Capability| {
            if cap.scoped() {
                policy.has_effective_capability(cap)
            } else {
                policy.check(cap, None).allowed()
            }
        };
        Ok(ContentInventory {
            deferred_writes,
            needs_restart: deferred_writes > 0,
            items,
            minecraft_version,
            truncated,
            capabilities: ContentCapabilities {
                list: true,
                install: content && has(Capability::FilesCreate),
                update: content && has(Capability::FilesOverwrite),
                remove: content && has(Capability::FilesDelete),
                toggle: content && has(Capability::FilesRename),
                cancel: content,
                datapack_toggle_offline: has(Capability::ConfigEdit)
                    && has(Capability::FilesOverwrite),
                datapack_toggle_running: has(Capability::ConfigEdit)
                    && has(Capability::ConsoleWrite),
                mods_supported: matches!(
                    software.as_deref(),
                    Some("fabric" | "quilt" | "forge" | "neoforge")
                ),
                plugins_supported: matches!(
                    software.as_deref(),
                    Some("paper" | "spigot" | "bukkit" | "purpur" | "folia")
                ),
            },
            software,
        })
    }
    pub(crate) fn content_provider(
        &self,
        path: &str,
        hash: &str,
    ) -> Result<Option<ContentProvider>> {
        let raw = self.db.read(|c| {
            c.query_row(
                "SELECT provider_json FROM server_content_provenance WHERE path=? AND sha256=?",
                params![path, hash],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into)
        })?;
        raw.map(|raw| serde_json::from_str(&raw).map_err(|_| FileError::Unavailable))
            .transpose()
    }
    pub fn content_metadata(
        &self,
        subject: &Subject,
        path: &RelativePath,
    ) -> Result<Option<DeclaredMetadata>> {
        #[cfg(test)]
        let audit_start = std::time::Instant::now();
        // Admission checks all submitted/canonical/handle scopes before ZIP parsing.
        let stream = self.open_stream(subject, path)?;
        #[cfg(test)]
        METADATA_AFTER_ADMISSION.with(|hook| {
            if let Some(action) = hook.borrow_mut().take() {
                action();
            }
        });
        if stream.size() > 256 * 1024 * 1024 {
            return Err(FileError::TooLarge);
        }
        let file = stream.into_metadata_reader();
        #[cfg(test)]
        let audit_parse = std::time::Instant::now();
        #[cfg(feature = "latency-probe")]
        let _zip_span = vesta_state::latency_probe::Span::new("metadata_zip");
        let metadata = jar_metadata(file);
        #[cfg(test)]
        if std::env::var_os("VESTA_AUDIT_TIMING").is_some() {
            eprintln!(
                "AUDIT_METADATA admission_ms={:.3} zip_ms={:.3}",
                audit_parse.duration_since(audit_start).as_secs_f64() * 1000.0,
                audit_parse.elapsed().as_secs_f64() * 1000.0
            );
        }
        metadata
    }
    pub fn content_mutate(
        &self,
        runtime: &crate::operations::RuntimeHandle,
        subject: &Subject,
        key: &str,
        mutation: ContentMutation,
    ) -> Result<ContentChange> {
        let (action, kind, path, expected) = match mutation {
            ContentMutation::Remove {
                kind,
                path,
                expected_sha256,
            } => ("remove", kind, path, expected_sha256),
            ContentMutation::Enable {
                kind,
                path,
                expected_sha256,
            } => ("enable", kind, path, expected_sha256),
            ContentMutation::Disable {
                kind,
                path,
                expected_sha256,
            } => ("disable", kind, path, expected_sha256),
        };
        let target = match action {
            "enable" => Some(
                path.strip_suffix(".disabled")
                    .ok_or(FileError::InvalidPath)?
                    .into(),
            ),
            "disable" if !path.ends_with(".disabled") => Some(format!("{path}.disabled")),
            "disable" => return Err(FileError::InvalidPath),
            _ => None,
        };
        if kind == ContentKind::Datapack && action != "remove" {
            return Err(FileError::InvalidPath);
        }
        let folder = if kind == ContentKind::Datapack && action == "remove" {
            self.db
                .read_with(|tx| {
                    self.remote_authorize(
                        tx.connection(),
                        subject,
                        &[(Capability::FilesDelete.id().into(), path.clone())],
                    )
                })
                .map_err(FileError::from)?;
            self.root
                .resolve(Some(&RelativePath::parse(&path)?))?
                .metadata
                .is_dir()
        } else {
            false
        };
        let target = if folder {
            Some(format!(
                "content-trash/{}",
                hex::encode(Sha256::digest(format!(
                    "{}:{}:{key}",
                    subject.principal.as_str(),
                    subject.device.as_str()
                )))
            ))
        } else {
            target
        };
        self.queue_content(
            runtime,
            subject,
            key,
            Change {
                payload: None,
                pack_file: false,
                folder,
                kind,
                action: action.into(),
                path,
                target,
                expected: Some(expected),
                provider: None,
            },
        )
    }
    pub(crate) fn content_payload_store(&self) -> Result<Store> {
        Store::open(&self.db)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn content_install_payload(
        &self,
        runtime: &crate::operations::RuntimeHandle,
        subject: &Subject,
        key: &str,
        kind: ContentKind,
        path: String,
        expected: Option<String>,
        provider: ContentProvider,
        payload: Payload,
    ) -> Result<ContentChange> {
        self.queue_content(
            runtime,
            subject,
            key,
            Change {
                payload: Some(payload),
                pack_file: false,
                folder: false,
                kind,
                action: if expected.is_some() {
                    "update"
                } else {
                    "install"
                }
                .into(),
                path,
                target: None,
                expected,
                provider: Some(provider),
            },
        )
    }
    fn validate_content_change(&self, change: &Change) -> Result<()> {
        if change.payload.is_some()
            && (!(change.pack_file || change.provider.is_some())
                || !matches!(change.action.as_str(), "install" | "update"))
        {
            return Err(FileError::InvalidPath);
        }
        RelativePath::parse(&change.path)?;
        if change.pack_file {
            crate::packs::workspace::validate_install_path(&change.path)
                .map_err(|_| FileError::InvalidPath)?;
            return Ok(());
        }
        let valid = match change.kind {
            ContentKind::Mod => {
                change.path.starts_with("mods/")
                    && change.path.matches('/').count() == 1
                    && is_jar(&change.path)
            }
            ContentKind::Plugin => {
                change.path.starts_with("plugins/")
                    && change.path.matches('/').count() == 1
                    && is_jar(&change.path)
            }
            ContentKind::ResourcePack | ContentKind::Shader => {
                content_path_kind(&change.path) == Some(change.kind)
            }
            ContentKind::Datapack => {
                change.path.matches('/').count() == 2
                    && change.path.contains("/datapacks/")
                    && (change.path.ends_with(".zip")
                        || (change.folder && change.action == "remove"))
            }
        };
        if !valid {
            return Err(FileError::InvalidPath);
        }
        if let Some(hash) = &change.expected {
            mutation::check_hex(hash)?;
        }
        Ok(())
    }
    fn queue_content(
        &self,
        runtime: &crate::operations::RuntimeHandle,
        subject: &Subject,
        key: &str,
        change: Change,
    ) -> Result<ContentChange> {
        let guard = StoppedGuard::acquire(runtime, self.db.directory()).ok();
        let _admission = CONTENT_ADMISSION
            .lock()
            .map_err(|_| FileError::Unavailable)?;
        self.validate_content_change(&change)?;
        if key.is_empty() || key.len() > 128 {
            return Err(FileError::InvalidPath);
        }
        let raw = serde_json::to_string(&change).map_err(|_| FileError::Unavailable)?;
        let hash = hex::encode(Sha256::digest(raw.as_bytes()));
        let incoming = change.payload.as_ref().map_or(0, |payload| payload.size);
        let id = self.db.write_with(|tx| {
            let c = tx.connection();
            self.remote_authorize(c, subject, &change.authority())?;
            let existing = c.query_row(
                "SELECT id, request_hash, json_type(change_json,'$.payload') IS NOT NULL
                 FROM server_content_changes WHERE principal=? AND device=? AND request_key=?",
                params![subject.principal.as_str(), subject.device.as_str(), key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
            ).optional()?;
            if let Some((id, stored, had_payload)) = existing {
                if hash == stored || (!had_payload && self.matches_legacy_content_hash(&change, &stored)?) {
                    return Ok(id);
                }
                return Err(FileError::IdempotencyConflict);
            }
            let (count, size): (i64, i64) = c.query_row(
                "SELECT count(*), coalesce(sum(length(bytes) +
                    CASE WHEN coalesce(json_extract(change_json,'$.pack_file'),0)=0
                    THEN coalesce(json_extract(change_json,'$.payload.size'),0) ELSE 0 END),0)
                 FROM server_content_changes WHERE state='pending'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let size = u64::try_from(size).map_err(|_| FileError::Unavailable)?;
            let retained: i64 = c.query_row("SELECT count(*) FROM server_content_changes WHERE coalesce(json_extract(change_json,'$.pack_file'),0)=0", [], |r| r.get(0))?;
            if retained >= 10000 || count >= MAX_PENDING || size.saturating_add(incoming) > MAX_CONTENT_STAGED_BYTES {
                return Err(FileError::IntentsFull);
            }
            let busy: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM server_content_changes WHERE state='pending' AND (json_extract(change_json,'$.path') IN (?,?) OR json_extract(change_json,'$.target') IN (?,?)))",params![change.path,change.target,change.path,change.target],|r|r.get(0))?;
            if busy { return Err(FileError::Conflict(None)); }
            // The marker is durable before admission. A crash can leave a harmless
            // extra barrier; the next agent start reconciles it from this table.
            self.content_barrier(true)?;
            let id = uuid::Uuid::new_v4().to_string();
            c.execute("INSERT INTO server_content_changes VALUES(?,?,?,?,?,?,X'','pending',NULL)",params![id,subject.principal.as_str(),subject.device.as_str(),key,hash,raw])?;
            content_audit(c, &self.audit, subject, "content.stage", &id)?;
            Ok(id)
        }).map_err(FileError::from)?;
        if let Some(guard) = guard {
            guard.check()?;
            self.apply_content_id(&id)?;
        }
        self.content_change(&id)
    }

    fn matches_legacy_content_hash(&self, change: &Change, stored: &str) -> Result<bool> {
        let Some(payload) = &change.payload else {
            return Ok(false);
        };
        if payload.size > MAX_WRITE_BYTES as u64 {
            return Ok(false);
        }
        // Older rows hashed the serialized change followed by the artifact bytes.
        let legacy = Change {
            payload: None,
            ..change.clone()
        };
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&legacy).map_err(|_| FileError::Unavailable)?);
        let file = Store::open(&self.db)?.open_file(payload)?;
        let size = std::io::copy(&mut file.take(payload.size + 1), &mut hash).map_err(io_error)?;
        Ok(size == payload.size && hex::encode(hash.finalize()) == stored)
    }

    fn content_change(&self, id: &str) -> Result<ContentChange> {
        self.db
            .read_with(|tx| {
                let (raw, state, error): (String, String, Option<String>) =
                    tx.connection().query_row(
                        "SELECT change_json,state,error FROM server_content_changes WHERE id=?",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                let change: Change =
                    serde_json::from_str(&raw).map_err(|_| FileError::Unavailable)?;
                Ok(ContentChange {
                    id: id.into(),
                    trash_path: if change.folder && state == "applied" {
                        change.target
                    } else {
                        None
                    },
                    pending: (state == "pending").then_some(change.action),
                    state,
                    path: change.path,
                    error,
                })
            })
            .map_err(FileError::from)
    }
    pub fn content_cancel(&self, subject: &Subject, id: &str) -> Result<ContentChange> {
        let _admission = CONTENT_ADMISSION
            .lock()
            .map_err(|_| FileError::Unavailable)?;
        self.content_cancel_inner(subject, id)
    }
    fn content_cancel_inner(&self, subject: &Subject, id: &str) -> Result<ContentChange> {
        self.db
            .write_with(|tx| {
                let c = tx.connection();
                self.remote_authorize(
                    c,
                    subject,
                    &[(Capability::ContentInstall.id().into(), String::new())],
                )?;
                let actor: (String, String, String) = c
                    .query_row(
                        "SELECT principal,device,state FROM server_content_changes WHERE id=?",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?
                    .ok_or(FileError::NotFound)?;
                if actor.0 != subject.principal.as_str() || actor.1 != subject.device.as_str() {
                    let policy=identity::policy_in(c,self.db.server_id(),self.db.clock().millis(),Some(subject))?;
                    if !policy.holds_builtin(identity::BuiltinRole::Owner){return Err(ControlError::forbidden(identity::DenyReason::NotGranted).into());}
                }
                if actor.2 == "applied" {
                    return Err(FileError::Conflict(None));
                }
                let started:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM management_file_outcomes WHERE request_key=?)",[format!("content-{id}")],|r|r.get(0))?;
                if started {return Err(FileError::Conflict(None));}
                c.execute(
                    "UPDATE server_content_changes SET state='cancelled',bytes=X'' WHERE id=?",
                    [id],
                )?;
                content_audit(c, &self.audit, subject, "content.cancel", id)?;
                let path:String=c.query_row("SELECT json_extract(change_json,'$.path') FROM server_content_changes WHERE id=?",[id],|r|r.get(0))?;
                self.remote_complete(c,subject,json!({"id":id,"state":"cancelled","pending":null,"path":path,"error":null,"trash_path":null}))
            })
            .map_err(FileError::from)?;
        self.reconcile_content_barrier()?;
        let _ = crate::packs::payload::Store::open(&self.db).and_then(|store| store.collect());
        self.content_change(id)
    }
    pub fn content_cancel_remote(
        &self,
        subject: &Subject,
        id: &str,
        key: &str,
    ) -> Result<serde_json::Value> {
        let _admission = CONTENT_ADMISSION
            .lock()
            .map_err(|_| FileError::Unavailable)?;
        self.for_remote().execute_remote(
            subject,
            key,
            json!(["content-cancel", id]),
            || {
                Ok(vec![(
                    Capability::ContentInstall.id().into(),
                    String::new(),
                )])
            },
            |files| {
                serde_json::to_value(files.content_cancel_inner(subject, id)?)
                    .map_err(|_| FileError::Unavailable)
            },
        )
    }
    fn content_barrier(&self, pending: bool) -> Result<()> {
        let path = self.db.directory().path().join("content-pending");
        if pending {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    self.db.directory().tighten_file(&path)?;
                    file.sync_all().map_err(io_error)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    super::read_local_document(&path, 1)?;
                }
                Err(error) => return Err(io_error(error)),
            }
        } else if let Err(error) = fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(io_error(error));
        }
        #[cfg(unix)]
        fs::File::open(self.db.directory().path())
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
        Ok(())
    }
    pub(crate) fn reconcile_content_barrier(&self) -> Result<()> {
        let count = self.db.read(|c| {
            c.query_row(
                "SELECT count(*) FROM server_content_changes WHERE state='pending'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(Into::into)
        })?;
        self.content_barrier(count != 0)
    }
    /// Called with sole stopped process ownership, before every agent start/restart.
    /// Supervisor starts are independently barred by the protected marker.
    pub(crate) fn apply_pending_content(&self) -> Result<()> {
        let _admission = CONTENT_ADMISSION
            .lock()
            .map_err(|_| FileError::Unavailable)?;
        loop {
            let ids = self.db.read(|c| { let mut q=c.prepare("SELECT id FROM server_content_changes WHERE state='pending' ORDER BY rowid LIMIT 64")?; q.query_map([],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>().map_err(Into::into) })?;
            if ids.is_empty() {
                break;
            }
            for id in ids {
                self.apply_content_id(&id)?;
            }
        }
        let _ = crate::packs::payload::Store::open(&self.db).and_then(|store| store.collect());
        self.reconcile_content_barrier()
    }
    /// Apply only this install's journal entries while stopped ownership is held.
    pub(crate) fn apply_pack_ids(&self, ids: &[String]) -> Result<()> {
        self.apply_pack_ids_with_progress(ids, |_, _| Ok(()))
    }
    pub(crate) fn apply_pack_ids_with_progress(
        &self,
        ids: &[String],
        mut progress: impl FnMut(usize, usize) -> Result<()>,
    ) -> Result<()> {
        for (index, id) in ids.iter().enumerate() {
            progress(index, ids.len())?;
            self.apply_content_id(id)?;
        }
        progress(ids.len(), ids.len())?;
        self.reconcile_content_barrier()
    }
    fn apply_content_id(&self, id: &str) -> Result<()> {
        #[cfg(test)]
        let audit_clock = std::time::Instant::now();
        let row = self.db.read(|c|c.query_row("SELECT principal,device,change_json,bytes FROM server_content_changes WHERE id=? AND state='pending'",[id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Vec<u8>>(3)?))).optional().map_err(Into::into))?;
        let Some((principal, device, raw, bytes)) = row else {
            return Ok(());
        };
        let subject = Subject {
            principal: identity::PrincipalId::parse(&principal)
                .map_err(|_| FileError::Unavailable)?,
            device: identity::DeviceId::parse(&device).map_err(|_| FileError::Unavailable)?,
        };
        let change: Change = serde_json::from_str(&raw).map_err(|_| FileError::Unavailable)?;
        self.validate_content_change(&change)?;
        let mut files = self.for_remote();
        files.pack_effect = change.pack_file;
        let path = RelativePath::parse(&change.path)?;
        let key = format!("content-{id}");
        if change.folder {
            let trash = RelativePath::parse("content-trash")?;
            if matches!(self.list(&subject, Some(&trash)), Err(FileError::NotFound)) {
                self.mkdir(&subject, &trash)?;
            }
        }
        if change.pack_file {
            let parts: Vec<_> = change.path.split('/').collect();
            for n in 1..parts.len() {
                let parent = RelativePath::parse(&parts[..n].join("/"))?;
                if matches!(
                    self.pack_parent(&subject, &parent),
                    Err(FileError::NotFound)
                ) {
                    self.mkdir(&subject, &parent)?;
                }
            }
        }
        let old =
            self.content_provider(&change.path, change.expected.as_deref().unwrap_or_default())?;
        #[cfg(test)]
        let audit_effect = std::time::Instant::now();
        let result = files.execute_remote(&subject,&key,json!(["content",id]),||Ok(change.authority()),|files| {
            let outcome = match change.action.as_str() {
                "install" | "update" => {
                    let condition=change.expected.clone().map_or(WritePrecondition::Absent,WritePrecondition::Matches);
                    let value=if let Some(payload)=&change.payload { files.write_payload(&subject,&path,&condition,payload)? } else { files.write(&subject,&path,&condition,&bytes)? };
                    json!({"sha256":value.sha256,"size":value.size.to_string(),"trash_id":value.trash})
                }
                "remove" | "rotate" if change.folder => {
                    let target=RelativePath::parse(change.target.as_deref().ok_or(FileError::InvalidPath)?)?;
                    files.rename_content_directory(&subject,&path,&target,change.expected.as_deref().ok_or(FileError::InvalidPath)?)?;
                    json!({"trash_path":target.as_str()})
                }
                "remove" => json!({"trash_id":files.delete(&subject,&path,change.expected.as_deref().ok_or(FileError::InvalidPath)?)?.id}),
                "enable" | "disable" => {
                    let value=files.rename(&subject,&path,&RelativePath::parse(change.target.as_deref().ok_or(FileError::InvalidPath)?)?,change.expected.as_deref().ok_or(FileError::InvalidPath)?)?;
                    json!({"sha256":value.sha256,"size":value.size.to_string()})
                }
                _ => return Err(FileError::InvalidPath),
            };
            // Mutations complete their file receipt in the same journal transaction.
            Ok(outcome)
        });
        #[cfg(test)]
        let audit_commit = std::time::Instant::now();
        match result {
            Ok(_) => self.db.write_with(|tx| {
                let c=tx.connection();
                c.execute("DELETE FROM server_content_provenance WHERE path=?",[&change.path])?;
                if let Some(provider)=change.provider.as_ref().or(if change.pack_file {None}else{old.as_ref()}) && change.action!="remove" {
                    let hash=if let Some(payload)=&change.payload {payload.sha256.clone()} else if bytes.is_empty(){change.expected.clone().unwrap_or_default()}else{hex::encode(Sha256::digest(&bytes))};
                    c.execute("INSERT OR REPLACE INTO server_content_provenance VALUES(?,?,?)",params![change.target.as_ref().unwrap_or(&change.path),hash,serde_json::to_string(provider).map_err(|_|FileError::Unavailable)?])?;
                }
                c.execute("UPDATE server_content_changes SET state='applied',bytes=X'',error=NULL WHERE id=?",[id])?;
                content_audit(c,&self.audit,&subject,"content.apply",id)
            }).map_err(FileError::from)?,
            Err(error) => {
                self.db.write(|c|c.execute("UPDATE server_content_changes SET error=? WHERE id=?",params![error.code(),id]).map(|_|()).map_err(Into::into))?;
                return Err(error);
            }
        }
        #[cfg(test)]
        if std::env::var_os("VESTA_AUDIT_TIMING").is_some() {
            eprintln!(
                "AUDIT_FILE parent_ms={:.3} effect_ms={:.3} commit_ms={:.3}",
                audit_effect.duration_since(audit_clock).as_secs_f64() * 1000.0,
                audit_commit.duration_since(audit_effect).as_secs_f64() * 1000.0,
                audit_commit.elapsed().as_secs_f64() * 1000.0
            );
        }
        self.reconcile_content_barrier()
    }
}
fn content_audit(
    c: &rusqlite::Connection,
    log: &vesta_state::audit::AuditLog,
    subject: &Subject,
    action: &str,
    id: &str,
) -> Result<()> {
    use vesta_state::audit::{AuditActor, AuditRecord};
    log.append(
        c,
        &AuditRecord::new(
            AuditActor::new(
                subject.principal.as_str().into(),
                subject.device.as_str().into(),
                "content".into(),
            )?,
            action.into(),
            format!("content:{id}"),
            "succeeded".into(),
            None,
            [],
        )?,
    )?;
    Ok(())
}
fn is_jar(name: &str) -> bool {
    name.ends_with(".jar") || name.ends_with(".jar.disabled")
}

fn manifest_implementation_version(zip: &mut zip::ZipArchive<impl Read + Seek>) -> Option<String> {
    let mut file = zip.by_name("META-INF/MANIFEST.MF").ok()?;
    if file.size() > 65536 {
        return None;
    }
    let mut text = String::new();
    file.by_ref().take(65537).read_to_string(&mut text).ok()?;
    if text.len() > 65536 {
        return None;
    }
    let mut version: Option<String> = None;
    let mut selected = false;
    for line in text.lines() {
        if line.is_empty() {
            break;
        } // Named-entry sections do not define the JAR version.
        if let Some(continuation) = line.strip_prefix(' ') {
            if selected {
                version.as_mut()?.push_str(continuation);
            }
            continue;
        }
        selected = false;
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("Implementation-Version")
        {
            if version.is_some() {
                return None;
            }
            version = Some(value.strip_prefix(' ').unwrap_or(value).to_owned());
            selected = true;
        }
    }
    version.filter(|v| {
        !v.is_empty() && v.len() <= 256 && !v.contains("${") && !v.chars().any(char::is_control)
    })
}

/// Keep nearby ZIP header seeks inside the read buffer. BufReader's ordinary
/// Seek implementation discards its buffer even for nearby absolute seeks.
struct MetadataReader<R> {
    buffered: std::io::BufReader<R>,
    position: u64,
}
impl<R: Read + Seek> MetadataReader<R> {
    fn new(mut reader: R) -> std::io::Result<Self> {
        let position = reader.stream_position()?;
        Ok(Self {
            buffered: std::io::BufReader::new(reader),
            position,
        })
    }
}
impl<R: Read + Seek> Read for MetadataReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let count = self.buffered.read(bytes)?;
        self.position = self
            .position
            .checked_add(count as u64)
            .ok_or_else(|| std::io::Error::other("metadata position overflow"))?;
        Ok(count)
    }
}
impl<R: Read + Seek> Seek for MetadataReader<R> {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        let target = match from {
            SeekFrom::Start(target) => target,
            SeekFrom::Current(offset) => {
                self.position.checked_add_signed(offset).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid metadata seek")
                })?
            }
            SeekFrom::End(offset) => {
                self.position = self.buffered.seek(SeekFrom::End(offset))?;
                return Ok(self.position);
            }
        };
        if let Ok(offset) = i64::try_from(target as i128 - self.position as i128) {
            self.buffered.seek_relative(offset)?;
        } else {
            self.buffered.seek(SeekFrom::Start(target))?;
        }
        self.position = target;
        Ok(target)
    }
    fn stream_position(&mut self) -> std::io::Result<u64> {
        Ok(self.position)
    }
}

fn jar_metadata(reader: impl Read + Seek) -> Result<Option<DeclaredMetadata>> {
    // ZIP central-directory parsing issues many small reads. Buffer the already
    // admitted handle; never reopen its pathname or cache authority/metadata.
    let mut zip =
        crate::zip_archive::open(MetadataReader::new(reader).map_err(|_| FileError::Corrupt)?)
            .map_err(|_| FileError::Corrupt)?;
    if zip.len() > 4096 {
        return Err(FileError::TooLarge);
    }
    for (name, loader) in [
        ("fabric.mod.json", "fabric"),
        ("quilt.mod.json", "quilt"),
        ("META-INF/mods.toml", "forge"),
        ("META-INF/neoforge.mods.toml", "neoforge"),
        ("mcmod.info", "forge"),
        ("paper-plugin.yml", "paper"),
        ("plugin.yml", "bukkit"),
    ] {
        let mut file = match zip.by_name(name) {
            Ok(file) => file,
            Err(_) => continue,
        };
        if file.size() > 65536 {
            continue;
        }
        let mut text = String::new();
        file.by_ref()
            .take(65537)
            .read_to_string(&mut text)
            .map_err(io_error)?;
        if text.len() > 65536 {
            continue;
        }
        drop(file);
        let mut result = DeclaredMetadata {
            loader: Some(loader.into()),
            ..Default::default()
        };
        if name.ends_with(".json") || name == "mcmod.info" {
            let value: serde_json::Value =
                serde_json::from_str(&text).map_err(|_| FileError::Corrupt)?;
            let data = if name == "mcmod.info" {
                value
                    .as_array()
                    .or_else(|| value["modList"].as_array())
                    .and_then(|rows| rows.first())
                    .ok_or(FileError::Corrupt)?
            } else if loader == "quilt" {
                &value["quilt_loader"]
            } else {
                &value
            };
            let meta = if loader == "quilt" {
                &data["metadata"]
            } else {
                data
            };
            result.name = meta["name"]
                .as_str()
                .or(data["id"].as_str())
                .or(data["modid"].as_str())
                .map(str::to_owned);
            result.version = data["version"].as_str().map(str::to_owned);
            result.side = value["environment"]
                .as_str()
                .or(value["minecraft"]["environment"].as_str())
                .map(str::to_owned);
            // Fabric defines an omitted environment as all physical environments.
            // https://docs.fabricmc.net/develop/loader/fabric-mod-json#environment
            if loader == "fabric" && value.get("environment").is_none() {
                result.side = Some("*".into());
            }
            if let Some(deps) = data["depends"].as_object() {
                result.dependencies = deps.keys().take(256).cloned().collect();
            }
            if let Some(deps) = data["depends"].as_array() {
                result.dependencies = deps
                    .iter()
                    .filter_map(|d| d["id"].as_str().map(str::to_owned))
                    .take(256)
                    .collect();
            }
            if name == "mcmod.info"
                && let Some(deps) = data["dependencies"].as_array()
            {
                result.dependencies = deps
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .take(256)
                    .collect();
            }
        } else if name.ends_with(".toml") {
            let value: toml::Value = toml::from_str(&text).map_err(|_| FileError::Corrupt)?;
            if let Some(first) = value
                .get("mods")
                .and_then(toml::Value::as_array)
                .and_then(|v| v.first())
            {
                result.name = first
                    .get("displayName")
                    .or(first.get("modId"))
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);
                result.version = first
                    .get("version")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);
            }
            if let Some(groups) = value.get("dependencies").and_then(toml::Value::as_table) {
                for group in groups.values() {
                    if let Some(deps) = group.as_array() {
                        for dep in deps.iter().take(256) {
                            if let Some(id) = dep.get("modId").and_then(toml::Value::as_str) {
                                result.dependencies.push(id.into());
                            }
                        }
                    }
                }
            }
        } else {
            // Bounded scalar YAML subset. Unknown/complex YAML stays unidentified.
            let values: BTreeMap<_, _> = text
                .lines()
                .filter(|line| !line.starts_with(char::is_whitespace))
                .filter_map(|line| line.split_once(':'))
                .map(|(k, v)| (k.trim(), v.trim().trim_matches(['\'', '"'])))
                .collect();
            result.name = values.get("name").map(|v| (*v).into());
            result.version = values.get("version").map(|v| (*v).into());
            result.side = Some("server".into());
            for key in ["depend", "softdepend"] {
                if let Some(value) = values.get(key) {
                    result.dependencies.extend(
                        value
                            .trim_matches(['[', ']'])
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .take(256)
                            .map(str::to_owned),
                    );
                }
            }
        }
        result.name = result.name.filter(|v| v.len() <= 256);
        if matches!(loader, "forge" | "neoforge")
            && result.version.as_deref() == Some("${file.jarVersion}")
        {
            result.version = manifest_implementation_version(&mut zip);
        }
        result.version = result.version.filter(|v| {
            !v.is_empty() && v.len() <= 256 && !v.contains("${") && !v.chars().any(char::is_control)
        });
        result.side = result.side.filter(|v| v.len() <= 64);
        result.dependencies.retain(|v| v.len() <= 256);
        result.dependencies.truncate(128);
        return Ok(Some(result));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    #[test]
    fn metadata_reader_seeks_match_the_underlying_stream() {
        use std::io::SeekFrom;
        let bytes = (0..20000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let mut plain = Cursor::new(bytes.clone());
        plain.set_position(19);
        let mut buffered = MetadataReader::new(plain.clone()).unwrap();
        for seek in [
            SeekFrom::Current(0),
            SeekFrom::Start(4),
            SeekFrom::Current(15),
            SeekFrom::Current(-12),
            SeekFrom::Start(19000),
            SeekFrom::End(-50),
            SeekFrom::Start(30),
            SeekFrom::Start(19980),
        ] {
            assert_eq!(buffered.seek(seek).unwrap(), plain.seek(seek).unwrap());
            let mut a = [0; 13];
            let mut b = [0; 13];
            assert_eq!(buffered.read(&mut a).unwrap(), plain.read(&mut b).unwrap());
            assert_eq!(a, b);
            assert_eq!(
                buffered.stream_position().unwrap(),
                plain.stream_position().unwrap()
            );
        }
        let position = buffered.stream_position().unwrap();
        assert_eq!(
            buffered
                .seek(SeekFrom::Current(i64::MIN))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(buffered.stream_position().unwrap(), position);
    }
    #[test]
    fn jar_declaration_read_amplification_is_bounded() {
        use std::cell::Cell;
        struct Observed<'a> {
            file: std::fs::File,
            reads: &'a Cell<usize>,
            bytes: &'a Cell<usize>,
        }
        impl Read for Observed<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.reads.set(self.reads.get() + 1);
                let n = self.file.read(buffer)?;
                self.bytes.set(self.bytes.get() + n);
                Ok(n)
            }
        }
        impl Seek for Observed<'_> {
            fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
                self.file.seek(position)
            }
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut archive = zip::ZipWriter::new(file.reopen().unwrap());
        for i in 0..1000 {
            archive
                .start_file(
                    format!("classes/Class{i}.class"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            archive.write_all(b"fixture class payload").unwrap();
        }
        archive
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive
            .write_all(br#"{"id":"example","name":"Example","version":"1"}"#)
            .unwrap();
        archive.finish().unwrap();
        let reads = Cell::new(0);
        let bytes = Cell::new(0);
        let result = jar_metadata(Observed {
            file: file.reopen().unwrap(),
            reads: &reads,
            bytes: &bytes,
        })
        .unwrap()
        .unwrap();
        assert_eq!(result.name.as_deref(), Some("Example"));
        println!("JAR_READS calls={} bytes={}", reads.get(), bytes.get());
        // A declaration-only scan must not translate each central-directory field
        // into a separate underlying read. This is an I/O-work assertion, not time.
        assert!(
            reads.get() < 512,
            "excessive underlying declaration reads: {}",
            reads.get()
        );
        assert!(
            bytes.get() < 512 * 1024,
            "bounded fixture scan must not read whole payload repeatedly"
        );
    }

    fn jar(name: &str, text: &str) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(text.as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }
    #[test]
    fn fabric_environment_defaults_to_both_without_overriding_explicit_client_side() {
        for (document, side) in [
            (r#"{"id":"example","version":"1"}"#, "*"),
            (
                r#"{"id":"example","version":"1","environment":"client"}"#,
                "client",
            ),
        ] {
            assert_eq!(
                jar_metadata(Cursor::new(jar("fabric.mod.json", document)))
                    .unwrap()
                    .unwrap()
                    .side
                    .as_deref(),
                Some(side)
            );
        }
    }
    #[test]
    fn jar_metadata_reads_fabric_quilt_forge_and_plugin_declarations() {
        for (name, text, loader) in [
            (
                "fabric.mod.json",
                r#"{"id":"test","name":"Test","version":"1","environment":"server","depends":{"fabricloader":"*"}}"#,
                "fabric",
            ),
            (
                "quilt.mod.json",
                r#"{"quilt_loader":{"id":"test","version":"1","metadata":{"name":"Test"},"depends":[{"id":"quilt_loader"}]}}"#,
                "quilt",
            ),
            (
                "META-INF/mods.toml",
                "[[mods]]\nmodId='test'\ndisplayName='Test'\nversion='1'\n[[dependencies.test]]\nmodId='minecraft'\n",
                "forge",
            ),
            (
                "plugin.yml",
                "name: Test\nversion: '1'\ndepend: [ProtocolLib]\n",
                "bukkit",
            ),
            ("paper-plugin.yml", "name: Test\nversion: '1'\n", "paper"),
        ] {
            let metadata = jar_metadata(Cursor::new(jar(name, text))).unwrap().unwrap();
            assert_eq!(metadata.loader.as_deref(), Some(loader));
            assert_eq!(metadata.name.as_deref(), Some("Test"));
            assert_eq!(metadata.version.as_deref(), Some("1"));
        }
    }
    #[test]
    fn legacy_forge_metadata_and_manifest_version_are_reported_as_actual_values() {
        for document in [
            r#"[{"modid":"legacy","name":"Legacy","version":"2.9.3"}]"#,
            r#"{"modList":[{"modid":"legacy","name":"Legacy","version":"2.9.3"}]}"#,
        ] {
            let metadata = jar_metadata(Cursor::new(jar("mcmod.info", document)))
                .unwrap()
                .unwrap();
            assert_eq!(metadata.loader.as_deref(), Some("forge"));
            assert_eq!(metadata.name.as_deref(), Some("Legacy"));
            assert_eq!(metadata.version.as_deref(), Some("2.9.3"));
        }
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "META-INF/mods.toml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"[[mods]]\nmodId='example'\nversion='${file.jarVersion}'\n")
            .unwrap();
        zip.start_file(
            "META-INF/MANIFEST.MF",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"Manifest-Version: 1.0\r\nImplementation-Version: 1.2.\r\n 3\r\n\r\nName: ignored/entry\r\nImplementation-Version: wrong\r\n").unwrap();
        let metadata = jar_metadata(Cursor::new(zip.finish().unwrap().into_inner()))
            .unwrap()
            .unwrap();
        assert_eq!(metadata.version.as_deref(), Some("1.2.3"));
        let metadata = jar_metadata(Cursor::new(jar(
            "META-INF/mods.toml",
            "[[mods]]\nmodId='example'\nversion='${file.jarVersion}'\n",
        )))
        .unwrap()
        .unwrap();
        assert!(
            metadata.version.is_none(),
            "an unresolved build placeholder is not an actual version"
        );
    }
    #[test]
    fn manifest_version_fallback_is_bounded_and_main_section_only() {
        for document in [
            "Manifest-Version: 1.0\n\nName: entry\nImplementation-Version: wrong\n".to_owned(),
            "Implementation-Version: first\nImplementation-Version: second\n".into(),
            "Implementation-Version: ${project.version}\n".into(),
            format!("Implementation-Version: {}\n", "a".repeat(257)),
            "a".repeat(65537),
        ] {
            let mut zip =
                zip::ZipArchive::new(Cursor::new(jar("META-INF/MANIFEST.MF", &document))).unwrap();
            assert!(manifest_implementation_version(&mut zip).is_none());
        }
    }
    #[test]
    fn unknown_and_oversized_metadata_stays_unidentified() {
        assert!(
            jar_metadata(Cursor::new(jar("unrelated.txt", "test")))
                .unwrap()
                .is_none()
        );
        assert!(
            jar_metadata(Cursor::new(jar("fabric.mod.json", &"a".repeat(65537))))
                .unwrap()
                .is_none()
        );
    }
}

/// One content change as API v1 shows it in the server's operations
/// collection. Rows have no timestamps; `seq` is their admission order.
#[derive(Clone, Debug)]
pub struct ContentOperation {
    pub seq: i64,
    pub id: String,
    pub principal: String,
    pub device: String,
    /// `install`, `update`, `remove`, `enable` or `disable`.
    pub action: String,
    pub kind: ContentKind,
    pub path: String,
    /// Where an enable or disable renames the file to.
    pub target: Option<String>,
    pub provider: Option<ContentProvider>,
    /// `pending`, `applied` or `cancelled`.
    pub state: String,
    pub error: Option<String>,
    /// The trash entry a removed or replaced file went to.
    pub trash_id: Option<String>,
    /// The retained folder of a removed datapack folder.
    pub trash_path: Option<String>,
}

impl FileBrowser {
    /// The SHA-256 of one content item as it is now: the file's bytes, or a
    /// datapack folder's tree hash. Writes compare it with their precondition.
    pub fn content_sha256(&self, subject: &Subject, path: &str) -> Result<String> {
        let relative = RelativePath::parse(path)?;
        self.db
            .read_with(|tx| {
                self.remote_authorize(
                    tx.connection(),
                    subject,
                    &[(Capability::FilesRead.id().into(), path.to_owned())],
                )
            })
            .map_err(FileError::from)?;
        if self.root.resolve(Some(&relative))?.metadata.is_dir() {
            return self.content_tree(subject, path).map(|(hash, _)| hash);
        }
        let mut stream = self.open_content_stream(subject, &relative)?;
        if stream.size() > crate::content::MAX_CONTENT_FILE_BYTES {
            return Err(FileError::TooLarge);
        }
        let size = stream.size();
        stream.snapshot_digest(0, size).map(hex::encode)
    }

    /// One inventory item in full: the summary listing's row with its hash,
    /// declared metadata and verified provider. `None` when nothing (on disk
    /// or waiting) has that path.
    pub fn content_item(
        &self,
        subject: &Subject,
        software: Option<String>,
        minecraft_version: String,
        world: &crate::world::WorldStatus,
        path: &str,
    ) -> Result<Option<(ContentEntry, ContentCapabilities)>> {
        let inventory =
            self.content_inventory_view(subject, software, minecraft_version, world, true)?;
        let Some(mut item) = inventory.items.into_iter().find(|item| item.path == path) else {
            return Ok(None);
        };
        let relative = RelativePath::parse(path)?;
        if self.root.resolve(Some(&relative)).is_ok() {
            item.sha256 = self.content_sha256(subject, path).ok();
            if is_jar(path) {
                item.declared = self.content_metadata(subject, &relative).ok().flatten();
            }
            if let Some(hash) = &item.sha256
                && let Some(provider) = self.content_provider(path, hash)?
            {
                item.provider = Some(provider);
                item.display_provider = None;
            }
        }
        Ok(Some((item, inventory.capabilities)))
    }

    /// Content changes (not pack installs) in admission order, after `after`
    /// (a `seq`), for API v1's operations collection. Needs `content.install`.
    pub fn content_operations(
        &self,
        subject: &Subject,
        filter: ContentOperationFilter<'_>,
    ) -> Result<Vec<ContentOperation>> {
        self.check_global_authority(subject, Capability::ContentInstall)?;
        let states = filter
            .states
            .iter()
            .filter(|s| matches!(**s, "pending" | "applied" | "cancelled"))
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>();
        if states.is_empty() || filter.limit == 0 || filter.limit > 1000 {
            return Err(FileError::InvalidLimit);
        }
        let actions = filter
            .actions
            .iter()
            .filter(|a| matches!(**a, "install" | "update" | "remove" | "enable" | "disable"))
            .map(|a| format!("'{a}'"))
            .collect::<Vec<_>>();
        if actions.len() != filter.actions.len() {
            return Err(FileError::InvalidLimit);
        }
        let actions = if actions.is_empty() {
            String::new()
        } else {
            format!(
                "AND json_extract(c.change_json,'$.action') IN ({})",
                actions.join(",")
            )
        };
        let order = if filter.newest { "DESC" } else { "ASC" };
        let compare = if filter.newest { "<" } else { ">" };
        let sql = format!(
            "SELECT c.rowid,c.id,c.principal,c.device,c.change_json,c.state,c.error,
               (SELECT json_extract(o.outcome_json,'$.trash_id') FROM management_file_outcomes o
                WHERE o.server_id=?1 AND o.principal_id=c.principal AND o.device_id=c.device
                  AND o.request_key='content-'||c.id AND json_valid(o.outcome_json))
             FROM server_content_changes c
             WHERE (?5 IS NOT NULL OR coalesce(json_extract(c.change_json,'$.pack_file'),0)=0)
               AND c.state IN ({}) {actions}
               AND (?2 IS NULL OR c.rowid {compare} ?2)
               AND (?3 IS NULL OR (c.principal=?3 AND c.device=?4))
               AND (?5 IS NULL OR c.id=?5)
             ORDER BY c.rowid {order} LIMIT ?6",
            states.join(",")
        );
        let (principal, device) = if filter.actor_me {
            (
                Some(subject.principal.as_str()),
                Some(subject.device.as_str()),
            )
        } else {
            (None, None)
        };
        let rows = self.db.read(|c| {
            let mut query = c.prepare(&sql)?;
            query
                .query_map(
                    params![
                        self.db.server_id(),
                        filter.after,
                        principal,
                        device,
                        filter.id,
                        filter.limit as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, Option<String>>(7)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })?;
        rows.into_iter()
            .map(
                |(seq, id, principal, device, raw, state, error, trash_id)| {
                    let change: Change =
                        serde_json::from_str(&raw).map_err(|_| FileError::Unavailable)?;
                    let applied = state == "applied";
                    Ok(ContentOperation {
                        seq,
                        id,
                        principal,
                        device,
                        trash_path: (change.folder && applied)
                            .then(|| change.target.clone())
                            .flatten(),
                        target: (!change.folder).then_some(change.target).flatten(),
                        trash_id: trash_id.filter(|_| applied),
                        action: change.action,
                        kind: change.kind,
                        path: change.path,
                        provider: change.provider,
                        state,
                        error,
                    })
                },
            )
            .collect()
    }

    /// Whether this caller already sent a content change with `key`, so a
    /// retry goes straight to its receipt instead of rechecking the file.
    pub fn content_key_used(&self, subject: &Subject, key: &str) -> Result<bool> {
        Ok(self.db.read(|c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM server_content_changes WHERE principal=? AND device=? AND request_key=?)",
                params![subject.principal.as_str(), subject.device.as_str(), key],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })?)
    }
    /// Cancel a waiting content change for API v1. Nothing is replayed: a
    /// change already cancelled stays so, one already applied is a conflict.
    pub fn content_cancel_v1(&self, subject: &Subject, id: &str) -> Result<()> {
        let _admission = CONTENT_ADMISSION
            .lock()
            .map_err(|_| FileError::Unavailable)?;
        let state: Option<String> = self.db.read(|c| {
            c.query_row(
                "SELECT state FROM server_content_changes WHERE id=?",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })?;
        match state.as_deref() {
            None => Err(FileError::NotFound),
            Some("cancelled") => Ok(()),
            Some(_) => self.content_cancel_inner(subject, id).map(|_| ()),
        }
    }
}

/// Which content changes `content_operations` reads.
pub struct ContentOperationFilter<'a> {
    pub states: &'a [&'a str],
    pub newest: bool,
    pub after: Option<i64>,
    pub limit: usize,
    pub actor_me: bool,
    /// Only this change.
    pub id: Option<&'a str>,
    /// Only these actions; empty for all.
    pub actions: &'a [&'a str],
}

/// The kind of content at `path`, by the inventory's folder rules. A
/// datapack may also be a folder (`<world>/datapacks/<name>`).
pub fn content_kind_of_path(path: &str) -> Option<ContentKind> {
    content_path_kind(path).or_else(|| {
        let parts = path.split('/').collect::<Vec<_>>();
        (parts.len() == 3 && parts[1] == "datapacks" && !parts[2].is_empty())
            .then_some(ContentKind::Datapack)
    })
}

/// Content archives use the instance browser's folder and extension rules.
pub(crate) fn content_path_kind(path: &str) -> Option<ContentKind> {
    let path = path.to_ascii_lowercase();
    let path = path.strip_suffix(".disabled").unwrap_or(&path);
    let (folder, name) = path.rsplit_once('/')?;
    match folder {
        "mods" if name.ends_with(".jar") => Some(ContentKind::Mod),
        "plugins" if name.ends_with(".jar") => Some(ContentKind::Plugin),
        "resourcepacks" if name.ends_with(".zip") => Some(ContentKind::ResourcePack),
        "shaderpacks" if name.ends_with(".zip") => Some(ContentKind::Shader),
        _ if (folder == "datapacks" || folder.ends_with("/datapacks"))
            && name.ends_with(".zip") =>
        {
            Some(ContentKind::Datapack)
        }
        _ => None,
    }
}
#[cfg(test)]
mod content_path_tests {
    use super::*;
    #[test]
    fn content_kinds_exclude_documents_and_configuration() {
        for extension in ["md", "pdf", "cfg", "json5"] {
            for folder in [
                "mods",
                "plugins",
                "resourcepacks",
                "shaderpacks",
                "world/datapacks",
            ] {
                assert_eq!(
                    content_path_kind(&format!("{folder}/License.{extension}")),
                    None
                );
            }
        }
        assert_eq!(
            content_path_kind("mods/MOD.JAR.disabled"),
            Some(ContentKind::Mod)
        );
        assert_eq!(
            content_path_kind("resourcepacks/pack.zip"),
            Some(ContentKind::ResourcePack)
        );
        assert_eq!(
            content_path_kind("shaderpacks/pack.zip"),
            Some(ContentKind::Shader)
        );
        assert_eq!(
            content_path_kind("world/datapacks/pack.zip"),
            Some(ContentKind::Datapack)
        );
        assert_eq!(content_path_kind("config/archive.zip"), None);
    }
}
