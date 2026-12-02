use std::{borrow::Cow, fs, path::Path, sync::Arc};

use covalence_cas_trait::Cas;

use crate::{CorpusManifest, Error, corpus::Ingest, invalid};

/// One file of the canonical Milawa `Proofs/` stage layout.
///
/// The upstream export reads these files in [`EVENT_STAGES`] order and
/// concatenates their events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EventStage {
    /// Stage name, which is also its `bootstrap/` and `Proofs/` directory name.
    pub name: &'static str,
    /// File name under `Proofs/`.
    pub file: &'static str,
    /// Checker level in force at the end of the stage.
    pub level: u32,
}

impl EventStage {
    /// Return whether this stage contains the SWITCH that opens its level.
    ///
    /// This holds for `level2` through `level11`. The kernel stages and
    /// `user` contain no promotion.
    pub fn opens_level(&self) -> bool {
        self.name.starts_with("level")
    }

    /// Return the level in force when the stage begins.
    pub fn entry_level(&self) -> u32 {
        self.level - u32::from(self.opens_level())
    }
}

const fn stage(name: &'static str, file: &'static str, level: u32) -> EventStage {
    EventStage { name, file, level }
}

/// The 13 stage files in the order the upstream `export.lisp` reads them.
///
/// - `utilities` and `logic` hold the Level 1 kernel history.
/// - `level2` through `level11` each end with the SWITCH that installs that
///   level's checker. Their earlier events are checked by the previous level.
/// - `user` runs entirely under the Level 11 checker.
///
/// Ten SWITCH events therefore yield eleven levels from ten `levelN` files.
pub const EVENT_STAGES: [EventStage; 13] = [
    stage("utilities", "utilities.events", 1),
    stage("logic", "logic.events", 1),
    stage("level2", "level2.events", 2),
    stage("level3", "level3.events", 3),
    stage("level4", "level4.events", 4),
    stage("level5", "level5.events", 5),
    stage("level6", "level6.events", 6),
    stage("level7", "level7.events", 7),
    stage("level8", "level8.events", 8),
    stage("level9", "level9.events", 9),
    stage("level10", "level10.events", 10),
    stage("level11", "level11.events", 11),
    stage("user", "user.events", 11),
];

/// Return the 13 stage files in upstream export order.
///
/// ```
/// use covalence_proto_milawa_corpus::canonical_event_slice_order;
///
/// let files: Vec<_> = canonical_event_slice_order().iter().map(|s| s.file).collect();
/// assert_eq!(files[..3], ["utilities.events", "logic.events", "level2.events"]);
/// assert_eq!(files[11..], ["level11.events", "user.events"]);
/// ```
pub fn canonical_event_slice_order() -> &'static [EventStage; 13] {
    &EVENT_STAGES
}

/// Classify a canonical stage name, such as `logic`, `level7` or `user`.
///
/// Returns `None` for any other name, including `level1` and `level02`.
pub fn classify_stage(name: &str) -> Option<EventStage> {
    EVENT_STAGES
        .iter()
        .copied()
        .find(|stage| stage.name == name)
}

/// Classify a `Proofs/` file name, such as `level7.events`.
///
/// ```
/// use covalence_proto_milawa_corpus::classify_event_filename;
///
/// assert_eq!(classify_event_filename("logic.events").unwrap().level, 1);
/// assert_eq!(classify_event_filename("level7.events").unwrap().level, 7);
/// assert_eq!(classify_event_filename("user.events").unwrap().level, 11);
/// assert!(classify_event_filename("primitives.events").is_none());
/// assert!(classify_event_filename("level12.events").is_none());
/// ```
pub fn classify_event_filename(file: &str) -> Option<EventStage> {
    classify_stage(file.strip_suffix(".events")?)
}

/// Return the level for a stage name or the export directory alias `level1`.
fn stage_level(name: &str) -> Option<u32> {
    match name {
        "level1" => Some(1),
        _ => classify_stage(name).map(|stage| stage.level),
    }
}

/// Return the source archive level for a `/`-separated relative path.
///
/// The path is relative to an ACL2 `books/projects/milawa` directory, its
/// `ACL2/` subdirectory, or an export directory. A leading `ACL2/` is ignored.
///
/// - `bootstrap/<stage>/…`, `Proofs/<stage>/…` and `Proofs/<stage>.events`
///   take the stage's level, so `user` is Level 11.
/// - `levels/levelN…` and `levels/.sys/levelN…` books take level N.
/// - A top-level `<stage>/…` or `<stage>.events`, including `level1`, takes
///   the stage's level.
/// - Everything else is a shared or kernel source in Level 1.
///
/// ```
/// use covalence_proto_milawa_corpus::level_for_source_path;
///
/// assert_eq!(level_for_source_path("bootstrap/logic/top.lisp"), 1);
/// assert_eq!(level_for_source_path("ACL2/bootstrap/level8/level8.lisp"), 8);
/// assert_eq!(level_for_source_path("bootstrap/user/multiply.lisp"), 11);
/// assert_eq!(level_for_source_path("Proofs/user.events"), 11);
/// assert_eq!(level_for_source_path("levels/level3-help.lisp"), 3);
/// assert_eq!(level_for_source_path("bootstrap/jitawa/export.lisp"), 1);
/// ```
pub fn level_for_source_path(path: &str) -> u32 {
    let path = path.strip_prefix("ACL2/").unwrap_or(path);
    let mut parts = path.split('/');
    let level = match (parts.next(), parts.next()) {
        (Some("bootstrap"), Some(dir)) => stage_level(dir),
        (Some("levels"), Some(file)) => {
            let file = if file == ".sys" {
                parts.next().unwrap_or("")
            } else {
                file
            };
            stage_level(file.split(['.', '@', '-']).next().unwrap_or(""))
        }
        (Some("Proofs"), Some(entry)) => {
            stage_level(entry.strip_suffix(".events").unwrap_or(entry))
        }
        (Some(top), Some(_)) => stage_level(top),
        (Some(file), None) => file.strip_suffix(".events").and_then(stage_level),
        _ => None,
    };
    level.unwrap_or(1)
}

fn ingest_each<'a>(
    cas: Arc<dyn Cas>,
    switches: &[usize],
    mut read: impl FnMut(&EventStage) -> Result<Cow<'a, str>, Error>,
) -> Result<CorpusManifest, Error> {
    let mut ingest = Ingest::new(cas, switches)?;
    for stage in &EVENT_STAGES {
        let wrap = |source| Error::Stage {
            file: stage.file,
            source: Box::new(source),
        };
        if ingest.levels() != stage.entry_level() as usize {
            return Err(wrap(invalid("stage begins at the wrong level")));
        }
        let text = read(stage).map_err(wrap)?;
        ingest.input(&text).map_err(wrap)?;
        if ingest.levels() != stage.level as usize {
            return Err(wrap(invalid(if stage.opens_level() {
                "stage must contain exactly the SWITCH that opens its level"
            } else {
                "stage must not contain a level SWITCH"
            })));
        }
    }
    ingest.finish()
}

/// Ingest the 13 stage texts, given in [`EVENT_STAGES`] order.
///
/// The root equals [`ingest_with_switches`](crate::ingest_with_switches)
/// over the texts joined by newlines. Ingestion also checks the layout:
///
/// - The kernel stages and `user` must not open a level.
/// - Each `levelN` stage must open exactly level N.
///
/// SWITCH ordinals in `switches` count from the first event of the first
/// stage. Errors from a stage are wrapped in [`Error::Stage`].
pub fn ingest_stages<S: AsRef<str>>(
    cas: Arc<dyn Cas>,
    stages: &[S; 13],
    switches: &[usize],
) -> Result<CorpusManifest, Error> {
    let mut texts = stages.iter();
    ingest_each(cas, switches, |_| {
        Ok(Cow::Borrowed(texts.next().expect("13 stages").as_ref()))
    })
}

/// Read the 13 canonical stage files from a directory and ingest them.
///
/// The directory is laid out like upstream `Proofs/`. Other files, such as
/// `primitives.events` or proof subdirectories, are ignored. Files are read
/// one at a time in [`EVENT_STAGES`] order, as in [`ingest_stages`].
///
/// Each file must hold events in the form the corpus should pin. The
/// upstream export also inlines each referenced proof file and drops
/// `FINISH` events; this function keeps events exactly as written.
pub fn ingest_stage_dir(
    cas: Arc<dyn Cas>,
    dir: &Path,
    switches: &[usize],
) -> Result<CorpusManifest, Error> {
    ingest_each(cas, switches, |stage| {
        let path = dir.join(stage.file);
        fs::read_to_string(&path)
            .map(Cow::Owned)
            .map_err(|source| Error::Io { path, source })
    })
}
