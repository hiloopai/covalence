//! Emit checked Git history and leaf occurrences for the Linux pairs pilot.
//!
//! Stock Git supplies local object bodies, not the traversal or result rows.

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    env,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_git_object::{
    Absence, Error, Kind, Lookup, Mode, Object, ObjectFormat, Objects, Oid, parse_commit,
    parse_tree, to_hex,
};
use covalence_git_query::{Answer, Limits, Reason, Scope, history, roots};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;

struct Batch {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    reads: usize,
    bytes: usize,
}

impl Batch {
    fn get(&mut self, id: &Oid) -> io::Result<Lookup> {
        self.reads += 1;
        if self.reads > 100_000 {
            return Err(io::Error::other("object read limit"));
        }
        let hex = to_hex(id);
        writeln!(self.input, "{hex}")?;
        let mut header = String::new();
        self.output.read_line(&mut header)?;
        let mut fields = header.split_ascii_whitespace();
        let invalid = || io::Error::other("unexpected cat-file response");
        if fields.next() != Some(hex.as_str()) {
            return Err(invalid());
        }
        let kind = match fields.next() {
            Some("tree") => Kind::Tree,
            Some("commit") => Kind::Commit,
            Some("missing") if fields.next().is_none() => {
                return Ok(Lookup::Absent(Absence::Missing));
            }
            _ => return Err(invalid()),
        };
        let len: usize = fields
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|len| *len <= (64 << 20) - self.bytes)
            .ok_or_else(invalid)?;
        if fields.next().is_some() {
            return Err(invalid());
        }
        let mut body = vec![0; len];
        self.output.read_exact(&mut body)?;
        let mut tail = [0];
        self.output.read_exact(&mut tail)?;
        if tail != *b"\n" {
            return Err(invalid());
        }
        self.bytes += len;
        Ok(Lookup::Found(Object::new(kind, body)))
    }
}

struct View {
    batch: RefCell<Batch>,
    child: Child,
    shallow: BTreeSet<Oid>,
}

impl View {
    fn new(repo: &str, shallow: BTreeSet<Oid>) -> io::Result<Self> {
        let mut child = Command::new("git")
            .args([
                "--no-replace-objects",
                "-C",
                repo,
                "-c",
                "protocol.allow=never",
                "cat-file",
                "--batch",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let batch = Batch {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            reads: 0,
            bytes: 0,
        };
        Ok(Self {
            batch: RefCell::new(batch),
            child,
            shallow,
        })
    }

    fn finish(mut self) -> io::Result<()> {
        drop(self.batch);
        if !self.child.wait()?.success() {
            return Err(io::Error::other("cat-file failed"));
        }
        Ok(())
    }
}

impl Objects for View {
    fn format(&self) -> ObjectFormat {
        FORMAT
    }

    fn get(&self, id: &Oid) -> Result<Lookup, Error> {
        FORMAT.expect(id)?;
        let lookup = self
            .batch
            .borrow_mut()
            .get(id)
            .map_err(|source| Error::Backend {
                source: Box::new(source),
            })?;
        match lookup {
            Lookup::Found(object) => {
                if FORMAT.hash_object_checked(object.kind, &object.content)? != *id {
                    return Err(Error::Corrupt { id: *id });
                }
                Ok(Lookup::Found(object))
            }
            Lookup::Absent(_) if self.shallow.contains(id) => Ok(Lookup::Absent(Absence::Shallow)),
            other => Ok(other),
        }
    }
}

type Entries = Arc<[(Vec<u8>, Mode, Oid)]>;

fn leaves(
    view: &View,
    cache: &mut HashMap<Oid, Entries>,
    root: Oid,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut pending = vec![(Vec::new(), Mode::TREE, root)];
    for steps in 0.. {
        let Some((path, mode, id)) = pending.pop() else {
            break;
        };
        if steps >= 200_000 || path.len() > 4096 {
            return Err(io::Error::other("leaf traversal limit"));
        }
        if !mode.is_tree() {
            writeln!(
                out,
                "leaf\t{}\t{:o}\t{}",
                hex::encode(path),
                mode.to_git().0,
                to_hex(&id)
            )?;
            continue;
        }
        let entries = if let Some(entries) = cache.get(&id) {
            entries.clone()
        } else {
            let object = view
                .get(&id)
                .map_err(io::Error::other)?
                .found()
                .filter(|o| o.kind == Kind::Tree)
                .ok_or_else(|| io::Error::other(format!("missing or non-tree {}", to_hex(&id))))?;
            let entries: Entries = parse_tree(FORMAT, &object.content)
                .map_err(io::Error::other)?
                .into_iter()
                .map(|e| (e.name.to_vec(), e.mode, e.id))
                .collect();
            cache.insert(id, entries.clone());
            entries
        };
        for (name, mode, id) in entries.iter().rev() {
            if name.is_empty()
                || name == b"."
                || name == b".."
                || name.contains(&b'/')
                || name.contains(&0)
            {
                return Err(io::Error::other("invalid tree path component"));
            }
            let mut child_path = path.clone();
            if !child_path.is_empty() {
                child_path.push(b'/');
            }
            child_path.extend(name);
            pending.push((child_path, *mode, *id));
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let repo = args.next().expect("Git repository directory");
    let ids = |s: &str| {
        s.split(',')
            .map(|id| FORMAT.from_hex(id).unwrap())
            .collect::<BTreeSet<_>>()
    };
    let tip = FORMAT.from_hex(&args.next().expect("history tip"))?;
    let input = ids(&args.next().expect("comma-separated selected commits"));
    let shallow = ids(&args.next().expect("comma-separated shallow parents"));
    assert!(args.next().is_none() && input.contains(&tip) && input.is_disjoint(&shallow));
    let view = View::new(&repo, shallow)?;
    let cas = Arc::new(MemoryCas::default());
    let limits = Limits::default();
    let Answer::Complete(roots) = roots(&view, cas.clone(), &input, limits)? else {
        return Err("incomplete commit roots".into());
    };
    let Answer::Partial { known, frontier } = history(&view, cas, &BTreeSet::from([tip]), limits)?
    else {
        return Err("expected shallow history".into());
    };
    let mut out = BufWriter::new(io::stdout().lock());
    for root in roots.rows {
        writeln!(out, "root\t{}", to_hex(&root))?;
    }
    for id in known.rows {
        writeln!(out, "history\t{}", to_hex(&id))?;
    }
    for gap in frontier {
        let (Scope::Commit(id), Reason::Absent(Absence::Shallow)) = (&gap.scope, gap.reason) else {
            return Err(format!("unexpected frontier: {gap:?}").into());
        };
        writeln!(out, "shallow\t{}", to_hex(id))?;
    }
    let mut cache = HashMap::new();
    for id in input {
        let obj = view
            .get(&id)?
            .found()
            .filter(|o| o.kind == Kind::Commit)
            .ok_or("missing commit")?;
        let commit = parse_commit(FORMAT, &obj.content)?;
        write!(out, "commit\t{}\t{}", to_hex(&id), to_hex(&commit.tree))?;
        for parent in commit.parents {
            write!(out, "\t{}", to_hex(&parent))?;
        }
        writeln!(out)?;
        leaves(&view, &mut cache, commit.tree, &mut out)?;
    }
    let batch = view.batch.borrow();
    writeln!(out, "object-reads\t{}\t{}", batch.reads, batch.bytes)?;
    drop(batch);
    out.flush()?;
    view.finish()?;
    Ok(())
}
