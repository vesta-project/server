use super::*;
use sha2::{Digest, Sha256};
use vesta_state::audit::{AuditActor, AuditLog, AuditRecord};

fn engine_error(e: EngineError) -> BackupError {
    match e {
        EngineError::Missing => BackupError::UnknownSnapshot,
        EngineError::Invalid => BackupError::Invalid,
        _ => BackupError::Unavailable,
    }
}
impl Backups {
    pub fn history(&self) -> Result<engine::BackupHistory> {
        let _guard = self
            .inner
            .repository
            .try_lock()
            .map_err(|_| BackupError::Busy)?;
        self.inner.engine.history().map_err(engine_error)
    }
    /// Delete one restore point or safety snapshot. Irreversible, so it needs
    /// `backups.configure` and refuses a kept point, a safety snapshot that backs
    /// an unresolved restore, and a point a waiting job will read.
    pub fn delete_point(&self, subject: &Subject, id: &str) -> Result<()> {
        if !engine::valid_snapshot_id(id) {
            return Err(BackupError::UnknownSnapshot);
        }
        let inner = &self.inner;
        let _guard = inner.repository.try_lock().map_err(|_| BackupError::Busy)?;
        let point = inner
            .engine
            .history()
            .map_err(engine_error)?
            .points
            .into_iter()
            .find(|p| p.id == id)
            .ok_or(BackupError::UnknownSnapshot)?;
        let db = &inner.db;
        let audit = AuditLog::new(db.clone())?;
        db.write(|c| {
            if !allowed(c, db, subject, Capability::BackupsConfigure)? {
                return Ok(Err(BackupError::Forbidden));
            }
            let pinned: i64 = c.query_row(
                "SELECT count(*) FROM backup_jobs WHERE state='recovery_required' AND safety_snapshot_id=?",
                [id],
                |r| r.get(0),
            )?;
            if pinned > 0 {
                return Ok(Err(BackupError::RecoveryPinned));
            }
            if point.kept {
                return Ok(Err(BackupError::Kept));
            }
            let waiting: i64 = c.query_row(
                "SELECT count(*) FROM backup_jobs WHERE state IN ('awaiting_confirmation','queued','running') AND json_valid(target) AND json_extract(target,'$.snapshot')=?",
                [id],
                |r| r.get(0),
            )?;
            if waiting > 0 {
                return Ok(Err(BackupError::Busy));
            }
            if let Err(e) = inner.engine.remove_point(id) {
                return Ok(Err(engine_error(e)));
            }
            audit.append(c, &AuditRecord::new(AuditActor::new(subject.principal.as_str().into(), subject.device.as_str().into(), "backups".into())?, "backups.point.delete".into(), id.into(), "accepted".into(), None, [])?)?;
            Ok(Ok(()))
        })?
    }
    pub fn point_update(
        &self,
        subject: &Subject,
        id: &str,
        update: &engine::PointUpdate,
        key: &str,
    ) -> Result<engine::BackupPoint> {
        self.update_point(subject, id, update, key, None)
    }

    pub fn point_update_checked(
        &self,
        subject: &Subject,
        id: &str,
        update: &engine::PointUpdate,
        key: &str,
        expected: &str,
    ) -> Result<engine::BackupPoint> {
        self.update_point(subject, id, update, key, Some(expected))
    }

    fn update_point(
        &self,
        subject: &Subject,
        id: &str,
        update: &engine::PointUpdate,
        key: &str,
        expected: Option<&str>,
    ) -> Result<engine::BackupPoint> {
        if key.is_empty() || key.len() > 200 {
            return Err(BackupError::Invalid);
        }
        let inner = &self.inner;
        let _guard = inner.repository.try_lock().map_err(|_| BackupError::Busy)?;
        let db = &inner.db;
        let key_hash = Sha256::digest(
            serde_json::to_vec(&(
                "backup-point-v1",
                db.server_id(),
                subject.principal.as_str(),
                subject.device.as_str(),
                key,
            ))
            .map_err(|_| BackupError::Invalid)?,
        );
        let intent = match expected {
            Some(expected) => serde_json::to_vec(&(id, update, expected)),
            None => serde_json::to_vec(&(id, update)),
        }
        .map_err(|_| BackupError::Invalid)?;
        let intent_hash = Sha256::digest(intent);
        let audit = AuditLog::new(db.clone())?;
        let now = db.clock().millis();
        db.write(|c| {
            if !allowed(c, db, subject, Capability::BackupsRestore)? { return Ok(Err(BackupError::Forbidden)); }
            let prior: Option<(Vec<u8>, String)> = c.query_row("SELECT intent_hash,result_json FROM management_permission_receipts WHERE key_hash=?", [key_hash.as_slice()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if let Some((hash, json)) = prior {
                if hash != intent_hash.as_slice() { return Ok(Err(BackupError::IdempotencyConflict)); }
                return Ok(serde_json::from_str(&json).map_err(|_| BackupError::State));
            }
            if let Some(expected) = expected {
                let history = match inner.engine.history() {
                    Ok(history) => history,
                    Err(error) => return Ok(Err(engine_error(error))),
                };
                let Some(point) = history.points.into_iter().find(|point| point.id == id) else {
                    return Ok(Err(BackupError::UnknownSnapshot));
                };
                if point.metadata_revision() != expected {
                    return Ok(Err(BackupError::PointConflict));
                }
            }
            c.execute("DELETE FROM management_permission_receipts WHERE completed_at<?", [now.saturating_sub(90 * 24 * 60 * 60 * 1000)])?;
            let count: i64 = c.query_row("SELECT count(*) FROM management_permission_receipts", [], |r| r.get(0))?;
            if count >= 4096 { return Ok(Err(BackupError::Busy)); }
            let point = match inner.engine.point_update(id, update) { Ok(p) => p, Err(e) => return Ok(Err(engine_error(e))) };
            let json = serde_json::to_string(&point).map_err(|_| vesta_state::StateError::new("backup_receipt_invalid"))?;
            audit.append(c, &AuditRecord::new(AuditActor::new(subject.principal.as_str().into(), subject.device.as_str().into(), "backups".into())?, "backups.point.update".into(), id.into(), "accepted".into(), None, [])?)?;
            c.execute("INSERT INTO management_permission_receipts(key_hash,intent_hash,result_json,completed_at) VALUES(?,?,?,?)", params![key_hash.as_slice(),intent_hash.as_slice(),json,now])?;
            Ok(Ok(point))
        })?
    }
}
