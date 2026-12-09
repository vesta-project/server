//! One newest-first read over the Host's two records: the destructive-call
//! record (every authenticated irreversible or authority-removing call) and
//! the Host change log (`machine_audit`, written with each Host state change).
use super::HostState;
use crate::Result;
use rusqlite::params;

/// Which record a row comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HostAuditSource {
    /// A destructive call, recorded before it ran.
    Call,
    /// A Host state change.
    Change,
}
impl HostAuditSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Change => "change",
        }
    }
}

/// Position after which the next page starts (exclusive), newest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostAuditCursor {
    pub at_ms: i64,
    pub source: HostAuditSource,
    pub sequence: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostAuditEntry {
    pub source: HostAuditSource,
    pub sequence: i64,
    pub action: String,
    /// An account id, or `host`/`local_recovery` for Host-made changes.
    pub actor: String,
    /// The device of a destructive call.
    pub device_id: Option<String>,
    pub target: String,
    pub at_ms: i64,
    /// The HTTP status of a destructive call; `None` while running or after a crash.
    pub status: Option<u16>,
    /// The Host revision a change produced.
    pub revision: Option<i64>,
}
impl HostAuditEntry {
    pub fn cursor(&self) -> HostAuditCursor {
        HostAuditCursor {
            at_ms: self.at_ms,
            source: self.source,
            sequence: self.sequence,
        }
    }
}

impl HostState {
    /// Up to `limit` rows after `after`, newest first, and whether more follow.
    pub fn host_audit(
        &self,
        after: Option<HostAuditCursor>,
        limit: u32,
    ) -> Result<(Vec<HostAuditEntry>, bool)> {
        // Ordering: time, then `change` before `call` at the same instant, then sequence.
        let (at, rank, sequence) = match after {
            Some(c) => (
                c.at_ms,
                match c.source {
                    HostAuditSource::Call => 0,
                    HostAuditSource::Change => 1,
                },
                c.sequence,
            ),
            None => (i64::MAX, 2, i64::MAX),
        };
        self.read(|c| {
            let mut statement = c.prepare(
                "SELECT rank,sequence,action,actor,device_id,target,at_ms,status,revision FROM (
                    SELECT 0 AS rank,sequence,action,account_id AS actor,device_id,target,at_ms,status,NULL AS revision
                        FROM machine_destructive_calls
                    UNION ALL
                    SELECT 1 AS rank,sequence,action,actor,NULL,target,at_ms,NULL,revision
                        FROM machine_audit)
                 WHERE at_ms<?1 OR (at_ms=?1 AND (rank<?2 OR (rank=?2 AND sequence<?3)))
                 ORDER BY at_ms DESC,rank DESC,sequence DESC LIMIT ?4",
            )?;
            let rows = statement.query_map(
                params![at, rank, sequence, i64::from(limit) + 1],
                |r| {
                    Ok(HostAuditEntry {
                        source: if r.get::<_, i64>(0)? == 0 {
                            HostAuditSource::Call
                        } else {
                            HostAuditSource::Change
                        },
                        sequence: r.get(1)?,
                        action: r.get(2)?,
                        actor: r.get(3)?,
                        device_id: r.get(4)?,
                        target: r.get(5)?,
                        at_ms: r.get(6)?,
                        status: r.get(7)?,
                        revision: r.get(8)?,
                    })
                },
            )?;
            let mut entries = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            let more = entries.len() > limit as usize;
            entries.truncate(limit as usize);
            Ok((entries, more))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn calls_and_changes_page_newest_first_without_gaps_or_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let state = HostState::open(dir.path(), Arc::new(vesta_state::SystemClock)).unwrap();
        let (account, device) = (Uuid::new_v4(), Uuid::new_v4());
        for n in 0..3 {
            state
                .begin_destructive_call("server.remove", account, device, &format!("/t/{n}"))
                .unwrap();
        }
        state
            .claim(Uuid::new_v4(), "Owner", [7; 32])
            .expect("claim writes Host changes");
        let (all, more) = state.host_audit(None, 1000).unwrap();
        assert!(!more);
        assert!(all.iter().any(|e| e.source == HostAuditSource::Change));
        assert_eq!(
            all.iter()
                .filter(|e| e.source == HostAuditSource::Call)
                .count(),
            3
        );
        // Newest first.
        assert!(all.windows(2).all(|w| w[0].at_ms >= w[1].at_ms));
        // Two at a time reaches the same rows in the same order.
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let (page, more) = state.host_audit(after, 2).unwrap();
            after = page.last().map(HostAuditEntry::cursor);
            paged.extend(page);
            if !more {
                break;
            }
        }
        assert_eq!(paged, all);
    }
}
