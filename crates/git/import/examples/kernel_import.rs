//! Import one immutable, stock-Git-validated Linux pack into a new SQLite store.

use std::{env, error::Error, fs::File, path::PathBuf, sync::Arc};

use covalence_cas_sqlite::SqliteCas;
use covalence_git_import::{Importer, Index};
use covalence_git_object::{Kind, Lookup, Object, ObjectFormat, Objects, Oid, parse_tree};
use covalence_git_pack::{CachedPack, Idx, MAX_DEPTH, Pack, Resolved};

fn resolve(
    pack: &Pack<File>,
    index: &Idx<File>,
    id: &Oid,
    remaining: usize,
) -> Result<Option<Resolved>, covalence_git_pack::Error> {
    index
        .find(id)?
        .map(|offset| {
            pack.object(offset, remaining, &|base, left| {
                resolve(pack, index, base, left)
            })
        })
        .transpose()
}

fn main() -> Result<(), Box<dyn Error>> {
    let [index_path, expected, database, reader]: [String; 4] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: kernel_import PACK.idx HEAD_TREE NEW.sqlite gix|readat")?;
    let index_path = PathBuf::from(index_path);
    File::create_new(&database)?;
    let store = Arc::new(SqliteCas::open(database)?);
    let format = ObjectFormat::Sha1;
    let tree = format.from_hex(&expected)?;
    let mut import = Importer::new(store.clone(), format);
    let mut objects = 0_u64;
    let mut bytes = 0_u64;
    let mut insert = |id, object: Object| -> Result<(), Box<dyn Error>> {
        objects += 1;
        bytes += object.content.len() as u64;
        import.insert(id, object)?;
        Ok(())
    };
    match reader.as_str() {
        "gix" => {
            let pack = CachedPack::open(index_path, format)?;
            for result in pack.objects() {
                let (id, object) = result?;
                insert(id, object)?;
            }
        }
        "readat" => {
            let pack = Pack::open(File::open(index_path.with_extension("pack"))?, format)?;
            let index = Idx::open(File::open(index_path)?, format)?;
            if index.count() != pack.count() {
                return Err("pack and index counts differ".into());
            }
            for position in 0..index.count() {
                let (kind, body) =
                    pack.object(index.offset(position)?, MAX_DEPTH, &|base, left| {
                        resolve(&pack, &index, base, left)
                    })?;
                insert(index.id(position)?, Object::new(kind, body))?;
            }
        }
        _ => return Err("unknown reader".into()),
    }
    let root = import.finish()?.root();
    let reopened = Index::open(store, format, root);
    let Lookup::Found(object) = reopened.get(&tree)? else {
        return Err("HEAD tree missing".into());
    };
    if object.kind != Kind::Tree {
        return Err("HEAD tree has the wrong kind".into());
    }
    let entries = parse_tree(format, &object.content)?;
    println!(
        "objects={objects} bytes={bytes} root={root} head_tree={expected} entries={}",
        entries.len()
    );
    Ok(())
}
