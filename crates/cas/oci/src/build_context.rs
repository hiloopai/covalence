use std::{
    collections::HashMap,
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path as HostPath,
    sync::{Arc, Mutex},
};

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Path, file};
use covalence_lib_cid::{Bdasl, Cid};
use regex::Regex;

use crate::{
    Error, Metadata, Projection, RecipeError,
    layer::{Inode, Node, symlink, symlink_metadata},
    rootfs::PORTABLE,
};

/// Store a directory as a CAS source tree after applying its `.dockerignore`.
///
/// Rules are rooted at the context directory. The last matching rule wins,
/// including negated rules that restore entries below an excluded directory.
/// The returned x1 root binds file bytes, symlink targets, numeric owners,
/// modes, mtimes and hardlinks. On Linux it also binds `user.*` attributes
/// on files and directories. The context root directory is implicit.
/// Keep the directory unchanged for the duration of the scan.
pub fn hash_build_context(
    cas: Arc<dyn Cas>,
    directory: &HostPath,
) -> Result<Cid<Bdasl>, RecipeError> {
    hash_build_context_with_ignore(cas, directory, &directory.join(".dockerignore"))
}

/// Store a filtered context using an explicit Docker ignore file.
///
/// Use this for a Dockerfile-specific ignore file. A missing ignore file
/// leaves the context unfiltered.
pub fn hash_build_context_with_ignore(
    cas: Arc<dyn Cas>,
    directory: &HostPath,
    ignore: &HostPath,
) -> Result<Cid<Bdasl>, RecipeError> {
    scan(cas, directory, ignore, &metadata)
}

/// Store a filtered context so that two checkouts of the same files have one
/// root.
///
/// It leaves out what differs between checkouts and what BuildKit does not
/// send: owners are 0:0 and there are no extended attributes. Times later than
/// `source_date_epoch` are set to it, as the canonical tar and BuildKit's
/// exporter do.
///
/// Ignore `.git`, which differs between clones.
pub fn hash_reproducible_build_context(
    cas: Arc<dyn Cas>,
    directory: &HostPath,
    ignore: &HostPath,
    source_date_epoch: u64,
) -> Result<Cid<Bdasl>, RecipeError> {
    let ceiling = i64::try_from(source_date_epoch).unwrap_or(i64::MAX);
    scan(cas, directory, ignore, &|_, attrs| {
        let time = (attrs.mtime(), nanos(attrs)?).min((ceiling, 0));
        let mut metadata = Metadata::implicit(mode(attrs));
        (metadata.mtime_seconds, metadata.mtime_nanos) = time;
        Ok(metadata)
    })
}

/// Reads the metadata to keep of one entry.
type Inspect<'a> = &'a dyn Fn(&HostPath, &fs::Metadata) -> Result<Metadata, RecipeError>;

fn scan(
    cas: Arc<dyn Cas>,
    directory: &HostPath,
    ignore: &HostPath,
    inspect: Inspect<'_>,
) -> Result<Cid<Bdasl>, RecipeError> {
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err(invalid("build context must be a directory"));
    }
    let rules = match fs::symlink_metadata(ignore) {
        Ok(attrs) if attrs.is_file() => rules(&fs::read_to_string(ignore)?)?,
        Ok(_) => return Err(invalid("Docker ignore file must be a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let mut projection = Projection::new(cas);
    capture(
        &mut projection,
        directory,
        &Path::root(),
        &rules,
        &mut HashMap::new(),
        inspect,
    )?;
    Ok(projection.finish()?.root())
}

fn invalid(reason: &'static str) -> RecipeError {
    RecipeError::Invalid { reason }
}

fn capture(
    projection: &mut Projection,
    directory: &HostPath,
    prefix: &Path,
    rules: &[Rule],
    links: &mut HashMap<(u64, u64), Path>,
    inspect: Inspect<'_>,
) -> Result<bool, RecipeError> {
    let mut included = false;
    for child in fs::read_dir(directory)? {
        let child = child?;
        let host = child.path();
        let path = prefix
            .join(child.file_name().as_bytes())
            .map_err(Error::from)?;
        let slash = path.to_slash();
        let text = String::from_utf8_lossy(&slash);
        let excluded = rules
            .iter()
            .rev()
            .find(|rule| {
                rule.matches(&text)
                    || text
                        .match_indices('/')
                        .any(|(cut, _)| rule.matches(&text[..cut]))
            })
            .is_some_and(|rule| !rule.include);
        let attrs = child.metadata()?;
        let kind = attrs.file_type();
        if excluded && (!kind.is_dir() || !rules.iter().any(|rule| rule.include)) {
            continue;
        }
        if path.depth() > 128 || slash.len() > 4096 {
            return Err(invalid("path exceeds x1 limits"));
        }
        let node = if kind.is_dir() {
            // A restored descendant also restores its directory path.
            if !capture(projection, &host, &path, rules, links, inspect)? && excluded {
                continue;
            }
            Node::Directory(inspect(&host, &attrs)?)
        } else if kind.is_symlink() {
            symlink(
                fs::read_link(&host)?.as_os_str().as_bytes(),
                symlink_metadata(inspect(&host, &attrs)?),
            )?
        } else if kind.is_file() {
            let inode = (attrs.dev(), attrs.ino());
            let metadata = inspect(&host, &attrs)?;
            if let Some(first) = links.get(&inode) {
                projection.hardlink(&path, first, metadata)?
            } else {
                let content = capture_file(projection, &host)?;
                if attrs.nlink() > 1 {
                    links.insert(inode, path.clone());
                }
                Node::File(Arc::new(Mutex::new(Inode { content, metadata })))
            }
        } else {
            return Err(invalid("unsupported entry in build context"));
        };
        projection.ensure_parents(&path)?;
        projection.put(path, node);
        included = true;
    }
    Ok(included)
}

fn capture_file(
    projection: &Projection,
    path: &HostPath,
) -> Result<covalence_cas_vfs::Content, RecipeError> {
    #[cfg(target_os = "linux")]
    let mut source = fs::File::from(
        rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    #[cfg(not(target_os = "linux"))]
    let mut source = fs::File::open(path)?;
    if !source.metadata()?.is_file() {
        return Err(invalid("build context file changed during capture"));
    }
    let mut writer = file::Writer::new(&**projection.cas(), PORTABLE);
    let mut buffer = [0; 32 * 1024];
    loop {
        let size = match source.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if size == 0 {
            break;
        }
        writer.write(&buffer[..size]).map_err(Error::from)?;
    }
    Ok(writer.finish().map_err(Error::from)?)
}

fn mode(attrs: &fs::Metadata) -> u16 {
    (attrs.mode() & 0o7777) as u16
}

fn nanos(attrs: &fs::Metadata) -> Result<u32, RecipeError> {
    let nanos = attrs.mtime_nsec().try_into();
    nanos.map_err(|_| invalid("invalid context mtime"))
}

fn metadata(_path: &HostPath, attrs: &fs::Metadata) -> Result<Metadata, RecipeError> {
    let mut metadata = Metadata::implicit(mode(attrs));
    metadata.uid = attrs.uid();
    metadata.gid = attrs.gid();
    metadata.mtime_seconds = attrs.mtime();
    metadata.mtime_nanos = nanos(attrs)?;
    #[cfg(target_os = "linux")]
    if !attrs.is_symlink() {
        metadata.xattrs = user_xattrs(_path)?;
    }
    Ok(metadata)
}

#[cfg(target_os = "linux")]
fn user_xattrs(
    path: &HostPath,
) -> Result<
    std::collections::BTreeMap<covalence_lib_data::Bytes, covalence_lib_data::Bytes>,
    RecipeError,
> {
    use rustix::{fs, io::Errno};
    use std::collections::BTreeMap;

    let mut attrs = BTreeMap::new();
    let mut buffer = vec![0; 65536];
    let len = match fs::llistxattr(path, buffer.as_mut_slice()) {
        Err(Errno::NOTSUP) => return Ok(attrs),
        other => other.map_err(std::io::Error::from)?,
    };
    let mut value = vec![0; 65536];
    for name in buffer[..len]
        .split(|&byte| byte == 0)
        .filter(|name| name.starts_with(b"user."))
    {
        if name.len() < 6
            || name.contains(&b'=')
            || name.contains(&b'\n')
            || std::str::from_utf8(name).is_err()
        {
            return Err(invalid(
                "build context xattr name cannot be represented in x1",
            ));
        }
        let len = fs::lgetxattr(
            path,
            std::ffi::OsStr::from_bytes(name),
            value.as_mut_slice(),
        )
        .map_err(std::io::Error::from)?;
        attrs.insert(name.to_vec().into(), value[..len].to_vec().into());
    }
    Ok(attrs)
}

struct Rule {
    pattern: Pattern,
    include: bool,
}

enum Pattern {
    Exact(String),
    Prefix(String),
    Suffix(String),
    Glob(Regex),
}

impl Rule {
    fn matches(&self, path: &str) -> bool {
        match &self.pattern {
            Pattern::Exact(exact) => path == exact,
            Pattern::Prefix(prefix) => path.starts_with(prefix),
            Pattern::Suffix(suffix) => {
                path.ends_with(suffix) || suffix.strip_prefix('/') == Some(path)
            }
            Pattern::Glob(glob) => glob.is_match(path),
        }
    }
}

fn rules(ignore: &str) -> Result<Vec<Rule>, RecipeError> {
    ignore
        .trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| {
            if line.starts_with('#') || line.trim().is_empty() {
                return None;
            }
            let line = line.trim();
            let (include, pattern) = line
                .strip_prefix('!')
                .map_or((false, line), |rest| (true, rest.trim()));
            if pattern.is_empty() {
                return Some(Err(invalid("empty negated Docker ignore rule")));
            }
            // Docker cleans slash-separated paths before interpreting the glob.
            let mut parts = Vec::new();
            for part in pattern.split('/') {
                match part {
                    "" | "." => {}
                    ".." if parts.last().is_some_and(|last| *last != "..") => {
                        parts.pop();
                    }
                    ".." if pattern.starts_with('/') => {}
                    _ => parts.push(part),
                }
            }
            if parts.is_empty() {
                return None;
            }
            Some(compile(&parts.join("/")).map(|pattern| Rule { pattern, include }))
        })
        .collect()
}

// Follow Docker's patternmatcher, including its leading double-star suffix
// and trailing double-star prefix matches.
fn compile(pattern: &str) -> Result<Pattern, RecipeError> {
    let mut expression = String::from("(?s)\\A");
    let mut chars = pattern.char_indices().peekable();
    let mut simple = Pattern::Exact(pattern.into());
    let mut regex = false;
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '*' if chars.next_if(|&(_, c)| c == '*').is_some() => {
                chars.next_if(|&(_, c)| c == '/');
                if chars.peek().is_none() {
                    if matches!(simple, Pattern::Exact(_)) && !regex {
                        simple = Pattern::Prefix(pattern[..offset].into());
                    } else {
                        expression.push_str(".*");
                        regex = true;
                    }
                } else {
                    expression.push_str("(?:.*/)?");
                    regex = true;
                }
                if offset == 0 {
                    simple = Pattern::Suffix(pattern[2..].into());
                    regex = false;
                }
            }
            '*' => {
                expression.push_str("[^/]*");
                regex = true;
            }
            '?' => {
                expression.push_str("[^/]");
                regex = true;
            }
            '[' => {
                let mut class = String::new();
                let mut closed = false;
                for (_, c) in chars.by_ref() {
                    if c == ']' && !class.ends_with('\\') {
                        closed = true;
                        break;
                    }
                    class.push(c);
                }
                if !closed || class.is_empty() {
                    return Err(invalid("invalid Docker ignore character class"));
                }
                expression.push('[');
                expression.push_str(&class);
                expression.push(']');
                regex = true;
            }
            '\\' => {
                let (_, literal) = chars
                    .next()
                    .ok_or_else(|| invalid("trailing escape in Docker ignore rule"))?;
                expression.push_str(&regex::escape(&literal.to_string()));
                regex = true;
            }
            literal => expression.push_str(&regex::escape(&literal.to_string())),
        }
    }
    if regex {
        expression.push_str("\\z");
        Regex::new(&expression)
            .map(Pattern::Glob)
            .map_err(|_| invalid("invalid Docker ignore glob"))
    } else {
        Ok(simple)
    }
}
