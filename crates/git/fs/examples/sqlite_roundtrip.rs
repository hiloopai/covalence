//! Measure a Git projection and its exact reconstruction in separate processes.
//!
//! `project NEW_DB ORIGINAL_TREE_HEX` consumes one stock `git cat-file --batch
//! --batch-all-objects --unordered` stream on stdin. It keeps the verified objects,
//! not a second copy of the batch output. Use a shallow repository to bound the input.
//! `export DB NATIVE_ROOT ORIGINAL_TREE_HEX` needs only the closed database and IDs.
//! Both phases use the candidate filesystem profile and report timings in seconds.

use std::{
    env, fs,
    io::{self, BufRead, Read},
    time::Instant,
};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Profile, Tree};
use covalence_git_fs::{export, project};
use covalence_git_object::{Kind, MemoryObjects, ObjectFormat, Objects, Oid, to_hex};
use covalence_lib_error::BoxError;

fn original(hex: &str) -> Result<Oid, BoxError> {
    let format = match hex.len() {
        40 => ObjectFormat::Sha1,
        64 => ObjectFormat::Sha256,
        _ => return Err("expected a full Git tree OID".into()),
    };
    Ok(format.from_hex(hex)?)
}

fn read_batch(mut input: impl BufRead, format: ObjectFormat) -> Result<MemoryObjects, BoxError> {
    let mut store = MemoryObjects::new(format);
    let mut header = String::new();
    while input.read_line(&mut header)? != 0 {
        let mut fields = header.split_ascii_whitespace();
        let id = format.from_hex(fields.next().ok_or("missing OID")?)?;
        let kind = Kind::from_name(fields.next().ok_or("missing kind")?.as_bytes())?;
        let size: u64 = fields.next().ok_or("missing size")?.parse()?;
        if fields.next().is_some() {
            return Err("unexpected batch header field".into());
        }
        let mut content = Vec::new();
        (&mut input).take(size).read_to_end(&mut content)?;
        let mut newline = [0];
        input.read_exact(&mut newline)?;
        if content.len() as u64 != size || newline != *b"\n" {
            return Err("malformed batch object".into());
        }
        store.insert_claimed(id, kind, content.into())?;
        header.clear();
    }
    Ok(store)
}

fn main() -> Result<(), BoxError> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [action, db, hex] if action == "project" => {
            let id = original(hex)?;
            fs::File::create_new(db)?;
            let start = Instant::now();
            let objects = read_batch(io::stdin().lock(), ObjectFormat::of(&id))?;
            println!("batch_seconds={:.6}", start.elapsed().as_secs_f64());
            println!("batch_objects={}", objects.len());
            let start = Instant::now();
            let tree = project(
                &objects,
                id,
                SqliteCas::open(db)?.into_dyn(),
                Profile::CANDIDATE,
            )?;
            let native = tree.root();
            drop(tree);
            println!("project_seconds={:.6}", start.elapsed().as_secs_f64());
            println!("native_root={native}");
            println!("profile={}", Profile::CANDIDATE);
            println!("sqlite_bytes={}", fs::metadata(db)?.len());
        }
        [action, db, native, hex] if action == "export" => {
            let id = original(hex)?;
            fs::metadata(db)?;
            let start = Instant::now();
            let tree = Tree::open(
                SqliteCas::open(db)?.into_dyn(),
                Profile::CANDIDATE,
                native.parse()?,
            );
            let objects = export(&tree, id)?;
            let root = objects.get(&id)?.found().ok_or("missing exported root")?;
            if root.kind != Kind::Tree {
                return Err("not an exported tree".into());
            }
            let verified = objects
                .format()
                .hash_object_checked(root.kind, &root.content)?;
            if verified != id {
                return Err("exported root mismatch".into());
            }
            println!("export_seconds={:.6}", start.elapsed().as_secs_f64());
            println!("export_objects={}", objects.len());
            println!("verified_oid={}", to_hex(&verified));
        }
        _ => {
            return Err(
                "use: project NEW_DB ORIGINAL_TREE_HEX | export DB NATIVE_ROOT ORIGINAL_TREE_HEX"
                    .into(),
            );
        }
    }
    Ok(())
}
