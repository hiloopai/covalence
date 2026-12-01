use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Barrier, mpsc};

use covalence_cas_sqlite::FossilCas;
use covalence_cas_trait::{Cas, Error, Get, Put};
use covalence_lib_cid::{Blake3, Cid, Format, Multicodec};
use covalence_lib_sqlite::{Connection, ValueRef as SqlValue};

/// Builds its repository with Fossil itself, so the reader is tested against
/// an independent compressor, delta encoder, and schema implementation.
struct Repository {
    _directory: tempfile::TempDir,
    fossil: OsString,
    config: PathBuf,
    checkout: PathBuf,
    path: PathBuf,
}

impl Repository {
    fn create() -> Option<Self> {
        let explicit = std::env::var_os("FOSSIL");
        let fossil = explicit.clone().unwrap_or_else(|| "fossil".into());
        match Command::new(&fossil).arg("version").output() {
            Ok(output) => assert!(output.status.success(), "Fossil version failed"),
            Err(error) if explicit.is_none() && error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!(
                    "Fossil CLI unavailable; enter nix develop or set FOSSIL to run this test"
                );
                return None;
            }
            Err(error) => panic!("cannot run Fossil: {error}"),
        }
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        let checkout = directory.path().join("checkout");
        std::fs::create_dir(&config).unwrap();
        std::fs::create_dir(&checkout).unwrap();
        let path = directory.path().join("repository.fossil");
        let repository = Self {
            _directory: directory,
            fossil,
            config,
            checkout,
            path,
        };
        repository.run([
            OsStr::new("init"),
            OsStr::new("--sha1"),
            OsStr::new("--admin-user"),
            OsStr::new("covalence"),
            OsStr::new("--date-override"),
            OsStr::new("2026-01-01T00:00:00Z"),
            repository.path.as_os_str(),
        ]);
        repository.run([OsStr::new("open"), repository.path.as_os_str()]);
        Some(repository)
    }

    fn run<I, S>(&self, arguments: I) -> Vec<u8>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = Command::new(&self.fossil)
            .args(arguments)
            .args(["--user", "covalence"])
            .env("FOSSIL_HOME", &self.config)
            .current_dir(&self.checkout)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Fossil failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn put(&self, name: &str, bytes: &[u8], hash: Multicodec) -> (i64, Cid) {
        let file = self.config.join(name);
        std::fs::write(&file, bytes).unwrap();
        self.run([OsStr::new("test-content-put"), file.as_os_str()]);
        let digest = hash.digest(bytes).unwrap();
        let uuid: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let rid = self
            .database()
            .query_row_with("SELECT rid FROM blob WHERE uuid=?1", (&uuid,), |row| {
                row.column::<i64>(0)
            })
            .unwrap()
            .unwrap();
        let cid = Cid::new(
            Format {
                codec: Multicodec::RAW,
                hash,
            },
            &digest,
        )
        .unwrap();
        (rid, cid)
    }

    fn deltify(&self, target: i64, base: i64) {
        self.run([
            "test-content-deltify",
            &target.to_string(),
            &base.to_string(),
            "--force",
        ]);
        let source: i64 = self
            .database()
            .query_row_with("SELECT srcid FROM delta WHERE rid=?1", (target,), |row| {
                row.column::<i64>(0)
            })
            .unwrap()
            .unwrap();
        assert_eq!(source, base, "Fossil must actually generate a delta");
    }

    fn database(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }

    fn undelta(&self, target: i64) {
        // test-content-undelta updates blob and delta in separate autocommits.
        // Use Fossil's own codecs inside one transaction, as normal writers do.
        let sql = format!(
            "BEGIN IMMEDIATE;
             UPDATE blob SET content=compress(content(uuid)) WHERE rid={target};
             DELETE FROM delta WHERE rid={target}; COMMIT;"
        );
        self.run(["sql", &sql]);
        let count: i64 = self
            .database()
            .query_row_with(
                "SELECT COUNT(*) FROM delta WHERE rid=?1",
                (target,),
                |row| row.column::<i64>(0),
            )
            .unwrap()
            .unwrap();
        assert_eq!(count, 0, "Fossil must restore a fulltext");
    }

    fn artifact(&self, cid: &Cid) -> Vec<u8> {
        let uuid: String = cid
            .digest()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.run(["artifact", &uuid])
    }
}

fn raw(bytes: &[u8]) -> Cid {
    Blake3::of(bytes).into()
}

fn contents() -> [Vec<u8>; 3] {
    let a: Vec<u8> = (0..240)
        .flat_map(|line| {
            format!("line {line:04}: shared payload for authentic Fossil delta coverage\n")
                .into_bytes()
        })
        .collect();
    let mut b = a.clone();
    b[300..305].copy_from_slice(b"first");
    b.extend_from_slice(b"first appended tail\n");
    let mut c = b.clone();
    c[9000..9006].copy_from_slice(b"second");
    c.extend_from_slice(b"second appended tail\n");
    [a, b, c]
}

#[test]
fn native_open_rejects_unrelated_sqlite_prefixed_tables_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("unrelated.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE sqliteXpayload(value TEXT); INSERT INTO sqliteXpayload VALUES ('keep');",
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    assert!(FossilCas::open(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn reads_real_sha1_sha3_and_chained_deltas_without_modifying_repository() -> Result<(), Error> {
    let Some(repository) = Repository::create() else {
        return Ok(());
    };
    let [a, b, c] = contents();
    let (a_rid, a_cid) = repository.put("a", &a, Multicodec::SHA1);
    let (b_rid, b_cid) = repository.put("b", &b, Multicodec::SHA1);
    repository.run(["hash-policy", "sha3"]);
    let (c_rid, c_cid) = repository.put("c", &c, Multicodec::SHA3_256);
    repository.deltify(b_rid, a_rid);
    repository.deltify(c_rid, b_rid);
    let db = repository.database();
    db.execute(
        "INSERT INTO private(rid) VALUES(?1)",
        &[SqlValue::Integer(a_rid)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO shun(uuid) SELECT uuid FROM blob WHERE rid=?1",
        &[SqlValue::Integer(b_rid)],
    )
    .unwrap();
    drop(db);
    assert_eq!(repository.artifact(&a_cid), a);
    assert_eq!(repository.artifact(&b_cid), b);
    assert_eq!(repository.artifact(&c_cid), c);
    let before = std::fs::read(&repository.path).unwrap();

    let store = FossilCas::open_repository(&repository.path)?;
    for (cid, bytes) in [(a_cid, &a), (b_cid, &b), (c_cid, &c)] {
        assert!(store.has(&cid)?);
        assert_eq!(store.get(&cid)?.unwrap().as_ref(), bytes.as_slice());
        assert_eq!(store.size_unchecked(&cid)?, Some(bytes.len() as u64));
        assert_eq!(
            store.get_range_unchecked(&cid, 298, 20)?.unwrap(),
            &bytes[298..318]
        );
        assert_eq!(store.get(&raw(bytes))?, None);
    }
    let count = store.index_hash(Multicodec::BLAKE3)?;
    assert!(count >= 3);
    assert_eq!(store.index_hash(Multicodec::BLAKE3)?, 0);
    for bytes in [&a, &b, &c] {
        assert_eq!(store.get(&raw(bytes))?.unwrap().as_ref(), bytes.as_slice());
    }
    store.index_hash(Multicodec::SHA1)?;
    let legacy_alias: Cid = Cid::new(Format::SHA1, &Multicodec::SHA1.digest(&c).unwrap()).unwrap();
    assert_eq!(store.get(&legacy_alias)?.unwrap().as_ref(), c.as_slice());
    store.index_hash(Multicodec::SHA3_256)?;
    let modern_alias: Cid =
        Cid::new(Format::SHA3_256, &Multicodec::SHA3_256.digest(&a).unwrap()).unwrap();
    assert_eq!(store.get(&modern_alias)?.unwrap().as_ref(), a.as_slice());
    let write: Result<Cid, Error> = store.put("read-only repository".into());
    assert!(matches!(write, Err(Error::Unsupported { .. })));
    drop(store);
    assert_eq!(std::fs::read(&repository.path).unwrap(), before);
    let reopened = FossilCas::open_repository(&repository.path)?;
    assert_eq!(
        reopened.get(&raw(&c))?,
        None,
        "aliases are connection local"
    );
    assert_eq!(reopened.get(&c_cid)?.unwrap().as_ref(), c.as_slice());
    Ok(())
}

#[test]
fn active_repository_sees_commits_and_reads_during_fossil_representation_changes()
-> Result<(), Error> {
    let Some(repository) = Repository::create() else {
        return Ok(());
    };
    let [a, b, _] = contents();
    let (a_rid, a_cid) = repository.put("base", &a, Multicodec::SHA1);
    let journal: String = repository
        .database()
        .query_row_with("PRAGMA journal_mode=WAL", (), |row| row.column::<String>(0))
        .unwrap()
        .unwrap();
    assert_eq!(journal, "wal");
    let store = FossilCas::open_repository(&repository.path)?;
    store.index_hash(Multicodec::BLAKE3)?;
    assert_eq!(store.get(&raw(&a))?.unwrap().as_ref(), a.as_slice());

    let (b_rid, b_cid) = repository.put("later", &b, Multicodec::SHA1);
    assert_eq!(store.get(&b_cid)?.unwrap().as_ref(), b.as_slice());
    assert_eq!(store.get(&raw(&b))?, None);
    assert!(store.index_hash(Multicodec::BLAKE3)? > 0);
    assert_eq!(store.index_hash(Multicodec::BLAKE3)?, 0);

    let gate = Barrier::new(2);
    std::thread::scope(|scope| -> Result<(), Error> {
        // Dropping the sender also stops the reader if a writer assertion panics.
        let (stop, stopped) = mpsc::channel::<()>();
        let (store, gate, a, b) = (&store, &gate, &a, &b);
        let reader = scope.spawn(move || -> Result<usize, Error> {
            gate.wait();
            let mut reads = 0;
            while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                for (cid, bytes) in [(a_cid, a), (b_cid, b), (raw(b), b)] {
                    assert_eq!(store.get(&cid)?.unwrap().as_ref(), bytes.as_slice());
                    reads += 1;
                }
            }
            Ok(reads)
        });
        gate.wait();
        for _ in 0..8 {
            repository.deltify(b_rid, a_rid);
            repository.undelta(b_rid);
        }
        drop(stop);
        assert!(reader.join().unwrap()? > 0);
        Ok(())
    })?;
    assert_eq!(store.get(&b_cid)?.unwrap().as_ref(), b.as_slice());
    assert_eq!(repository.artifact(&b_cid), b);
    Ok(())
}

#[test]
fn repository_aliases_do_not_follow_reused_rids_and_can_be_refreshed() -> Result<(), Error> {
    let Some(repository) = Repository::create() else {
        return Ok(());
    };
    let [a, b, c] = contents();
    repository.put("base", &a, Multicodec::SHA1);
    let (b_rid, _) = repository.put("removed", &b, Multicodec::SHA1);
    let store = FossilCas::open_repository(&repository.path)?;
    store.index_hash(Multicodec::BLAKE3)?;
    assert_eq!(store.get(&raw(&b))?.unwrap().as_ref(), b.as_slice());

    // Rebuilding shunned artifacts is an ordinary Fossil path that deletes RIDs.
    repository
        .database()
        .execute(
            "INSERT INTO shun(uuid) SELECT uuid FROM blob WHERE rid=?1",
            &[SqlValue::Integer(b_rid)],
        )
        .unwrap();
    repository.run(["rebuild", "--quiet"]);
    let (c_rid, _) = repository.put("replacement", &c, Multicodec::SHA1);
    assert_eq!(c_rid, b_rid, "Fossil must actually reuse the removed RID");
    assert_eq!(store.get_unchecked(&raw(&b))?, None);
    assert_eq!(store.size_unchecked(&raw(&b))?, None);
    assert!(!store.has(&raw(&b))?);
    assert_eq!(store.get(&raw(&c))?, None);

    // Identical bytes can return under a different native hash policy. Reindexing
    // must replace the old alias whose UUID no longer names an available artifact.
    repository.run(["hash-policy", "sha3"]);
    let (_, restored) = repository.put("restored", &b, Multicodec::SHA3_256);
    assert_eq!(store.get(&restored)?.unwrap().as_ref(), b.as_slice());
    assert!(store.index_hash(Multicodec::BLAKE3)? > 0);
    assert_eq!(store.get(&raw(&b))?.unwrap().as_ref(), b.as_slice());
    assert_eq!(store.get(&raw(&c))?.unwrap().as_ref(), c.as_slice());
    assert_eq!(store.index_hash(Multicodec::BLAKE3)?, 0);
    Ok(())
}

#[test]
fn repository_duplicate_native_names_keep_hash_index_idempotent() -> Result<(), Error> {
    let Some(repository) = Repository::create() else {
        return Ok(());
    };
    let [a, _, _] = contents();
    let (rid, _) = repository.put("sha1", &a, Multicodec::SHA1);
    let store = FossilCas::open_repository(&repository.path)?;
    store.index_hash(Multicodec::BLAKE3)?;
    let digest = Multicodec::SHA3_256.digest(&a).unwrap();
    let uuid: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    // A repository can receive explicit artifact names from another peer.
    // Fossil's ordinary local insertion deduplicates across its two hash policies,
    // so insert the second valid name directly to exercise this case.
    repository
        .database()
        .execute(
            "INSERT INTO blob(rcvid,size,uuid,content)
             SELECT rcvid,size,?1,content FROM blob WHERE rid=?2",
            &[SqlValue::Text(&uuid), SqlValue::Integer(rid)],
        )
        .unwrap();
    let sha3 = Cid::new(Format::SHA3_256, &digest).unwrap();
    assert_eq!(repository.artifact(&sha3), a);
    assert_eq!(store.get(&sha3)?.unwrap().as_ref(), a.as_slice());
    assert_eq!(store.index_hash(Multicodec::BLAKE3)?, 0);
    assert_eq!(store.index_hash(Multicodec::BLAKE3)?, 0);
    assert_eq!(store.get(&raw(&a))?.unwrap().as_ref(), a.as_slice());
    Ok(())
}

#[test]
fn phantoms_and_their_delta_dependents_are_missing() -> Result<(), Error> {
    let Some(repository) = Repository::create() else {
        return Ok(());
    };
    let [a, b, _] = contents();
    let (a_rid, a_cid) = repository.put("base", &a, Multicodec::SHA1);
    let (b_rid, b_cid) = repository.put("dependent", &b, Multicodec::SHA1);
    repository.deltify(b_rid, a_rid);
    let db = repository.database();
    db.execute(
        "UPDATE blob SET size=-1,content=NULL WHERE rid=?1",
        &[SqlValue::Integer(a_rid)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO phantom(rid) VALUES(?1)",
        &[SqlValue::Integer(a_rid)],
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(&repository.path).unwrap();
    let store = FossilCas::open_repository(&repository.path)?;
    assert!(!store.has(&a_cid)?);
    assert_eq!(store.size_unchecked(&a_cid)?, None);
    // Metadata describes the dependent artifact even when its base is missing.
    assert!(store.has(&b_cid)?);
    assert_eq!(store.size_unchecked(&b_cid)?, Some(b.len() as u64));
    for cid in [a_cid, b_cid] {
        assert_eq!(store.get(&cid)?, None);
        assert_eq!(store.get_range_unchecked(&cid, 0, 10)?, None);
    }
    store.index_hash(Multicodec::BLAKE3)?;
    assert_eq!(store.get(&raw(&a))?, None);
    assert_eq!(store.get(&raw(&b))?, None);
    drop(store);
    assert_eq!(std::fs::read(&repository.path).unwrap(), before);
    Ok(())
}

#[test]
fn rejects_delta_cycles_and_limits_in_real_repositories() -> Result<(), Error> {
    let Some(repository) = Repository::create() else {
        return Ok(());
    };
    let [a, b, c] = contents();
    let (a_rid, _) = repository.put("base", &a, Multicodec::SHA1);
    let (b_rid, _) = repository.put("middle", &b, Multicodec::SHA1);
    let (c_rid, c_cid) = repository.put("leaf", &c, Multicodec::SHA1);
    repository.deltify(b_rid, a_rid);
    repository.deltify(c_rid, b_rid);
    let store = FossilCas::open_repository(&repository.path)?.with_limits(a.len() - 1, 128);
    assert!(matches!(store.get(&c_cid), Err(Error::Backend { .. })));
    drop(store);
    let store = FossilCas::open_repository(&repository.path)?.with_limits(64 << 20, 1);
    assert!(matches!(store.get(&c_cid), Err(Error::Backend { .. })));
    drop(store);
    repository
        .database()
        .execute(
            "INSERT INTO delta(rid,srcid) VALUES(?1,?2)",
            &[SqlValue::Integer(a_rid), SqlValue::Integer(c_rid)],
        )
        .unwrap();
    let store = FossilCas::open_repository(&repository.path)?;
    assert!(store.has(&c_cid)?);
    assert!(matches!(store.get(&c_cid), Err(Error::Backend { .. })));
    Ok(())
}
