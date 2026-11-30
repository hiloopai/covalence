//! Local broker authority and retry window. The database lives in the private store,
//! never in a caller's workspace. FULL commits order intent, journal effect and outcome.

use covalence_cas_mount::backend::{ControlError, RequestId};
use covalence_cas_workspace::WorkspaceId;
use covalence_lib_sqlite::{Connection, Transaction};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) const HORIZON: u64 = 600;
const LIMIT: i64 = 4096;
pub(crate) const JOURNAL_WAIT: Duration = Duration::from_secs(5);
pub(crate) const FORK: i64 = 1;
pub(crate) const SNAP: i64 = 2;

fn sql(e: covalence_lib_sqlite::Error) -> io::Error {
    match e.code().primary() {
        covalence_lib_sqlite::ResultCode::FULL => io::Error::from_raw_os_error(libc::ENOSPC),
        covalence_lib_sqlite::ResultCode::BUSY => io::Error::from_raw_os_error(libc::EBUSY),
        _ => io::Error::other(e),
    }
}

#[derive(Clone)]
pub(crate) struct Authority {
    path: PathBuf,
    pub tenant: WorkspaceId,
    pub root: WorkspaceId,
}

impl Authority {
    pub fn open(state: &Path, tenant: WorkspaceId, root: WorkspaceId) -> io::Result<Self> {
        let this = Self {
            path: state.join("broker-v2.sqlite"),
            tenant,
            root,
        };
        let db = this.db()?;
        let mode: String = db
            .query_one_with("PRAGMA journal_mode=WAL", (), |r| r.column(0))
            .map_err(sql)?;
        if mode != "wal" {
            return Err(io::Error::other("broker journal requires WAL"));
        }
        db.execute_batch("
            CREATE TABLE IF NOT EXISTS grant_v2(tenant BLOB,root BLOB,uid INTEGER,epoch INTEGER NOT NULL,
                PRIMARY KEY(tenant,root)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS clock_v2(id INTEGER PRIMARY KEY CHECK(id=1),floor INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS busy_release(tenant BLOB,root BLOB,slot BLOB,parent BLOB NOT NULL,
                child BLOB NOT NULL,epoch INTEGER NOT NULL, PRIMARY KEY(tenant,root,slot)) WITHOUT ROWID;
            INSERT OR IGNORE INTO clock_v2 VALUES(1,0);
            CREATE TABLE IF NOT EXISTS replay_v2(tenant BLOB,parent BLOB,op INTEGER,id BLOB,
                fingerprint BLOB NOT NULL,principal INTEGER NOT NULL,fence INTEGER NOT NULL,epoch INTEGER NOT NULL,
                seed BLOB NOT NULL,expires INTEGER NOT NULL,outcome BLOB, PRIMARY KEY(tenant,parent,op,id)) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS replay_expiry ON replay_v2(expires);").map_err(sql)?;
        File::open(state)?.sync_all()?;
        Ok(this)
    }

    fn db(&self) -> io::Result<Connection> {
        self.connect(JOURNAL_WAIT)
    }

    fn connect(&self, timeout: Duration) -> io::Result<Connection> {
        let db = Connection::open(&self.path).map_err(sql)?;
        db.busy_timeout(timeout).map_err(sql)?;
        db.execute_batch("PRAGMA synchronous=FULL").map_err(sql)?;
        Ok(db)
    }

    pub fn initial_policy(&self, uid: u32) -> io::Result<()> {
        self.db()?
            .execute(
                "INSERT INTO grant_v2 VALUES(?1,?2,?3,1) ON CONFLICT(tenant,root) DO NOTHING",
                (&(self.tenant.0), &(self.root.0), &(uid)),
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn policy(&self, uid: Option<u32>, epoch: i64) -> io::Result<()> {
        if epoch <= 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let n = self.db()?.execute_changed("INSERT INTO grant_v2 VALUES(?1,?2,?3,?4) ON CONFLICT(tenant,root) DO UPDATE SET uid=excluded.uid, epoch=excluded.epoch WHERE excluded.epoch > epoch",
            (&(self.tenant.0), &(self.root.0), &(uid), &(epoch))).map_err(sql)?;
        if n == 0 {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(())
    }

    fn epoch(&self, db: &Connection, uid: u32) -> io::Result<i64> {
        db.query_row_with(
            "SELECT epoch FROM grant_v2 WHERE tenant=?1 AND root=?2 AND uid=?3",
            (&(self.tenant.0), &(self.root.0), &(uid)),
            |r| r.column(0),
        )
        .map_err(sql)?
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EACCES))
    }
    pub fn authorize(&self, uid: u32) -> io::Result<()> {
        self.epoch(&self.db()?, uid).map(drop)
    }

    // One restart acknowledgement per provisioned slot. No descriptor or mount authority.
    pub fn prepare_release(
        &self,
        parent: WorkspaceId,
        uid: u32,
        child: WorkspaceId,
        slot: &[u8],
    ) -> io::Result<()> {
        if self.busy_slot(parent, uid, child)?.as_deref() == Some(slot) {
            return Ok(());
        }
        // Do not wait on another SQLite writer while holding the placement lock.
        let n = self.connect(Duration::ZERO)?.execute_changed(
            "INSERT OR REPLACE INTO busy_release SELECT tenant,root,?4,?5,?6,epoch FROM grant_v2
             WHERE tenant=?1 AND root=?2 AND uid=?3",
            &[covalence_lib_sqlite::ToSql::to_sql(&(self.tenant.0)), covalence_lib_sqlite::ToSql::to_sql(&(self.root.0)), covalence_lib_sqlite::ToSql::to_sql(&(uid)), covalence_lib_sqlite::ToSql::to_sql(&(slot)), covalence_lib_sqlite::ToSql::to_sql(&(parent.0)), covalence_lib_sqlite::ToSql::to_sql(&(child.0))],
        ).map_err(sql)?;
        if n == 1 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        }
    }

    pub fn busy_slot(
        &self,
        parent: WorkspaceId,
        uid: u32,
        child: WorkspaceId,
    ) -> io::Result<Option<Vec<u8>>> {
        self.db()?
            .query_row_with(
                "SELECT slot FROM busy_release JOIN grant_v2 USING(tenant,root,epoch)
             WHERE tenant=?1 AND root=?2 AND uid=?3 AND parent=?4 AND child=?5",
                &[
                    covalence_lib_sqlite::ToSql::to_sql(&(self.tenant.0)),
                    covalence_lib_sqlite::ToSql::to_sql(&(self.root.0)),
                    covalence_lib_sqlite::ToSql::to_sql(&(uid)),
                    covalence_lib_sqlite::ToSql::to_sql(&(parent.0)),
                    covalence_lib_sqlite::ToSql::to_sql(&(child.0)),
                ],
                |row| row.column(0),
            )
            .map_err(sql)
    }

    pub fn clear_busy(&self, slot: &[u8], wait: Duration) -> io::Result<()> {
        self.connect(wait)?
            .execute(
                "DELETE FROM busy_release WHERE tenant=?1 AND root=?2 AND slot=?3",
                (&(self.tenant.0), &(self.root.0), &(slot)),
            )
            .map_err(sql)?;
        Ok(())
    }

    fn clock() -> io::Result<i64> {
        i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_secs(),
        )
        .map_err(io::Error::other)
    }

    // Commit collection and the anti-rollback watermark *before* rejecting an expired ID.
    fn collect_at(&self, db: &mut Connection, wall: i64) -> io::Result<i64> {
        let tx = Transaction::immediate(db).map_err(sql)?;
        let now: i64 = tx
            .query_one_with(
                "UPDATE clock_v2 SET floor=max(floor,?1) WHERE id=1 RETURNING floor",
                (wall,),
                |r| r.column(0),
            )
            .map_err(sql)?;
        tx.execute("DELETE FROM replay_v2 WHERE expires <= ?1", (now,))
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(now)
    }

    pub fn collect(&self) -> io::Result<()> {
        // Collection is opportunistic. Never wait behind a fork or snapshot.
        let mut db = self.connect(Duration::ZERO)?;
        let now = Self::clock()?;
        let due = db
            .query_one_with(
                "SELECT EXISTS(SELECT 1 FROM replay_v2 WHERE expires<=?1)",
                (now,),
                |r| r.column::<bool>(0),
            )
            .map_err(sql)?;
        if due {
            self.collect_at(&mut db, now)?;
        }
        Ok(())
    }

    pub fn receipt(&self, parent: WorkspaceId, id: RequestId, uid: u32) -> io::Result<RequestId> {
        let db = self.db()?;
        self.epoch(&db, uid)?;
        db.query_row_with("SELECT outcome FROM replay_v2 WHERE tenant=?1 AND parent=?2 AND op=?3 AND id=?4 AND outcome IS NOT NULL AND expires > max(?5,(SELECT floor FROM clock_v2))",&[covalence_lib_sqlite::ToSql::to_sql(&(self.tenant.0)), covalence_lib_sqlite::ToSql::to_sql(&(parent.0)), covalence_lib_sqlite::ToSql::to_sql(&(SNAP)), covalence_lib_sqlite::ToSql::to_sql(&(id)), covalence_lib_sqlite::ToSql::to_sql(&(Self::clock()?))],|r|r.column(0)).map_err(sql)?.ok_or_else(||io::Error::from_raw_os_error(libc::ETIMEDOUT))
    }

    /// First commit a random effect token. A crash during the action resumes that same token.
    /// Serialize the effect with current policy, and persist its outcome before caller delivery.
    pub fn run(
        &self,
        key: Key,
        fingerprint: [u8; 32],
        effect: impl FnOnce([u8; 32]) -> Result<[u8; 16], ControlError>,
    ) -> Result<[u8; 16], ControlError> {
        self.run_seeded(key, fingerprint, Ok, effect)
            .map(|(id, _)| id)
    }

    pub fn run_seeded(
        &self,
        key: Key,
        fingerprint: [u8; 32],
        reserve: impl FnOnce([u8; 32]) -> Result<[u8; 32], ControlError>,
        effect: impl FnOnce([u8; 32]) -> Result<[u8; 16], ControlError>,
    ) -> Result<([u8; 16], [u8; 32]), ControlError> {
        let mut db = self.db()?;
        let now = self.collect_at(&mut db, Self::clock()?)?;
        let issue = i64::from_le_bytes(key.id[..8].try_into().unwrap());
        let expires = issue
            .checked_add(HORIZON as i64)
            .ok_or(ControlError::Expired)?;
        if issue < 0 || issue > now || expires <= now {
            return Err(ControlError::Expired);
        }
        let lookup = (&(self.tenant.0), &(key.parent.0), &(key.op), &(key.id));
        let tx = Transaction::immediate(&db).map_err(sql)?;
        let epoch = self.epoch(&tx, key.uid)?;
        // Another connection may have collected records after our clock transaction.
        let floor: i64 = tx
            .query_one_with("SELECT floor FROM clock_v2", (), |r| r.column(0))
            .map_err(sql)?;
        if expires <= floor {
            return Err(ControlError::Expired);
        }
        let prior = tx.query_row_with("SELECT fingerprint, outcome, seed FROM replay_v2 WHERE tenant=?1 AND parent=?2 AND op=?3 AND id=?4",lookup,|r|Ok((r.column::<[u8;32]>(0)?,r.column::<Option<[u8;16]>>(1)?,r.column::<[u8;32]>(2)?))).map_err(sql)?;
        let local = if let Some((fp, outcome, seed)) = prior {
            if fp != fingerprint {
                return Err(ControlError::RequestMismatch);
            }
            if let Some(outcome) = outcome {
                return Ok((outcome, seed));
            }
            seed
        } else {
            let n: i64 = tx
                .query_one_with(
                    "SELECT count(*) FROM replay_v2 WHERE tenant=?1",
                    (self.tenant.0,),
                    |r| r.column(0),
                )
                .map_err(sql)?;
            if n >= LIMIT {
                return Err(ControlError::Budget);
            }
            tx.query_one_with(
                "INSERT INTO replay_v2 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,randomblob(32),?9,NULL) RETURNING seed",
                &[covalence_lib_sqlite::ToSql::to_sql(&(self.tenant.0)), covalence_lib_sqlite::ToSql::to_sql(&(key.parent.0)), covalence_lib_sqlite::ToSql::to_sql(&(key.op)), covalence_lib_sqlite::ToSql::to_sql(&(key.id)), covalence_lib_sqlite::ToSql::to_sql(&(fingerprint)), covalence_lib_sqlite::ToSql::to_sql(&(key.uid)), covalence_lib_sqlite::ToSql::to_sql(&(i64::try_from(key.fence).map_err(|_| ControlError::Fenced)?)), covalence_lib_sqlite::ToSql::to_sql(&(epoch)), covalence_lib_sqlite::ToSql::to_sql(&(expires))], |r| r.column(0),
            )
            .map_err(sql)?
        };
        // A foreign request mismatch must not poison a fresh worker's journal.
        // The shared reservation itself is idempotent even if this transaction rolls back.
        let shared = reserve(local)?;
        tx.commit().map_err(sql)?;
        let tx = Transaction::immediate(&db).map_err(sql)?;
        self.epoch(&tx, key.uid)?;
        let (seed, prior) = tx.query_row_with("SELECT seed,outcome FROM replay_v2 WHERE tenant=?1 AND parent=?2 AND op=?3 AND id=?4 AND expires>max(?5,(SELECT floor FROM clock_v2))",&[covalence_lib_sqlite::ToSql::to_sql(&(self.tenant.0)), covalence_lib_sqlite::ToSql::to_sql(&(key.parent.0)), covalence_lib_sqlite::ToSql::to_sql(&(key.op)), covalence_lib_sqlite::ToSql::to_sql(&(key.id)), covalence_lib_sqlite::ToSql::to_sql(&(Self::clock()?))],|r|Ok((r.column::<[u8;32]>(0)?,r.column::<Option<[u8;16]>>(1)?))).map_err(sql)?.ok_or(ControlError::Expired)?;
        if let Some(out) = prior {
            return Ok((out, seed));
        }
        let outcome = effect(shared)?;
        tx.execute(
            "UPDATE replay_v2 SET outcome=?5 WHERE tenant=?1 AND parent=?2 AND op=?3 AND id=?4",
            &[
                covalence_lib_sqlite::ToSql::to_sql(&(self.tenant.0)),
                covalence_lib_sqlite::ToSql::to_sql(&(key.parent.0)),
                covalence_lib_sqlite::ToSql::to_sql(&(key.op)),
                covalence_lib_sqlite::ToSql::to_sql(&(key.id)),
                covalence_lib_sqlite::ToSql::to_sql(&(outcome)),
            ],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok((outcome, seed))
    }
}

pub(crate) struct Key {
    pub parent: WorkspaceId,
    pub uid: u32,
    pub fence: u64,
    pub op: i64,
    pub id: RequestId,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fork_slot_cleanup_waits_for_the_journal_writer() {
        let temp = tempfile::tempdir().unwrap();
        let root = WorkspaceId([2; 16]);
        let authority = Authority::open(temp.path(), WorkspaceId([1; 16]), root).unwrap();
        let writer = authority.db().unwrap();
        let tx = Transaction::immediate(&writer).unwrap();

        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let cleanup = scope.spawn(|| {
                ready.wait();
                authority.clear_busy(b"slot", JOURNAL_WAIT)
            });
            ready.wait();
            std::thread::sleep(Duration::from_millis(100));
            tx.commit().unwrap();
            cleanup.join().unwrap().unwrap();
        });
    }

    #[test]
    fn foreign_mismatch_does_not_claim_local_key_and_delivery_reuses_local_intent() {
        let temp = tempfile::tempdir().unwrap();
        let root = WorkspaceId([2; 16]);
        let a = Authority::open(temp.path(), WorkspaceId([1; 16]), root).unwrap();
        a.initial_policy(1000).unwrap();
        let mut id = [9; 16];
        id[..8].copy_from_slice(&Authority::clock().unwrap().to_le_bytes());
        let key = || Key {
            parent: root,
            uid: 1000,
            fence: 1,
            op: FORK,
            id,
        };
        assert!(matches!(
            a.run_seeded(
                key(),
                [0; 32],
                |_| Err(ControlError::RequestMismatch),
                |_| unreachable!()
            ),
            Err(ControlError::RequestMismatch)
        ));
        let shared = [42; 32];
        let result = a
            .run_seeded(
                key(),
                [1; 32],
                |_| Ok(shared),
                |effect| {
                    assert_eq!(effect, shared);
                    Ok(effect[..16].try_into().unwrap())
                },
            )
            .unwrap();
        assert_eq!(result.0, [42; 16]);
        assert_eq!(
            a.run_seeded(key(), [1; 32], |_| unreachable!(), |_| unreachable!())
                .unwrap(),
            result
        );
    }
    #[test]
    fn open_upgrades_rollback_journal_and_every_connection_uses_full_sync() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("broker-v2.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE legacy(x)")
            .unwrap();
        let a = Authority::open(temp.path(), WorkspaceId([1; 16]), WorkspaceId([2; 16])).unwrap();
        let db = a.db().unwrap();
        assert_eq!(
            db.query_one_with("PRAGMA journal_mode", (), |r| r.column::<String>(0))
                .unwrap(),
            "wal"
        );
        assert_eq!(
            db.query_one_with("PRAGMA synchronous", (), |r| r.column::<i64>(0))
                .unwrap(),
            2
        );
    }
    #[test]
    fn pending_effect_and_collected_outcome_survive_takeover_and_clock_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let root = WorkspaceId([8; 16]);
        let open = || Authority::open(temp.path(), WorkspaceId([1; 16]), root).unwrap();
        let a = open();
        a.policy(Some(4), 1).unwrap();
        let now = Authority::clock().unwrap();
        let mut id = [9; 16];
        id[..8].copy_from_slice(&now.to_le_bytes());
        let key = |uid, fence| Key {
            parent: root,
            uid,
            fence,
            op: FORK,
            id,
        };
        let mut token = [0; 32];
        assert!(
            a.run(key(4, 11), [7; 32], |seed| {
                token = seed;
                Err(ControlError::NoSpace)
            })
            .is_err()
        );
        drop(a);
        let a = open();
        a.policy(Some(5), 2).unwrap();
        assert!(matches!(
            a.run(key(4, 11), [7; 32], |_| unreachable!()),
            Err(ControlError::Io(_))
        ));
        assert!(matches!(
            a.run(key(5, 12), [0; 32], |_| unreachable!()),
            Err(ControlError::RequestMismatch)
        ));
        assert_eq!(
            a.run(key(5, 12), [7; 32], |seed| {
                assert_eq!(seed, token);
                Ok([3; 16])
            })
            .unwrap(),
            [3; 16]
        );
        assert_eq!(
            a.run(key(5, 12), [7; 32], |_| unreachable!()).unwrap(),
            [3; 16]
        );
        let mut db = a.db().unwrap();
        assert_eq!(
            db.query_one_with("SELECT principal,epoch,fence FROM replay_v2", (), |r| Ok((
                r.column::<i64>(0)?,
                r.column::<i64>(1)?,
                r.column::<i64>(2)?
            )))
            .unwrap(),
            (4, 1, 11)
        );
        a.collect_at(&mut db, now + HORIZON as i64).unwrap();
        assert_eq!(
            db.query_one_with("SELECT count(*) FROM replay_v2", (), |r| r.column::<i64>(0))
                .unwrap(),
            0
        );
        assert!(matches!(
            open().run(key(5, 13), [7; 32], |_| unreachable!()),
            Err(ControlError::Expired)
        ));
    }
}
