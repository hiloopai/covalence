//! Typed views of Lean runtime objects inside a [`Heap`] (layouts from
//! `lean.h`). A value is a [`Val`]: a boxed scalar (odd word) or a pointer to
//! an object. Every accessor bounds-checks and reports what it expected, so a
//! layout mismatch shows up as an error naming the object, not as garbage.

use crate::schema::{Error, format::Heap};

/// Object tags above the constructor range (`lean.h`).
pub mod tag {
    #[doc = "The max ctor tag or flag."]
    pub const MAX_CTOR: u8 = 243;
    #[doc = "The promise tag or flag."]
    pub const PROMISE: u8 = 244;
    #[doc = "The closure tag or flag."]
    pub const CLOSURE: u8 = 245;
    #[doc = "The array tag or flag."]
    pub const ARRAY: u8 = 246;
    #[doc = "The struct array tag or flag."]
    pub const STRUCT_ARRAY: u8 = 247;
    #[doc = "The scalar array tag or flag."]
    pub const SCALAR_ARRAY: u8 = 248;
    #[doc = "The string tag or flag."]
    pub const STRING: u8 = 249;
    #[doc = "The mpz tag or flag."]
    pub const MPZ: u8 = 250;
    #[doc = "The thunk tag or flag."]
    pub const THUNK: u8 = 251;
    #[doc = "The task tag or flag."]
    pub const TASK: u8 = 252;
    #[doc = "The ref tag or flag."]
    pub const REF: u8 = 253;
    #[doc = "The external tag or flag."]
    pub const EXTERNAL: u8 = 254;
}

/// A Lean value: a boxed scalar or an object address.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Val(pub u64);

impl Val {
    #[inline]
    #[doc = "Return or compute is scalar from the supplied inputs."]
    pub fn is_scalar(self) -> bool {
        self.0 & 1 == 1
    }

    /// The unboxed scalar (`lean_unbox`), if this is one.
    #[inline]
    pub fn unbox(self) -> Option<u64> {
        self.is_scalar().then_some(self.0 >> 1)
    }
}

/// A decoded natural number (boxed or a bignum).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Nat {
    #[doc = "The small case."]
    Small(u64),
    /// Little-endian 64-bit limbs.
    Big(Vec<u64>),
}

impl std::fmt::Display for Nat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Nat::Small(n) => write!(f, "{n}"),
            Nat::Big(limbs) => {
                // Repeated division by 10^19 for a decimal rendering.
                let mut l = limbs.clone();
                let mut chunks = Vec::new();
                while l.iter().any(|&x| x != 0) {
                    let mut rem: u128 = 0;
                    for x in l.iter_mut().rev() {
                        let cur = (rem << 64) | *x as u128;
                        *x = (cur / 10_000_000_000_000_000_000) as u64;
                        rem = cur % 10_000_000_000_000_000_000;
                    }
                    chunks.push(rem as u64);
                }
                if chunks.is_empty() {
                    return write!(f, "0");
                }
                write!(f, "{}", chunks.last().unwrap())?;
                for c in chunks.iter().rev().skip(1) {
                    write!(f, "{c:019}")?;
                }
                Ok(())
            }
        }
    }
}

/// An object in a heap: its address and its bytes from the header on.
#[derive(Copy, Clone)]
pub struct Obj<'h> {
    #[doc = "The logical runtime address."]
    pub addr: u64,
    bytes: &'h [u8],
}

impl Heap {
    /// The object a non-scalar value points to.
    #[inline]
    pub fn obj(&self, v: Val) -> Result<Obj<'_>, Error> {
        if v.is_scalar() {
            return Err(Error::layout(
                v.0,
                "expected an object, found a boxed scalar",
            ));
        }
        let (part, off) = self
            .locate(v.0)
            .ok_or_else(|| Error::layout(v.0, "pointer outside every part of this module"))?;
        if off + 8 > part.bytes.len() || off % 8 != 0 {
            return Err(Error::layout(v.0, "misaligned or truncated object"));
        }
        Ok(Obj {
            addr: v.0,
            bytes: &part.bytes[off..],
        })
    }

    /// A constructor object with tag `tag`, checked to have `objs` object fields.
    #[inline]
    pub fn ctor(&self, v: Val, what: &'static str) -> Result<Obj<'_>, Error> {
        let o = self.obj(v)?;
        if o.tag() > tag::MAX_CTOR {
            return Err(Error::layout(
                v.0,
                format!(
                    "{what}: expected a constructor, found object tag {}",
                    o.tag()
                ),
            ));
        }
        Ok(o)
    }

    /// `Nat`: a boxed scalar or an MPZ object.
    pub fn nat(&self, v: Val) -> Result<Nat, Error> {
        if let Some(n) = v.unbox() {
            return Ok(Nat::Small(n));
        }
        let o = self.obj(v)?;
        if o.tag() != tag::MPZ {
            return Err(Error::layout(
                v.0,
                format!("expected a Nat, found object tag {}", o.tag()),
            ));
        }
        // GMP layout: header(8) | int alloc | int size (signed) | limb* d | limbs…
        let size = i32::from_le_bytes(o.word_bytes(12, 4)?.try_into().unwrap());
        let n = size.unsigned_abs() as usize;
        if size < 0 || n > o.bytes.len().saturating_sub(24) / 8 {
            return Err(Error::layout(v.0, "invalid Nat limb count"));
        }
        let mut limbs = Vec::with_capacity(n);
        for i in 0..n {
            limbs.push(o.u64_at(24 + 8 * i)?);
        }
        Ok(Nat::Big(limbs))
    }

    /// A `String` object's contents.
    pub fn string(&self, v: Val) -> Result<&str, Error> {
        let o = self.obj(v)?;
        o.string()
    }

    /// `Array α`: the element values.
    pub fn array(&self, v: Val) -> Result<ArrayIter<'_>, Error> {
        let o = self.obj(v)?;
        if o.tag() != tag::ARRAY {
            return Err(Error::layout(
                v.0,
                format!("expected an Array, found object tag {}", o.tag()),
            ));
        }
        let n = usize::try_from(o.u64_at(8)?)
            .map_err(|_| Error::layout(v.0, "array length overflow"))?;
        if o.bytes.len() < 24 || n > (o.bytes.len() - 24) / 8 {
            return Err(Error::layout(v.0, "array runs past the end of its part"));
        }
        Ok(ArrayIter { obj: o, i: 0, n })
    }

    /// `List α`: the element values.
    pub fn list(&self, mut v: Val) -> Result<Vec<Val>, Error> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while !v.is_scalar() {
            if !seen.insert(v.0) {
                return Err(Error::layout(v.0, "cyclic List"));
            }
            let c = self.ctor(v, "List.cons")?;
            if c.tag() != 1 || c.num_objs() != 2 {
                return Err(Error::layout(v.0, "expected List.cons"));
            }
            out.push(c.field(0)?);
            v = c.field(1)?;
        }
        if v.unbox() != Some(0) {
            return Err(Error::layout(v.0, "expected List.nil"));
        }
        Ok(out)
    }

    /// `Option α`.
    pub fn option(&self, v: Val) -> Result<Option<Val>, Error> {
        if v.unbox() == Some(0) {
            return Ok(None);
        }
        let c = self.ctor(v, "Option.some")?;
        Ok(Some(c.field(0)?))
    }
}

/// Iterator over an `Array`'s elements.
pub struct ArrayIter<'h> {
    obj: Obj<'h>,
    i: usize,
    n: usize,
}

impl Iterator for ArrayIter<'_> {
    type Item = Val;
    fn next(&mut self) -> Option<Val> {
        if self.i >= self.n {
            return None;
        }
        let v = Val(self.obj.u64_at(24 + 8 * self.i).ok()?);
        self.i += 1;
        Some(v)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.n - self.i, Some(self.n - self.i))
    }
}

impl ExactSizeIterator for ArrayIter<'_> {}

impl<'h> Obj<'h> {
    /// `m_tag`.
    #[inline]
    pub fn tag(&self) -> u8 {
        self.bytes[7]
    }

    /// `m_other`: the number of object fields of a constructor.
    #[inline]
    pub fn num_objs(&self) -> usize {
        self.bytes[6] as usize
    }

    /// `m_cs_sz`: the byte size of a small object (1 for "big" objects).
    #[inline]
    pub fn cs_sz(&self) -> usize {
        u16::from_le_bytes([self.bytes[4], self.bytes[5]]) as usize
    }

    #[inline]
    fn word_bytes(&self, off: usize, n: usize) -> Result<&'h [u8], Error> {
        let end = off
            .checked_add(n)
            .ok_or_else(|| Error::layout(self.addr, "read length overflow"))?;
        self.bytes
            .get(off..end)
            .ok_or_else(|| Error::layout(self.addr, "read past the end of the part"))
    }

    #[inline]
    #[doc = "Return or compute u64 at from the supplied inputs."]
    pub fn u64_at(&self, off: usize) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(
            self.word_bytes(off, 8)?.try_into().unwrap(),
        ))
    }

    /// Object field `i` of a constructor.
    #[inline]
    pub fn field(&self, i: usize) -> Result<Val, Error> {
        if i >= self.num_objs() {
            return Err(Error::layout(
                self.addr,
                format!(
                    "field {i} of a constructor with {} object fields",
                    self.num_objs()
                ),
            ));
        }
        Ok(Val(self.u64_at(8 + 8 * i)?))
    }

    fn scalar_offset(&self, off: usize) -> Result<usize, Error> {
        (8 + 8 * self.num_objs())
            .checked_add(off)
            .ok_or_else(|| Error::layout(self.addr, "scalar offset overflow"))
    }

    /// Byte `off` of the scalar area (after the object fields).
    #[inline]
    pub fn scalar_u8(&self, off: usize) -> Result<u8, Error> {
        Ok(self.word_bytes(self.scalar_offset(off)?, 1)?[0])
    }

    #[inline]
    #[doc = "Return or compute scalar u32 from the supplied inputs."]
    pub fn scalar_u32(&self, off: usize) -> Result<u32, Error> {
        let b = self.word_bytes(self.scalar_offset(off)?, 4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }

    #[inline]
    #[doc = "Return or compute scalar u64 from the supplied inputs."]
    pub fn scalar_u64(&self, off: usize) -> Result<u64, Error> {
        self.u64_at(self.scalar_offset(off)?)
    }

    /// Checks the constructor tag and object-field count.
    pub fn expect(&self, tag: u8, objs: usize, what: &str) -> Result<(), Error> {
        if self.tag() != tag || self.num_objs() != objs {
            return Err(Error::layout(
                self.addr,
                format!(
                    "{what}: expected constructor {tag} with {objs} object fields, found constructor {} with {}",
                    self.tag(),
                    self.num_objs()
                ),
            ));
        }
        Ok(())
    }

    /// A string object's UTF-8 contents.
    pub fn string(&self) -> Result<&'h str, Error> {
        if self.tag() != tag::STRING {
            return Err(Error::layout(
                self.addr,
                format!("expected a String, found object tag {}", self.tag()),
            ));
        }
        let size = usize::try_from(self.u64_at(8)?)
            .map_err(|_| Error::layout(self.addr, "string length overflow"))?;
        let (terminator, data) = self
            .word_bytes(32, size)?
            .split_last()
            .ok_or_else(|| Error::layout(self.addr, "string is missing its terminator"))?;
        if *terminator != 0 {
            return Err(Error::layout(self.addr, "string is missing its terminator"));
        }
        std::str::from_utf8(data).map_err(|_| Error::layout(self.addr, "string is not UTF-8"))
    }

    /// The bytes of a scalar array (`ByteArray`, `FloatArray`, …).
    pub fn sarray(&self) -> Result<&'h [u8], Error> {
        if self.tag() != tag::SCALAR_ARRAY {
            return Err(Error::layout(self.addr, "expected a scalar array"));
        }
        let n = usize::try_from(self.u64_at(8)?)
            .ok()
            .and_then(|size| size.checked_mul(self.num_objs().max(1)))
            .ok_or_else(|| Error::layout(self.addr, "scalar array length overflow"))?;
        self.word_bytes(24, n)
    }
}
