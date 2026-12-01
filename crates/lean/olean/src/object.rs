use crate::{Error, Layout, Olean, invalid};

/// A serialized Lean reference, never a native pointer that Rust dereferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reference {
    /// An immediate Lean scalar, with its low tag bit removed.
    Scalar(u64),
    /// A logical address, possibly in an earlier part of a split module.
    Address(u64),
}

impl Reference {
    fn decode(word: u64) -> Self {
        if word & 1 == 1 {
            Self::Scalar(word >> 1)
        } else {
            Self::Address(word)
        }
    }
}

/// A bounded view of one object in a little-endian 64-bit compacted region.
///
/// This exposes common runtime layouts, not the version-specific meaning of
/// `ModuleData`, declarations, expressions, or extension entries.
#[derive(Clone, Copy, Debug)]
pub enum Object<'a> {
    /// An immediate value without a heap object.
    Scalar(u64),
    /// A constructor and its serialized pointer fields; scalar fields are not decoded.
    Constructor {
        /// Constructor tag, whose meaning depends on its Lean type.
        tag: u8,
        /// Little-endian serialized reference words, eight bytes each.
        fields: &'a [u8],
    },
    /// An array of serialized reference words, eight bytes each.
    Array(&'a [u8]),
    /// A UTF-8 string, excluding its NUL terminator.
    String(&'a str),
    /// Another runtime tag, left opaque by this reader.
    Opaque {
        /// The runtime object tag.
        tag: u8,
    },
}

impl Object<'_> {
    /// Pointer fields of a constructor or array, decoded without following them.
    ///
    /// Empty for scalar, string and opaque objects.
    pub fn references(&self) -> impl ExactSizeIterator<Item = Reference> + '_ {
        let bytes = match self {
            Self::Constructor { fields, .. } | Self::Array(fields) => *fields,
            _ => &[],
        };
        bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|word| Reference::decode(u64::from_le_bytes(*word)))
    }
}

impl Olean {
    /// Decode the compacted region's root reference word.
    pub fn root(&self) -> Result<Reference, Error> {
        Ok(Reference::decode(
            self.header.layout.word(&self.bytes, self.header.size)?,
        ))
    }

    /// Inspect one reference without following its children or executing Lean code.
    ///
    /// Supports little-endian 64-bit layouts as observed in Lean 4.19.0 and
    /// 4.35.0-rc4. Bounds checks do not prove a reference points to an object
    /// boundary. References into other parts must be resolved by the caller
    /// against those parts. Other runtime layouts are rejected.
    pub fn object(&self, reference: Reference) -> Result<Object<'_>, Error> {
        if self.header.layout != Layout::Little64 {
            return Err(invalid(
                "object inspection requires little-endian 64-bit layout",
            ));
        }
        let address = match reference {
            Reference::Scalar(value) => return Ok(Object::Scalar(value)),
            Reference::Address(address) => address,
        };
        let offset = address
            .checked_sub(self.header.base_address)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(invalid("reference outside this region"))?;
        if offset < self.header.size + 8 || offset % 8 != 0 {
            return Err(invalid("reference outside object area or unaligned"));
        }
        let bytes = self
            .bytes
            .get(offset..)
            .ok_or(invalid("reference outside this region"))?;
        let header = bytes.get(..8).ok_or(invalid("truncated object header"))?;
        let tag = header[7];
        let word = |offset| Layout::Little64.word(bytes, offset);
        let range = |offset: usize, len: usize| -> Result<&[u8], Error> {
            bytes
                .get(
                    offset
                        ..offset
                            .checked_add(len)
                            .ok_or(invalid("object length overflow"))?,
                )
                .ok_or(invalid("truncated object"))
        };
        match tag {
            0..=243 => Ok(Object::Constructor {
                tag,
                fields: range(8, usize::from(header[6]) * 8)?,
            }),
            246 => {
                let len =
                    usize::try_from(word(8)?).map_err(|_| invalid("array length overflow"))?;
                if word(8)? > word(16)? {
                    return Err(invalid("array length exceeds capacity"));
                }
                Ok(Object::Array(range(
                    24,
                    len.checked_mul(8).ok_or(invalid("array length overflow"))?,
                )?))
            }
            249 => {
                let len =
                    usize::try_from(word(8)?).map_err(|_| invalid("string length overflow"))?;
                if len == 0 || word(8)? > word(16)? {
                    return Err(invalid("invalid string size"));
                }
                let text = range(32, len)?;
                if text[len - 1] != 0 {
                    return Err(invalid("missing string terminator"));
                }
                Ok(Object::String(
                    std::str::from_utf8(&text[..len - 1])
                        .map_err(|_| invalid("non-UTF-8 string"))?,
                ))
            }
            tag => Ok(Object::Opaque { tag }),
        }
    }
}
