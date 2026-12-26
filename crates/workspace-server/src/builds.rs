//! Durable, owner-scoped build progress. The SQLite rows contain only a
//! closed projection of builder messages, never Docker's raw output.
use crate::{storage, workspaces::WorkspaceError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::path::Path;
use workspace_runtime::build_progress::BuildEvent;

const MAX_EVENTS: i64 = 256;
pub const MAX_PAGE: u64 = 100;
pub(crate) fn db(e: impl std::fmt::Display) -> WorkspaceError {
    WorkspaceError::Database(e.to_string())
}

#[derive(Serialize, Debug)]
pub struct Status {
    pub build_id: String,
    pub state: String,
    pub stage: String,
    pub error_code: Option<String>,
    pub started_at_unix: i64,
    pub updated_at_unix: i64,
    pub elapsed_seconds: i64,
    pub total_events: i64,
    pub truncated: bool,
}
#[derive(Serialize, Debug)]
pub struct Event {
    pub offset: i64,
    pub at_unix: i64,
    pub message: String,
    pub step: Option<u16>,
}
#[derive(Serialize, Debug)]
pub struct Page {
    pub events: Vec<Event>,
    pub first_offset: i64,
    pub next_offset: i64,
    pub has_more: bool,
    pub truncated: bool,
}

pub fn reserve(c: &Connection, ws: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO image_builds(id,workspace_id,state,stage,created,updated)
               VALUES (?1,?2,'queued','waiting_builder',unixepoch(),unixepoch())",
        params![uuid::Uuid::new_v4().to_string(), ws],
    )?;
    Ok(())
}

pub fn record(
    c: &mut Connection,
    ws: &str,
    events: &[BuildEvent],
    dropped: bool,
) -> rusqlite::Result<()> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for e in events {
        // A trailing DONE from another pipe must not move exporting/loading
        // back to building. A cache reuse terminates only this owner's stream.
        tx.execute("INSERT INTO image_build_events(build_id,seq,ts,message,step)
                    SELECT id,total,unixepoch(),?2,?3 FROM image_builds WHERE workspace_id=?1 AND state NOT IN ('ready','failed')",
                    params![ws,e.message,e.step])?;
        tx.execute(
            "UPDATE image_builds SET state=CASE
                     WHEN state='loading' AND ?2 IN ('building','exporting') THEN state
                     WHEN state='exporting' AND ?2='building' THEN state ELSE ?2 END,
                     error_code=CASE WHEN ?3 IN ('disk_full','checksum_failed','download_failed','builder_verification_failed','build_timed_out') THEN ?3
                        WHEN ?2='failed' THEN coalesce(error_code,?3)
                        WHEN ?2='ready' THEN NULL ELSE error_code END,
                     stage=CASE WHEN ?3='builder_output' THEN stage ELSE ?3 END,total=total+1,dropped=max(dropped,?4),updated=unixepoch()
                     WHERE workspace_id=?1 AND state NOT IN ('ready','failed')",
            params![ws, e.phase, e.message, dropped],
        )?;
    }
    tx.execute("DELETE FROM image_build_events WHERE build_id=(SELECT id FROM image_builds WHERE workspace_id=?1)
                AND seq<(SELECT total-?2 FROM image_builds WHERE workspace_id=?1)",params![ws,MAX_EVENTS])?;
    tx.commit()
}

pub fn cleanup(c: &Connection) -> rusqlite::Result<usize> {
    c.execute("DELETE FROM image_builds WHERE state IN ('ready','failed') AND updated < unixepoch()-604800",[])
}

pub fn recover(dir: &Path) -> Result<(), WorkspaceError> {
    let mut c = storage::open(dir).map_err(db)?;
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)?;
    // No inherited subprocess can complete the previous server's lifecycle.
    tx.execute("UPDATE workspaces SET state='failed',error='preparation interrupted by service restart',updated_at_unix=unixepoch() WHERE state='preparing'",[]).map_err(db)?;
    tx.execute("UPDATE image_specs SET state='failed',error='service restarted',updated_at_unix=unixepoch() WHERE state='building'",[]).map_err(db)?;
    tx.execute("UPDATE image_builds SET state='failed',stage='service_restarted',error_code='service_restarted',updated=unixepoch() WHERE state NOT IN ('ready','failed')",[]).map_err(db)?;
    cleanup(&tx).map_err(db)?;
    tx.commit().map_err(db)
}

pub(crate) fn status(
    c: &Connection,
    owner: &str,
    key: &str,
    by_workspace: bool,
) -> Result<Option<Status>, WorkspaceError> {
    c.query_row("SELECT b.id,b.state,b.stage,b.created,b.updated,
                max(0,(CASE WHEN b.state IN ('ready','failed') THEN b.updated ELSE unixepoch() END)-b.created),b.total,(b.dropped OR b.total>?4),b.error_code
                FROM image_builds b JOIN workspaces w ON w.id=b.workspace_id WHERE w.owner_id=?1
                AND ((?3 AND b.workspace_id=?2) OR (NOT ?3 AND b.id=?2))",
                params![owner,key,by_workspace,MAX_EVENTS], |r| Ok(Status { build_id:r.get(0)?,state:r.get(1)?,stage:r.get(2)?,started_at_unix:r.get(3)?,updated_at_unix:r.get(4)?,elapsed_seconds:r.get(5)?,total_events:r.get(6)?,truncated:r.get(7)?,error_code:r.get(8)? })).optional().map_err(db)
}
pub(crate) fn page(
    c: &mut Connection,
    owner: &str,
    build: &str,
    offset: u64,
    limit: u64,
) -> Result<Option<Page>, WorkspaceError> {
    if limit == 0 || limit > MAX_PAGE || offset > i64::MAX as u64 {
        return Err(WorkspaceError::Invalid("invalid build log offset/limit"));
    }
    let tx = c.transaction().map_err(db)?;
    let Some(s) = status(&tx, owner, build, false)? else {
        return Ok(None);
    };
    let first = (s.total_events - MAX_EVENTS).max(0);
    let at = (offset as i64).clamp(first, s.total_events);
    let mut stmt=tx.prepare("SELECT seq,ts,message,step FROM image_build_events WHERE build_id=?1 AND seq>=?2 ORDER BY seq LIMIT ?3").map_err(db)?;
    let events = stmt
        .query_map(params![build, at, limit as i64], |r| {
            Ok(Event {
                offset: r.get(0)?,
                at_unix: r.get(1)?,
                message: r.get(2)?,
                step: r.get(3)?,
            })
        })
        .map_err(db)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db)?;
    let next = events.last().map_or(at, |e| e.offset + 1);
    Ok(Some(Page {
        events,
        first_offset: first,
        next_offset: next,
        has_more: next < s.total_events,
        truncated: s.truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn seed(c: &Connection, owner: &str, ws: &str, project: i64) -> String {
        c.execute("INSERT OR IGNORE INTO users (id,issuer,subject,created_at_unix,updated_at_unix) VALUES (?1,'https://example.test',?1,0,0)",[owner]).unwrap();
        c.execute("INSERT INTO workspaces(id,owner_id,name,execution_mode,state,capabilities,image,network_mode,cpu_millis,memory_mib,pids,disk_mib,files,max_job_seconds,project_id,created_at_unix,updated_at_unix,last_activity_unix,ttl_seconds,expires_at_unix)
            VALUES(?1,?2,'private workspace','ephemeral','preparing','[]','base','none',100,64,16,128,1000,30,?3,0,0,0,60,60)", params![ws,owner,project]).unwrap();
        reserve(c, ws).unwrap();
        status(c, owner, ws, true).unwrap().unwrap().build_id
    }

    #[test]
    fn streams_are_owner_bound_paged_monotone_and_restart_safe() {
        let d = tempfile::tempdir().unwrap();
        storage::initialize(d.path()).unwrap();
        let mut c = storage::open(d.path()).unwrap();
        let a = seed(&c, "alice", "workspace-a", 1);
        let b = seed(&c, "bob", "workspace-b", 2);
        assert_ne!(a, b);
        assert_eq!(
            status(&c, "alice", &a, false).unwrap().unwrap().state,
            "queued"
        );
        assert!(status(&c, "alice", &b, false).unwrap().is_none());
        assert!(page(&mut c, "bob", &a, 0, 10).unwrap().is_none());
        assert!(page(&mut c, "alice", &a, 0, 101).is_err());
        assert!(page(&mut c, "alice", &a, u64::MAX, 1).is_err());
        record(
            &mut c,
            "workspace-a",
            &[BuildEvent::new("building", "step_started"); 300],
            false,
        )
        .unwrap();
        record(
            &mut c,
            "workspace-a",
            &[
                BuildEvent::new("exporting", "exporting_image"),
                BuildEvent::new("loading", "loading_image"),
                BuildEvent::new("building", "step_finished"),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            status(&c, "alice", &a, false).unwrap().unwrap().state,
            "loading"
        );
        let p = page(&mut c, "alice", &a, 0, 2).unwrap().unwrap();
        assert!(p.truncated && p.has_more);
        assert_eq!((p.first_offset, p.next_offset), (47, 49));
        let p = page(&mut c, "alice", &a, 302, 9).unwrap().unwrap();
        assert!(!p.has_more);
        assert_eq!(p.events[0].message, "step_finished");
        record(
            &mut c,
            "workspace-a",
            &[BuildEvent::new("ready", "image_ready")],
            false,
        )
        .unwrap();
        record(
            &mut c,
            "workspace-a",
            &[BuildEvent::new("failed", "image_build_failed")],
            false,
        )
        .unwrap();
        drop(c);
        recover(d.path()).unwrap(); // New connection, same durable DB.
        let mut c = storage::open(d.path()).unwrap();
        assert_eq!(
            status(&c, "alice", &a, false).unwrap().unwrap().stage,
            "image_ready"
        );
        assert_eq!(
            status(&c, "bob", &b, false).unwrap().unwrap().stage,
            "service_restarted"
        );
        assert!(
            page(&mut c, "bob", &b, 0, 10)
                .unwrap()
                .unwrap()
                .events
                .is_empty()
        );
        c.execute("UPDATE image_builds SET updated=0 WHERE id=?1", [&a])
            .unwrap();
        assert_eq!(cleanup(&c).unwrap(), 1);
        assert!(page(&mut c, "alice", &a, 0, 10).unwrap().is_none());
        assert!(status(&c, "bob", &b, false).unwrap().is_some());
        assert_eq!(
            c.query_row("SELECT count(*) FROM image_build_events", [], |row| row
                .get::<_, u32>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn parallel_owner_streams_do_not_share_events_on_reuse_or_failure() {
        let d = tempfile::tempdir().unwrap();
        storage::initialize(d.path()).unwrap();
        let mut c = storage::open(d.path()).unwrap();
        let a = seed(&c, "a", "w1", 1);
        let b = seed(&c, "b", "w2", 2);
        std::thread::scope(|s| {
            for (ws, phase, message) in [
                ("w1", "ready", "image_reused"),
                ("w2", "failed", "image_build_failed"),
            ] {
                let root = d.path();
                s.spawn(move || {
                    let mut c = storage::open(root).unwrap();
                    record(&mut c, ws, &[BuildEvent::new(phase, message)], false).unwrap();
                });
            }
        });
        let p = page(&mut c, "a", &a, 0, 10).unwrap().unwrap();
        assert_eq!(p.events.len(), 1);
        assert_eq!(p.events[0].message, "image_reused");
        let p = page(&mut c, "b", &b, 0, 10).unwrap().unwrap();
        assert_eq!(p.events.len(), 1);
        assert_eq!(p.events[0].message, "image_build_failed");
    }
}
