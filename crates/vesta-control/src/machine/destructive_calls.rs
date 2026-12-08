//! Record of every authenticated destructive call: who, from which device,
//! when, on what, and how it ended.
//!
//! The row is written before the action runs, so a crash part-way leaves a
//! record with no status. It lives in its own table: writing it changes no
//! Host revision, so clients' revision checks are unaffected, and older
//! agents simply ignore it.
use super::HostState;
use crate::Result;
use rusqlite::params;
use uuid::Uuid;

/// Newest records kept; refused calls are recorded too, so the table is bounded.
const KEPT: i64 = if cfg!(test) { 4 } else { 10_000 };

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DestructiveCall {
    pub action: String,
    pub account_id: Uuid,
    pub device_id: Uuid,
    pub target: String,
    pub at_ms: i64,
    /// The HTTP status returned; `None` while running or after a crash.
    pub status: Option<u16>,
}

impl HostState {
    /// Returns the record's sequence, for [`HostState::finish_destructive_call`].
    pub fn begin_destructive_call(
        &self,
        action: &str,
        account_id: Uuid,
        device_id: Uuid,
        target: &str,
    ) -> Result<i64> {
        let now = self.now_ms();
        self.write(|c| {
            c.execute(
                "INSERT INTO machine_destructive_calls(action,account_id,device_id,target,at_ms) VALUES(?1,?2,?3,?4,?5)",
                params![action, account_id.to_string(), device_id.to_string(), target, now],
            )?;
            let sequence = c.last_insert_rowid();
            c.execute(
                "DELETE FROM machine_destructive_calls WHERE sequence<=?1",
                [sequence - KEPT],
            )?;
            Ok(sequence)
        })
    }

    pub fn finish_destructive_call(&self, sequence: i64, status: u16) -> Result<()> {
        self.write(|c| {
            c.execute(
                "UPDATE machine_destructive_calls SET status=?2 WHERE sequence=?1 AND status IS NULL",
                params![sequence, status],
            )?;
            Ok(())
        })
    }

    /// Newest first.
    pub fn destructive_calls(&self, limit: u32) -> Result<Vec<DestructiveCall>> {
        self.read(|c| {
            let mut statement = c.prepare(
                "SELECT action,account_id,device_id,target,at_ms,status FROM machine_destructive_calls ORDER BY sequence DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<u16>>(5)?,
                ))
            })?;
            let mut calls = Vec::new();
            for row in rows {
                let (action, account, device, target, at_ms, status) = row?;
                calls.push(DestructiveCall {
                    action,
                    account_id: Uuid::parse_str(&account).unwrap_or_default(),
                    device_id: Uuid::parse_str(&device).unwrap_or_default(),
                    target,
                    at_ms,
                    status,
                });
            }
            Ok(calls)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn the_record_keeps_a_bounded_number_of_the_newest_calls() {
        let dir = tempfile::tempdir().unwrap();
        let state = HostState::open(dir.path(), Arc::new(vesta_state::SystemClock)).unwrap();
        let (account, device) = (Uuid::new_v4(), Uuid::new_v4());
        for n in 0..KEPT + 2 {
            let target = format!("/v1/host/servers/{n}");
            state
                .begin_destructive_call("server.remove", account, device, &target)
                .unwrap();
        }
        let calls = state.destructive_calls(u32::MAX).unwrap();
        assert_eq!(calls.len() as i64, KEPT);
        assert_eq!(calls[0].target, format!("/v1/host/servers/{}", KEPT + 1));
    }
}
