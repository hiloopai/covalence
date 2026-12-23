//! Linked results and inputs, and the names they are staged under.

pub use covalence_lib_process::RelativeName;
use std::collections::BTreeMap;

use covalence_cas_client::record::require;
use covalence_cas_trait::Get;
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{ContentRef, Error, ItemRef, Record, SchemaRef, invalid};

/// Data together with the schema that says how to read it.
///
/// Files, reports and links to other systems all have this shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Item {
    /// The schema of the data.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub schema: SchemaRef,
    /// The data.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub data: ContentRef,
}

impl Record for Item {
    type Ref = ItemRef;
    const NAME: &'static str = "item";
}

/// Items to stage in a workspace, each under its own name.
///
/// The list is encoded in byte order of the names, so the same items have
/// the same encoding whatever order they were added in. No name repeats, and
/// none is a directory of another.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    try_from = "Vec<Attachment>",
    into = "Vec<Attachment>"
)]
pub struct Attachments(BTreeMap<RelativeName, ItemRef>);

impl Attachments {
    /// Check the names against each other.
    pub fn new(items: impl IntoIterator<Item = (RelativeName, ItemRef)>) -> Result<Self, Error> {
        let mut attachments = BTreeMap::new();
        for (name, item) in items {
            if attachments.insert(name, item).is_some() {
                return Err(invalid("attachments", "duplicate name"));
            }
        }
        let inside_another = |name: &RelativeName| {
            name.as_str()
                .match_indices('/')
                .any(|(end, _)| attachments.contains_key(&name.as_str()[..end]))
        };
        if attachments.keys().any(inside_another) {
            return Err(invalid("attachments", "a name is a directory of another"));
        }
        Ok(Self(attachments))
    }

    /// The names and items, in byte order of the names.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&RelativeName, ItemRef)> {
        self.0.iter().map(|(name, item)| (name, *item))
    }

    /// Whether there are no items.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
struct Attachment {
    #[cfg_attr(feature = "typescript", tsify(type = "string"))]
    name: RelativeName,
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    item: ItemRef,
}

impl TryFrom<Vec<Attachment>> for Attachments {
    type Error = Error;
    fn try_from(rows: Vec<Attachment>) -> Result<Self, Error> {
        Self::new(rows.into_iter().map(|a| (a.name, a.item)))
    }
}

impl From<Attachments> for Vec<Attachment> {
    fn from(items: Attachments) -> Self {
        items
            .0
            .into_iter()
            .map(|(name, item)| Attachment { name, item })
            .collect()
    }
}

/// Read each item and require its schema and data to be stored.
pub fn require_items(store: &(impl Get + ?Sized), attachments: &Attachments) -> Result<(), Error> {
    for (_, id) in attachments.iter() {
        let item = Item::load(store, id)?;
        require(store, "schema", item.schema)?;
        require(store, "item data", item.data)?;
    }
    Ok(())
}
