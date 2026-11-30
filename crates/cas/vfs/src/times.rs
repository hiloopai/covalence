//! Canonical signed POSIX times.

use covalence_lib_dasl::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{Entry, EntrySnafu, Error, Profile};

/// Seconds and normalized nanoseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    seconds: i64,
    nanos: u32,
}

impl Timestamp {
    /// The Unix epoch.
    pub const EPOCH: Self = Self {
        seconds: 0,
        nanos: 0,
    };

    /// Construct a timestamp, rejecting nanoseconds outside `0..1_000_000_000`.
    pub const fn new(seconds: i64, nanos: u32) -> Option<Self> {
        if nanos < 1_000_000_000 {
            Some(Self { seconds, nanos })
        } else {
            None
        }
    }

    /// The POSIX whole second and the fraction measured forward from it.
    pub const fn parts(self) -> (i64, u32) {
        (self.seconds, self.nanos)
    }

    /// Convert from a system timestamp, clamping outside the signed seconds range.
    pub fn from_system_time(time: SystemTime) -> Self {
        let (seconds, nanos) = match time.duration_since(UNIX_EPOCH) {
            Ok(d) => (i128::from(d.as_secs()), d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                let n = d.subsec_nanos();
                (
                    -i128::from(d.as_secs()) - i128::from(n != 0),
                    (1_000_000_000 - n) % 1_000_000_000,
                )
            }
        };
        match i64::try_from(seconds) {
            Ok(seconds) => Self { seconds, nanos },
            Err(_) if seconds < 0 => Self {
                seconds: i64::MIN,
                nanos: 0,
            },
            Err(_) => Self {
                seconds: i64::MAX,
                nanos: 999_999_999,
            },
        }
    }

    /// Convert to a system timestamp if the host's time representation permits it.
    pub fn to_system_time(self) -> Option<SystemTime> {
        let (s, n) = self.parts();
        if s >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(s as u64, n))
        } else if n == 0 {
            UNIX_EPOCH.checked_sub(Duration::new(s.unsigned_abs(), 0))
        } else {
            UNIX_EPOCH.checked_sub(Duration::new(s.unsigned_abs() - 1, 1_000_000_000 - n))
        }
    }
}

/// The three inode times recorded by the timestamp profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct InodeTimes {
    /// Last access time as explicitly set by the client.
    pub atime: Timestamp,
    /// Last data modification or explicitly assigned modification time.
    pub mtime: Timestamp,
    /// Last inode change time, set by the workspace.
    pub ctime: Timestamp,
}

/// A directory's times live at its unnameable empty key, including at the root.
pub(crate) const DIR_TIMES_KEY: &[u8] = b"";
const TIMED_ENTRY: i64 = 4;
const DIR_TIMES: i64 = 5;
const WORKER_ENTRY: i64 = 6;
const WORKER_DIR: i64 = 7;
const DIR_TIMES_32K: i64 = 8;

/// Portable attributes inline on a leaf, or at the empty key of a directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InodeMetadata {
    /// Access, modification and change times; epoch under the source profile.
    pub times: InodeTimes,
    /// Nine Linux permission bits; absent for older profiles and directory links.
    pub mode: Option<u16>,
}

impl InodeMetadata {
    pub(crate) fn directory(profile: Profile, times: InodeTimes) -> Self {
        Self {
            times,
            mode: profile.has_modes().then_some(0o755),
        }
    }

    pub(crate) fn leaf(profile: Profile, entry: &Entry, times: InodeTimes) -> Self {
        let mode = if profile.has_modes() {
            match entry {
                Entry::Directory { .. } => None,
                Entry::File { executable, .. } => Some(if *executable { 0o755 } else { 0o644 }),
                Entry::Symlink { .. } => Some(0o777),
            }
        } else {
            None
        };
        Self { times, mode }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stored {
    Entry(Entry, InodeMetadata),
    DirectoryTimes(InodeMetadata),
}

impl Stored {
    pub(crate) fn from_value(
        profile: Profile,
        metadata_key: bool,
        value: &Value,
    ) -> Result<Self, Error> {
        let malformed = || {
            EntrySnafu {
                reason: "invalid inode metadata record",
            }
            .build()
        };
        if let Value::List(items) = value
            && profile.has_timestamps()
        {
            match items.as_slice() {
                [Value::Integer(WORKER_DIR), Value::Integer(mode), times]
                    if metadata_key && profile.has_modes() =>
                {
                    let record = Self::DirectoryTimes(InodeMetadata {
                        times: InodeTimes::decode(times).ok_or_else(malformed)?,
                        mode: Some((*mode).try_into().map_err(|_| malformed())?),
                    });
                    record.check(profile, true)?;
                    return Ok(record);
                }
                [
                    Value::Integer(WORKER_ENTRY),
                    entry,
                    Value::Integer(mode),
                    times,
                ] if !metadata_key && profile.has_modes() => {
                    let record = Self::Entry(
                        Entry::from_value(profile, entry)?,
                        InodeMetadata {
                            times: InodeTimes::decode(times).ok_or_else(malformed)?,
                            mode: Some((*mode).try_into().map_err(|_| malformed())?),
                        },
                    );
                    record.check(profile, false)?;
                    return Ok(record);
                }
                [Value::Integer(tag), times]
                    if metadata_key
                        && !profile.has_modes()
                        && *tag == directory_times_tag(profile) =>
                {
                    return Ok(Self::DirectoryTimes(InodeMetadata {
                        times: InodeTimes::decode(times).ok_or_else(malformed)?,
                        mode: None,
                    }));
                }
                [Value::Integer(TIMED_ENTRY), entry, times]
                    if !metadata_key && !profile.has_modes() =>
                {
                    let entry = Entry::from_value(profile, entry)?;
                    let times = InodeTimes::decode(times).ok_or_else(malformed)?;
                    if entry.is_directory() || times == InodeTimes::default() {
                        return Err(malformed());
                    }
                    return Ok(Self::Entry(entry, InodeMetadata { times, mode: None }));
                }
                _ => {}
            }
        }
        if metadata_key {
            return Err(malformed());
        }
        let record = Self::Entry(Entry::from_value(profile, value)?, InodeMetadata::default());
        record.check(profile, false)?;
        Ok(record)
    }

    pub(crate) fn check(&self, profile: Profile, metadata_key: bool) -> Result<(), Error> {
        match self {
            Self::DirectoryTimes(m)
                if profile.has_timestamps()
                    && metadata_key
                    && m.mode.is_some() == profile.has_modes()
                    && m.mode.is_none_or(|p| p <= 0o777) =>
            {
                Ok(())
            }
            Self::Entry(entry, m)
                if !metadata_key
                    && (m.times == InodeTimes::default()
                        || (profile.has_timestamps() && !entry.is_directory()))
                    && (m.mode.is_some() == (profile.has_modes() && !entry.is_directory()))
                    && m.mode.is_none_or(|p| {
                        p <= 0o777
                            && match entry {
                                Entry::File { executable, .. } => *executable == (p & 0o100 != 0),
                                Entry::Symlink { .. } => p == 0o777,
                                Entry::Directory { .. } => false,
                            }
                    }) =>
            {
                entry.check(profile)
            }
            _ => EntrySnafu {
                reason: "timestamps do not belong at this key or in this profile",
            }
            .fail(),
        }
    }

    pub(crate) fn to_value(&self, profile: Profile) -> Value {
        match self {
            Self::DirectoryTimes(InodeMetadata {
                times,
                mode: Some(p),
            }) => Value::List(vec![
                Value::Integer(WORKER_DIR),
                Value::Integer((*p).into()),
                times.encode(),
            ]),
            Self::Entry(
                entry,
                InodeMetadata {
                    times,
                    mode: Some(p),
                },
            ) => Value::List(vec![
                Value::Integer(WORKER_ENTRY),
                entry.to_value(),
                Value::Integer((*p).into()),
                times.encode(),
            ]),
            Self::DirectoryTimes(m) => Value::List(vec![
                Value::Integer(directory_times_tag(profile)),
                m.times.encode(),
            ]),
            Self::Entry(entry, m) if m.times == InodeTimes::default() => entry.to_value(),
            Self::Entry(entry, m) => Value::List(vec![
                Value::Integer(TIMED_ENTRY),
                entry.to_value(),
                m.times.encode(),
            ]),
        }
    }
}

// Bind directory identity to the profile even when every file fits in one leaf.
fn directory_times_tag(profile: Profile) -> i64 {
    if profile == Profile::TIMESTAMPS_32K {
        DIR_TIMES_32K
    } else {
        DIR_TIMES
    }
}

impl InodeTimes {
    fn encode(self) -> Value {
        Value::List(
            [self.atime, self.mtime, self.ctime]
                .into_iter()
                .flat_map(|t| {
                    let (s, n) = t.parts();
                    [Value::Integer(s), Value::Integer(i64::from(n))]
                })
                .collect(),
        )
    }

    fn decode(value: &Value) -> Option<Self> {
        let Value::List(items) = value else {
            return None;
        };
        let [
            Value::Integer(a),
            Value::Integer(an),
            Value::Integer(m),
            Value::Integer(mn),
            Value::Integer(c),
            Value::Integer(cn),
        ] = items.as_slice()
        else {
            return None;
        };
        let time = |s, n| Timestamp::new(s, u32::try_from(n).ok()?);
        Some(Self {
            atime: time(*a, *an)?,
            mtime: time(*m, *mn)?,
            ctime: time(*c, *cn)?,
        })
    }
}
