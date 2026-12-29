//! Logical node records and checks that apply to every layout.

use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;

use crate::{Error, Layout, NodeEncoder, NodeOf};

/// Whether `cid` can name a node: nodes are named by their DRISL BLAKE3 CIDs.
pub(crate) fn names_node(cid: Cid<Bdasl>) -> bool {
    cid.format() == Format::DRISL_BLAKE3
}

/// A link to a subtree: its first key, its number of keys and its CID.
#[derive(Clone, Debug)]
pub struct Child<K = Bytes> {
    /// The child's first key.
    pub key: K,
    /// The number of entries below the child.
    pub count: u64,
    /// The CID of the child node.
    pub cid: Cid<Bdasl>,
}

/// The logical contents of one tree node.
pub enum Node<K = Bytes, V = Value> {
    /// Entries in key order.
    Leaf(Vec<(K, V)>),
    /// Links to child nodes in key order.
    Branch(Vec<Child<K>>),
}

impl<K: AsRef<[u8]>, V> Node<K, V> {
    /// Whether the decoded node obeys the rules independent of its location.
    pub(crate) fn valid(&self) -> bool {
        match self {
            Node::Leaf(entries) => entries.is_sorted_by(|a, b| a.0.as_ref() < b.0.as_ref()),
            Node::Branch(children) => {
                !children.is_empty()
                    && children.is_sorted_by(|a, b| a.key.as_ref() < b.key.as_ref())
                    && children
                        .iter()
                        .all(|child| child.count > 0 && names_node(child.cid))
                    && self.count().is_some()
            }
        }
    }

    /// The number of keys below, or `None` if it overflows.
    pub(crate) fn count(&self) -> Option<u64> {
        match self {
            Node::Leaf(entries) => Some(entries.len() as u64),
            Node::Branch(children) => children
                .iter()
                .try_fold(0u64, |sum, child| sum.checked_add(child.count)),
        }
    }
}

/// An encoded node and its CID, waiting to be stored.
pub(crate) type Block = (Cid<Bdasl>, Bytes);

/// Encode a logical node as DRISL and compute its CID.
pub(crate) fn encode<L: Layout>(
    node: &NodeOf<L>,
    encoder: &NodeEncoder<'_>,
) -> Result<Block, Error> {
    let bytes = encoder(&L::encode(node)?)?;
    // Check the encoder's actual output before hashing it, including for
    // custom encoders. We don't need a second owned copy of the node.
    Value::visit_with_profile(&bytes, DecodeProfile::Bdasl, |_, _, _| {})?;
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    Ok((cid, bytes.into()))
}

/// Decode a DRISL record and check the resulting node's structure.
pub(crate) fn decode<L: Layout>(bytes: &[u8]) -> Option<NodeOf<L>> {
    let node = L::decode(Value::decode_with_profile(bytes, DecodeProfile::Bdasl).ok()?)?;
    node.valid().then_some(node)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use covalence_cas_memory::MemoryCas;
    use covalence_lib_dasl::MAX_DEPTH;

    use super::*;
    use crate::LexiconTree;

    #[test]
    fn invalid_encoder_output_never_reaches_the_store() {
        let cas = Arc::new(MemoryCas::default());
        let mut too_deep = vec![0x81; MAX_DEPTH];
        too_deep.push(0x80);
        for bytes in [
            vec![0xa1, 0x61, b'a'],                   // missing value
            vec![0xa2, 0x61, b'a', 0, 0x61, b'a', 1], // duplicate key
            vec![0x81, 0xd8, 42, 0x41, 0],            // incomplete CID
            vec![0x18, 1],                            // non-minimal integer
            too_deep,
        ] {
            let result = LexiconTree::build_with_encoder(cas.clone(), [], &|_| Ok(bytes.clone()));
            assert!(matches!(result, Err(Error::Encode { .. })));
        }
        let result = LexiconTree::build_with_encoder(cas.clone(), [], &|node| {
            let mut bytes = node.encode()?;
            bytes.push(0xf6); // valid node followed by another value
            Ok(bytes)
        });
        assert!(matches!(result, Err(Error::Encode { .. })));
        assert!(cas.is_empty());
    }
}
