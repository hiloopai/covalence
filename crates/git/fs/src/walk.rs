use std::{collections::HashMap, hash::Hash};

use covalence_cas_vfs::Path;
use covalence_lib_data::Bytes;

use crate::{Error, native};

pub(crate) enum Member<Directory, Leaf> {
    Directory(Directory),
    Leaf(Leaf),
}

type Rows<Directory, Leaf> = Vec<(Bytes, Member<Directory, Leaf>)>;

enum Task<Key, Leaf> {
    Visit(Path, Key),
    Finish(Path, Key, Rows<Key, Leaf>),
}

pub(crate) fn fold<Key: Copy + Hash + Eq, Leaf, Value: Copy>(
    root: Key,
    mut read: impl FnMut(&Path, Key) -> Result<Rows<Key, Leaf>, Error>,
    mut finish: impl FnMut(&Path, Rows<Value, Leaf>) -> Result<Value, Error>,
) -> Result<Value, Error> {
    let mut done = HashMap::new();
    let mut pending = vec![Task::Visit(Path::root(), root)];
    while let Some(task) = pending.pop() {
        match task {
            Task::Visit(path, key) if !done.contains_key(&key) => {
                let rows = read(&path, key)?;
                let mut children = Vec::new();
                for (name, member) in rows.iter().rev() {
                    if let Member::Directory(child) = member {
                        children.push(Task::Visit(native(&path, path.join(name))?, *child));
                    }
                }
                pending.push(Task::Finish(path, key, rows));
                pending.extend(children);
            }
            Task::Visit(..) => {}
            Task::Finish(path, key, rows) => {
                let rows = rows
                    .into_iter()
                    .map(|(name, member)| {
                        (
                            name,
                            match member {
                                Member::Directory(child) => Member::Directory(done[&child]),
                                Member::Leaf(leaf) => Member::Leaf(leaf),
                            },
                        )
                    })
                    .collect();
                done.insert(key, finish(&path, rows)?);
            }
        }
    }
    Ok(done[&root])
}
