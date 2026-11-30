//! POSIX modification and change times for the local journal.

use std::time::SystemTime;

use covalence_cas_vfs::{InodeTimes, Profile, Timestamp};

use crate::{Error, TimeUpdate};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Times(pub InodeTimes);

const BILLION: i64 = 1_000_000_000;

pub(crate) fn from_legacy(ns: i64) -> Timestamp {
    Timestamp::new(ns.div_euclid(BILLION), ns.rem_euclid(BILLION) as u32).unwrap()
}

pub(crate) fn legacy_ns(time: Timestamp) -> Option<i64> {
    let (s, n) = time.parts();
    if s < 0 {
        return None;
    }
    s.checked_mul(BILLION)?.checked_add(i64::from(n))
}

pub(crate) fn wall_time() -> Timestamp {
    Timestamp::from_system_time(SystemTime::now())
}

impl Times {
    pub(crate) fn created(now: Timestamp, profile: Profile) -> Result<Self, Error> {
        let mut times = Self::default().changed(now, true, profile)?;
        if profile.has_timestamps() {
            times.0.atime = times.0.ctime;
        }
        Ok(times)
    }

    /// Store wall time for x2; keep the historical monotonic rule for x1.
    pub(crate) fn changed(
        self,
        now: Timestamp,
        data: bool,
        profile: Profile,
    ) -> Result<Self, Error> {
        let overflow = || Error::Invalid {
            reason: "the inode timestamp would overflow",
        };
        let ctime = if profile.has_timestamps() {
            now
        } else {
            let floor = if data {
                self.0.ctime.max(self.0.mtime)
            } else {
                self.0.ctime
            };
            let floor = legacy_ns(floor)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(overflow)?;
            from_legacy(
                legacy_ns(now.max(Timestamp::EPOCH))
                    .unwrap_or(i64::MAX)
                    .max(floor),
            )
        };
        Ok(Self(InodeTimes {
            mtime: if data { ctime } else { self.0.mtime },
            ctime,
            ..self.0
        }))
    }

    pub(crate) fn assign(
        &mut self,
        now: Timestamp,
        atime: Option<TimeUpdate>,
        mtime: Option<TimeUpdate>,
    ) {
        let resolve = |update| match update {
            TimeUpdate::Now => now,
            TimeUpdate::Explicit(time) => time,
        };
        self.0.atime = atime.map_or(self.0.atime, resolve);
        self.0.mtime = mtime.map_or(self.0.mtime, resolve);
    }

    pub(crate) fn journal_bytes(self) -> Option<[u8; 36]> {
        if self.0.atime == Timestamp::EPOCH
            && legacy_ns(self.0.mtime).is_some()
            && legacy_ns(self.0.ctime).is_some()
        {
            return None;
        }
        Some(self.exact_bytes())
    }

    pub(crate) fn exact_bytes(self) -> [u8; 36] {
        let mut bytes = [0; 36];
        for (chunk, time) in
            bytes
                .as_chunks_mut::<12>()
                .0
                .iter_mut()
                .zip([self.0.atime, self.0.mtime, self.0.ctime])
        {
            let (s, n) = time.parts();
            chunk[..8].copy_from_slice(&s.to_le_bytes());
            chunk[8..].copy_from_slice(&n.to_le_bytes());
        }
        bytes
    }

    pub(crate) fn from_journal(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; 36] = bytes.try_into().ok()?;
        let at = |i: usize| {
            Timestamp::new(
                i64::from_le_bytes(bytes[i..i + 8].try_into().unwrap()),
                u32::from_le_bytes(bytes[i + 8..i + 12].try_into().unwrap()),
            )
        };
        Some(Self(InodeTimes {
            atime: at(0)?,
            mtime: at(12)?,
            ctime: at(24)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn portable_lean_vectors() {
        let rows: Vec<[String; 3]> = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../prototypes/cas-provider-laws/vectors/portable-inode-times.json"
        )))
        .unwrap();
        let explicit = |s, n| Some(TimeUpdate::Explicit(Timestamp::new(s, n).unwrap()));
        let now = Some(TimeUpdate::Now);
        let old = from_legacy(100);
        for ((ctime, a, m), expected) in [
            (old, None, None),
            (old, now, None),
            (old, None, now),
            (old, now, now),
            (old, explicit(i64::MIN, 17), explicit(i64::MAX, 999_999_999)),
            (old, explicit(-2, 99), explicit(4_294_967_296, 17)),
            (Timestamp::new(i64::MAX, 999_999_999).unwrap(), now, None),
        ]
        .into_iter()
        .zip(rows)
        {
            let mut t = Times(InodeTimes {
                atime: from_legacy(40),
                mtime: from_legacy(50),
                ctime,
            });
            if a.is_some() || m.is_some() {
                t = t
                    .changed(from_legacy(99), false, Profile::TIMESTAMPS)
                    .unwrap();
                t.assign(from_legacy(99), a, m);
            }
            assert_eq!(
                [t.0.atime, t.0.mtime, t.0.ctime].map(|t| {
                    let (s, n) = t.parts();
                    (i128::from(s) * 1_000_000_000 + i128::from(n)).to_string()
                }),
                expected
            );
        }
    }

    #[test]
    fn lean_vectors() {
        let vectors: Vec<Value> = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../prototypes/cas-provider-laws/vectors/inode-times.json"
        )))
        .unwrap();
        let mut times = Times::default();
        for row in vectors {
            let op = row["op"].as_str().unwrap();
            let wall = from_legacy(row["wall"].as_i64().unwrap());
            let next = match op {
                "create" => Times::created(wall, Profile::CANDIDATE),
                "write" | "truncate" | "parent-edit" => {
                    times.changed(wall, true, Profile::CANDIDATE)
                }
                "chmod" | "same-mode-dir-chmod" | "same-owner-chown" | "rename" | "unlink" => {
                    times.changed(wall, false, Profile::CANDIDATE)
                }
                "stat" | "empty-write" | "same-name-rename" | "unsupported-link"
                | "failed-edit" => Ok(times),
                _ => panic!("unknown operation {op}"),
            };
            assert_eq!(next.is_ok(), row["ok"].as_bool().unwrap(), "{op}");
            times = next.unwrap_or(times);
            assert_eq!(legacy_ns(times.0.mtime), row["mtime"].as_i64(), "{op}");
            assert_eq!(legacy_ns(times.0.ctime), row["ctime"].as_i64(), "{op}");
        }
    }
}
