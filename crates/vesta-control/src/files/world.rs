use super::*;
use crate::{
    config::properties,
    identity::BuiltinRole,
    operations::RuntimeHandle,
    world::{MAX_LISTED_WORLDS, NewWorld, SelectWorld, WorldStatus, WorldSummary},
};
use serde_json::{Value, json};
type WorldObservation = (WorldStatus, Vec<u8>, Option<String>, Option<String>);

impl FileBrowser {
    /// Edit saved selection only while both local and supervised starts are excluded.
    pub fn patch_offline_datapack(
        &self,
        runtime: &RuntimeHandle,
        subject: &Subject,
        key: &str,
        patch: crate::world::OfflineDatapackPatch,
    ) -> Result<Value> {
        if patch.expected_revision.len() != 64
            || !patch
                .expected_revision
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(FileError::InvalidPath);
        }
        self.check_global_authority(subject, Capability::ConfigEdit)?;
        let files = self.for_remote();
        let current = files.world(subject)?;
        let path = RelativePath::parse(&format!("{}/level.dat", current.name))?;
        files.execute_remote(
            subject,
            key,
            json!(["offline-datapack", patch]),
            || {
                Ok(vec![
                    (Capability::ConfigEdit.id().into(), String::new()),
                    (Capability::ConfigView.id().into(), String::new()),
                    (Capability::FilesRead.id().into(), path.as_str().into()),
                    (Capability::FilesCreate.id().into(), path.as_str().into()),
                    (Capability::FilesOverwrite.id().into(), path.as_str().into()),
                ])
            },
            |files| {
                let mut hold = StoppedGuard::acquire(runtime, files.db.directory())?;
                let (world, properties, _, level_hash) = files.world_observation(subject)?;
                if world.revision != patch.expected_revision || world.name != current.name {
                    return Err(FileError::Conflict(Some(world.revision)));
                }
                std::sync::Arc::get_mut(&mut hold)
                    .ok_or(FileError::Unavailable)?
                    .pin_properties(files.root.raw_path().join("server.properties"), properties);
                let pack = world
                    .details
                    .datapacks
                    .iter()
                    .find(|pack| {
                        pack.id == patch.pack_id && matches!(pack.kind.as_str(), "folder" | "zip")
                    })
                    .ok_or(FileError::InvalidPath)?;
                let pack_path =
                    RelativePath::parse(pack.path.as_deref().ok_or(FileError::InvalidPath)?)?;
                files.root.resolve(Some(&pack_path))?;
                let read = files.read(subject, &path, crate::world::MAX_LEVEL_BYTES)?;
                if level_hash.as_deref() != Some(read.sha256()) {
                    return Err(FileError::Conflict(None));
                }
                let bytes =
                    crate::world::toggle_datapack(read.bytes(), &patch.pack_id, patch.enabled)?;
                let outcome = json!({"outcome":"succeeded"});
                let mut guarded = files.clone();
                guarded.stopped_guard = Some(hold);
                guarded.remote_outcome = Some(outcome.clone());
                guarded.write(
                    subject,
                    &path,
                    &WritePrecondition::Matches(read.sha256().to_owned()),
                    &bytes,
                )?;
                Ok(outcome)
            },
        )
    }
    /// Observation only; an unset creation seed never masquerades as the saved seed.
    pub fn world(&self, subject: &Subject) -> Result<WorldStatus> {
        self.world_observation(subject)
            .map(|(status, _, _, _)| status)
    }
    fn world_observation(&self, subject: &Subject) -> Result<WorldObservation> {
        self.check_global_authority(subject, Capability::ConfigView)?;
        let files = self.for_properties(None);
        let (bytes, hash) = match files.read_with_capability(
            subject,
            &RelativePath::parse("server.properties")?,
            crate::minecraft_admission::MAX_SERVER_PROPERTIES_BYTES,
            Some(Capability::ConfigView),
        ) {
            Ok(read) => (read.bytes().to_vec(), Some(read.sha256().to_owned())),
            Err(FileError::NotFound) => (Vec::new(), None),
            Err(error) => return Err(error),
        };
        let (name, configured_seed) = properties::world_values(&bytes)?;
        let directory = RelativePath::parse(&name)?;
        // One ordinary root child only; custom universe/absolute world paths need adoption.
        if name.contains('/') {
            return Err(FileError::InvalidPath);
        }
        let metadata_path = RelativePath::parse(&format!("{name}/level.dat"))?;
        let metadata =
            match self
                .for_remote()
                .read(subject, &metadata_path, crate::world::MAX_LEVEL_BYTES)
            {
                Ok(read) => Some(read),
                Err(FileError::NotFound) => None,
                Err(e) => return Err(e),
            };
        let exists = match self.root.resolve(Some(&directory)) {
            Ok(checked) if checked.metadata.is_dir() => true,
            Ok(_) => return Err(FileError::NotDirectory),
            Err(FileError::NotFound) => false,
            Err(e) => return Err(e),
        };
        let mut revision = Sha256::new();
        revision.update([u8::from(hash.is_some())]);
        revision.update(&bytes);
        revision.update([u8::from(exists)]);
        let level_details = metadata
            .as_ref()
            .map(|m| crate::world::details(m.bytes()))
            .transpose()?
            .unwrap_or_default();
        let level_hash = metadata.as_ref().map(|read| read.sha256().to_owned());
        let details = self.world_details(subject, &name, level_details)?;
        let seed = if let Some(metadata) = metadata {
            revision.update(metadata.bytes());
            match crate::world::seed(metadata.bytes())? {
                Some(seed) => Some(seed),
                None => {
                    // Shared on-disk layouts, independent of server software.
                    // Prefer the dimension-local overworld file when present;
                    // never substitute a Nether/End seed or bypass a corrupt file.
                    let mut selected = None;
                    for relative in [
                        format!(
                            "{name}/dimensions/minecraft/overworld/data/minecraft/world_gen_settings.dat"
                        ),
                        format!("{name}/data/minecraft/world_gen_settings.dat"),
                    ] {
                        let path = RelativePath::parse(&relative)?;
                        match self
                            .for_remote()
                            .read(subject, &path, crate::world::MAX_LEVEL_BYTES)
                        {
                            Ok(read) => {
                                selected = Some((relative, read));
                                break;
                            }
                            Err(FileError::NotFound) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    let (relative, worldgen) = selected.ok_or(FileError::Corrupt)?;
                    // A changed split seed must invalidate the same world confirmation
                    // revision as a changed embedded seed. Retain ordinary path authority.
                    revision.update(b"\0world-gen-settings\0");
                    revision.update(relative.as_bytes());
                    revision.update(b"\0");
                    revision.update(worldgen.bytes());
                    Some(crate::world::world_generation_seed(worldgen.bytes())?)
                }
            }
        } else {
            None
        };
        Ok((
            WorldStatus {
                name,
                seed,
                configured_seed,
                exists,
                revision: format!("{:x}", revision.finalize()),
                details,
            },
            bytes,
            hash,
            level_hash,
        ))
    }

    /// The active world, and every world folder kept beside it (a root folder
    /// with `level.dat` that is not another world's split dimension). The
    /// active world comes first, then the most recently played.
    pub fn worlds(&self, subject: &Subject) -> Result<(WorldStatus, Vec<WorldSummary>)> {
        let active = self.world(subject)?;
        let listing = self.for_remote().list(subject, None)?;
        let folders: std::collections::BTreeSet<String> = listing
            .entries
            .into_iter()
            .filter(|e| e.kind == EntryKind::Directory)
            .map(|e| e.name)
            .collect();
        let mut items = vec![WorldSummary {
            world_id: active.name.clone(),
            active: true,
            exists: active.exists,
            last_played_at_ms: active.details.last_played_at_ms,
            minecraft_version: active.details.minecraft_version.clone(),
        }];
        for name in &folders {
            if *name == active.name || split_dimension(name, &folders) {
                continue;
            }
            let Ok(level) = RelativePath::parse(&format!("{name}/level.dat")) else {
                continue;
            };
            // A folder that is not a readable world is simply not listed.
            let Ok(read) = self
                .for_remote()
                .read(subject, &level, crate::world::MAX_LEVEL_BYTES)
            else {
                continue;
            };
            let Ok(details) = crate::world::details(read.bytes()) else {
                continue;
            };
            items.push(WorldSummary {
                world_id: name.clone(),
                active: false,
                exists: true,
                last_played_at_ms: details.last_played_at_ms,
                minecraft_version: details.minecraft_version,
            });
        }
        items[1..].sort_by(|a, b| {
            b.last_played_at_ms
                .cmp(&a.last_played_at_ms)
                .then_with(|| a.world_id.cmp(&b.world_id))
        });
        items.truncate(MAX_LISTED_WORLDS);
        Ok((active, items))
    }

    /// Make a kept world active again (the undo of a new world). Same guard as
    /// a new world: owner only, game stopped, and the active world's revision.
    /// Only `level-name` changes; no world folder is touched.
    pub fn select_world(
        &self,
        runtime: &RuntimeHandle,
        subject: &Subject,
        key: &str,
        patch: SelectWorld,
    ) -> Result<Value> {
        if patch.expected_revision.len() != 64
            || !patch
                .expected_revision
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            || patch.world_id.contains('/')
        {
            return Err(FileError::InvalidPath);
        }
        let target = RelativePath::parse(&patch.world_id)?;
        // Already active: nothing to change and no receipt to keep.
        let current = self.world(subject)?;
        if current.name == patch.world_id && current.revision == patch.expected_revision {
            return Ok(json!({
                "world_id": patch.world_id,
                "previous_world": null,
                "outcome": "succeeded",
            }));
        }
        let mut files = self.for_properties(None);
        files.world_write = true;
        let input = json!(["select-world", patch]);
        files.execute_remote(
            subject,
            key,
            input,
            || {
                Ok(vec![
                    (Capability::ConfigEdit.id().into(), String::new()),
                    (Capability::ConfigView.id().into(), String::new()),
                    (
                        Capability::FilesOverwrite.id().into(),
                        "server.properties".into(),
                    ),
                    (
                        Capability::FilesRead.id().into(),
                        format!("{}/level.dat", target.as_str()),
                    ),
                ])
            },
            |files| {
                let hold = StoppedGuard::acquire(runtime, files.db.directory())?;
                let (current, original, original_hash, _) = files.world_observation(subject)?;
                if current.revision != patch.expected_revision || current.name == patch.world_id {
                    return Err(FileError::Conflict(Some(current.revision)));
                }
                // The target must be a world: a folder holding level.dat that is
                // not the split nether or end of another world.
                let siblings = [
                    patch.world_id.strip_suffix("_nether"),
                    patch.world_id.strip_suffix("_the_end"),
                ];
                for base in siblings.into_iter().flatten() {
                    if let Ok(checked) = files.root.resolve(Some(&RelativePath::parse(base)?))
                        && checked.metadata.is_dir()
                    {
                        return Err(FileError::InvalidPath);
                    }
                }
                match files.root.resolve(Some(&target)) {
                    Ok(checked) if checked.metadata.is_dir() => {}
                    Ok(_) => return Err(FileError::NotDirectory),
                    Err(e) => return Err(e),
                }
                let level = RelativePath::parse(&format!("{}/level.dat", target.as_str()))?;
                match files.root.resolve(Some(&level)) {
                    Ok(checked) if checked.metadata.is_file() => {}
                    Ok(_) => return Err(FileError::NotRegular),
                    Err(e) => return Err(e),
                }
                let original_hash = original_hash.ok_or(FileError::NotFound)?;
                let path = RelativePath::parse("server.properties")?;
                let edited = properties::select_world(&original, &patch.world_id)?;
                hold.check()?;
                let mut guarded = files.clone();
                guarded.stopped_guard = Some(hold);
                // The outcome is recorded with the write; replays return it.
                let outcome = json!({
                    "world_id": patch.world_id,
                    "previous_world": current.name,
                    "outcome": "succeeded",
                });
                guarded.remote_outcome = Some(outcome.clone());
                guarded.write(
                    subject,
                    &path,
                    &WritePrecondition::Matches(original_hash),
                    &edited,
                )?;
                Ok(outcome)
            },
        )
    }

    /// Select a fresh world, preserving every existing world/dimension in place.
    /// The single configuration replacement uses ordinary recoverable file admission.
    pub fn new_world(
        &self,
        runtime: &RuntimeHandle,
        subject: &Subject,
        key: &str,
        patch: NewWorld,
    ) -> Result<Value> {
        if patch.seed.len() > 256
            || patch.seed.chars().any(char::is_control)
            || patch.expected_revision.len() != 64
            || !patch
                .expected_revision
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(FileError::InvalidPath);
        }
        self.db
            .read_with(|snapshot| {
                let policy = identity::policy_in(
                    snapshot.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(subject),
                )?;
                if !policy.holds_builtin(BuiltinRole::Owner) {
                    return Err(FileError::from(crate::ControlError::forbidden(
                        identity::DenyReason::OwnerReserved,
                    )));
                }
                Ok(())
            })
            .map_err(FileError::from)?;
        let mut files = self.for_properties(None);
        files.world_write = true;
        let input = json!(["new-world", patch]);
        files.execute_remote(
            subject,
            key,
            input,
            || {
                Ok(vec![
                    (Capability::ConfigEdit.id().into(), String::new()),
                    (Capability::ConfigView.id().into(), String::new()),
                    (
                        Capability::FilesCreate.id().into(),
                        "server.properties".into(),
                    ),
                    (
                        Capability::FilesOverwrite.id().into(),
                        "server.properties".into(),
                    ),
                ])
            },
            |files| {
                let hold = StoppedGuard::acquire(runtime, files.db.directory())?;
                let (current, original, original_hash, _) = files.world_observation(subject)?;
                if current.name != patch.confirm_world
                    || current.revision != patch.expected_revision
                {
                    return Err(FileError::Conflict(Some(current.revision)));
                }
                let name = format!("world-{}", uuid::Uuid::new_v4().simple());
                let candidate = RelativePath::parse(&name)?;
                match files.root.resolve(Some(&candidate)) {
                    Err(FileError::NotFound) => {}
                    Ok(_) => return Err(FileError::Conflict(None)),
                    Err(e) => return Err(e),
                }
                let path = RelativePath::parse("server.properties")?;
                let edited = properties::select_new_world(&original, &name, &patch.seed)?;
                let mut revision = Sha256::new();
                revision.update([1]);
                revision.update(&edited);
                revision.update([0]);
                let details = self.world_details(subject, &name, Default::default())?;
                let status = WorldStatus {
                    name,
                    seed: None,
                    configured_seed: patch.seed.clone(),
                    exists: false,
                    revision: format!("{:x}", revision.finalize()),
                    details,
                };
                let mut preserved = Vec::new();
                for directory in [
                    current.name.clone(),
                    format!("{}_nether", current.name),
                    format!("{}_the_end", current.name),
                ] {
                    match files.root.resolve(Some(&RelativePath::parse(&directory)?)) {
                        Ok(checked) if checked.metadata.is_dir() => preserved.push(directory),
                        Ok(_) => return Err(FileError::NotDirectory),
                        Err(FileError::NotFound) => {}
                        Err(e) => return Err(e),
                    }
                }
                hold.check()?;
                let outcome =
                    json!({"world":status,"preserved_worlds":preserved,"outcome":"succeeded"});
                let mut guarded = files.clone();
                guarded.stopped_guard = Some(hold);
                guarded.remote_outcome = Some(outcome.clone());
                let precondition =
                    original_hash.map_or(WritePrecondition::Absent, WritePrecondition::Matches);
                guarded.write(subject, &path, &precondition, &edited)?;
                Ok(outcome)
            },
        )
    }
}

/// `world_nether` and `world_the_end` beside `world` are its split dimensions.
fn split_dimension(name: &str, folders: &std::collections::BTreeSet<String>) -> bool {
    ["_nether", "_the_end"]
        .into_iter()
        .filter_map(|suffix| name.strip_suffix(suffix))
        .any(|base| folders.contains(base))
}
