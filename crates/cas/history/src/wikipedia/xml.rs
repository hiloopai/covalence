//! Stream pages and revisions from a complete export-0.11 part.

use std::io::{BufReader, Read};

use bzip2::bufread::MultiBzDecoder;
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use quick_xml::{
    NsReader, XmlVersion,
    escape::resolve_xml_entity,
    events::{BytesStart, Event},
    name::{NamespaceResolver, ResolveResult},
};
use xmlparser::XmlCharExt;

use super::{Text, Wikipedia, revision_key};
use crate::{Result, invalid, timestamp};

#[derive(Default)]
pub(super) struct Index {
    pub rows: Vec<(Bytes, Value)>,
    pub pages: u64,
    pub revisions: u64,
}

enum Element {
    Root,
    Page(i64),
    Revision(i64),
    PageId,
    Id,
    Parent,
    Stamp,
    Text { deleted: bool, stub: bool },
    Other,
}

impl Element {
    fn field(&self) -> bool {
        matches!(
            self,
            Self::PageId | Self::Id | Self::Parent | Self::Stamp | Self::Text { .. }
        )
    }

    fn open(
        parent: Option<&Self>,
        tag: &BytesStart<'_>,
        ns: &NamespaceResolver,
        offset: i64,
    ) -> Result<Self> {
        check_name(tag.name().into_inner())?;
        let (namespace, name) = ns.resolve_element(tag.name());
        if !matches!(namespace, ResolveResult::Bound(n) if n.into_inner() == Wikipedia::INPUT_SCHEMA)
            || parent.is_some_and(Self::field)
        {
            return Err(invalid("unexpected Wikipedia element"));
        }
        let mut attrs = std::collections::BTreeMap::new();
        for attr in tag.attributes() {
            let attr = attr.map_err(invalid)?;
            let key = attr.key.into_inner();
            check_name(key)?;
            if matches!(ns.resolve_attribute(attr.key).0, ResolveResult::Unknown(_))
                || attr.value.contains('<')
            {
                return Err(invalid("invalid XML attribute"));
            }
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(invalid)?;
            check_chars(&value)?;
            attrs.insert(key, value);
        }
        Ok(match (parent, name.into_inner()) {
            (None, "mediawiki") if attrs.get("version").is_some_and(|v| v == "0.11") => Self::Root,
            (None, _) => return Err(invalid("expected export-0.11")),
            (Some(Self::Root), "page") => Self::Page(offset),
            (Some(Self::Page(_)), "revision") => Self::Revision(offset),
            (Some(Self::Page(_)), "id") => Self::PageId,
            (Some(Self::Revision(_)), "id") => Self::Id,
            (Some(Self::Revision(_)), "parentid") => Self::Parent,
            (Some(Self::Revision(_)), "timestamp") => Self::Stamp,
            (Some(Self::Revision(_)), "content" | "slots") => {
                return Err(invalid("additional content slots outside v1 translation"));
            }
            (Some(Self::Revision(_)), "text") => {
                let deleted = attrs.contains_key("deleted");
                let size = attrs
                    .get("bytes")
                    .filter(|_| !deleted)
                    .map(|s| s.trim().parse::<i64>())
                    .transpose()
                    .map_err(invalid)?;
                // A declared length describes the upstream bytes before XML normalization.
                let stub = attrs.contains_key("location")
                    || size.unwrap_or(0) > 0
                    || (attrs.contains_key("id") && size != Some(0));
                Self::Text { deleted, stub }
            }
            _ => Self::Other,
        })
    }
}

fn check_name(name: &str) -> Result<()> {
    let mut stream = xmlparser::Stream::from(name);
    let _ = stream.consume_qname().map_err(invalid)?;
    if !stream.at_end() || name.starts_with(':') {
        return Err(invalid("invalid XML name"));
    }
    Ok(())
}

fn check_chars(text: &str) -> Result<()> {
    if !text.chars().all(|c| c.is_xml_char()) {
        return Err(invalid("invalid XML character"));
    }
    Ok(())
}

fn id(text: &str) -> Result<u64> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("invalid numeric ID"));
    }
    Ok(text.parse::<i64>().map_err(invalid)? as u64)
}

fn once<T>(slot: &mut Option<T>, value: T) -> Result<()> {
    if slot.replace(value).is_some() {
        return Err(invalid("duplicate page or revision field"));
    }
    Ok(())
}

#[derive(Default)]
struct Revision {
    id: Option<u64>,
    parent: Option<u64>,
    stamp: Option<String>,
    text: Option<Text>,
}

pub(super) fn project(
    data: &[u8],
    mut store: impl FnMut(u64, u64, Option<u64>, &str, Text) -> Result<Value>,
) -> Result<Index> {
    // NsReader strips an initial BOM without counting it. It may span members.
    let mut source = MultiBzDecoder::new(data);
    let mut prefix = [0; 3];
    source
        .read_exact(&mut prefix)
        .map_err(|e| invalid(format!("incomplete bzip2 part: {e}")))?;
    let bom = if prefix == *b"\xef\xbb\xbf" { 3 } else { 0 };
    let mut xml = NsReader::from_reader(BufReader::new(prefix.as_slice().chain(source)));
    xml.config_mut().enable_all_checks(true);
    xml.config_mut().expand_empty_elements = true;

    let mut index = Index::default();
    let mut path = Vec::new();
    let mut page = None;
    let mut timeline = Vec::new();
    let mut revision = Revision::default();
    let mut field = String::new();
    let mut complete = false;
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let start = xml.buffer_position();
        let event = xml
            .read_event_into(&mut buffer)
            .map_err(|e| invalid(format!("invalid bzip2 or XML stream: {e}")))?;
        check_chars(&event)?;
        let capturing = path.last().is_some_and(Element::field);
        match event {
            Event::Start(tag) if !complete => {
                let offset = i64::try_from(start + bom).map_err(invalid)?;
                path.push(Element::open(path.last(), &tag, xml.resolver(), offset)?);
            }
            Event::End(_) => {
                match path
                    .pop()
                    .ok_or_else(|| invalid("unexpected XML end tag"))?
                {
                    Element::Root => complete = true,
                    Element::PageId => once(&mut page, id(&field)?)?,
                    Element::Id => once(&mut revision.id, id(&field)?)?,
                    Element::Parent => once(&mut revision.parent, id(&field)?)?,
                    Element::Stamp => {
                        timestamp(&field)?;
                        once(&mut revision.stamp, std::mem::take(&mut field))?;
                    }
                    Element::Text { deleted, stub } => {
                        let text = if deleted {
                            Text::Suppressed
                        } else if stub && field.is_empty() {
                            Text::Absent
                        } else {
                            Text::Present(std::mem::take(&mut field).into())
                        };
                        once(&mut revision.text, text)?;
                    }
                    Element::Revision(offset) => {
                        let page = page.ok_or_else(|| invalid("revision before page ID"))?;
                        let rev = std::mem::take(&mut revision);
                        let rid = rev.id.ok_or_else(|| invalid("missing revision ID"))?;
                        let stamp = rev.stamp.ok_or_else(|| invalid("missing timestamp"))?;
                        let text = store(
                            page,
                            rid,
                            rev.parent,
                            &stamp,
                            rev.text.unwrap_or(Text::Absent),
                        )?;
                        let row = Value::List(vec![
                            rev.parent.map_or(Value::Null, |p| Value::Integer(p as i64)),
                            Value::String(stamp.clone()),
                            Value::Integer(offset),
                            text,
                        ]);
                        index
                            .rows
                            .push((Bytes::copy_from_slice(&revision_key(page, rid)), row));
                        timeline.push((stamp, rid));
                        index.revisions += 1;
                    }
                    Element::Page(offset) => {
                        let page = page.take().ok_or_else(|| invalid("missing page ID"))?;
                        timeline.sort_unstable();
                        let entries = timeline
                            .drain(..)
                            .map(|(ts, rid)| {
                                Value::List(vec![Value::String(ts), Value::Integer(rid as i64)])
                            })
                            .collect();
                        let row = Value::List(vec![Value::Integer(offset), Value::List(entries)]);
                        index
                            .rows
                            .push((Bytes::copy_from_slice(&page.to_be_bytes()), row));
                        index.pages += 1;
                    }
                    Element::Other => {}
                }
                field.clear();
            }
            Event::Text(t) => {
                if t.contains("]]>") || (path.is_empty() && !t.trim_ascii().is_empty()) {
                    return Err(invalid("unexpected XML text"));
                }
                if capturing {
                    field.push_str(&t.xml10_content());
                }
            }
            Event::CData(t) if !path.is_empty() => {
                if capturing {
                    field.push_str(&t.xml10_content());
                }
            }
            Event::GeneralRef(r) if !path.is_empty() => {
                let c = r
                    .resolve_char_ref()
                    .map_err(invalid)?
                    .or_else(|| resolve_xml_entity(&r)?.chars().next())
                    .filter(|c| c.is_xml_char())
                    .ok_or_else(|| invalid("invalid XML reference"))?;
                if capturing {
                    field.push(c);
                }
            }
            Event::Decl(d) if start == 0 => {
                d.xml_version().map_err(invalid)?;
                if let Some(encoding) = d.encoding().transpose().map_err(invalid)?
                    && !encoding.eq_ignore_ascii_case("utf-8")
                {
                    return Err(invalid("expected UTF-8 Wikipedia XML"));
                }
            }
            Event::PI(p) if !p.target().eq_ignore_ascii_case("xml") => check_name(p.target())?,
            Event::Comment(_) => {}
            Event::DocType(_) => return Err(invalid("DOCTYPE is outside export-0.11")),
            Event::Eof if complete => return Ok(index),
            _ => return Err(invalid("expected one complete XML document")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(xml: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bzip2::bufread::BzEncoder::new(xml, bzip2::Compression::fast())
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    #[test]
    fn member_boundaries_preserve_xml_byte_offsets_and_text() {
        let xml = format!(
            "\u{feff}<mediawiki xmlns='{}' version='0.11'>\r\n<page><id>7</id><title>α</title>\
             <revision><id>1</id><timestamp>2003-01-01T00:00:00Z</timestamp>\
             <text xml:space='preserve'>α&lt;&#13;<![CDATA[&\r\n]]></text>\
             </revision></page></mediawiki>",
            Wikipedia::INPUT_SCHEMA
        );
        let bytes = xml.as_bytes();
        let data = [member(&bytes[..1]), member(&bytes[1..])].concat();
        let index = project(&data, |_, _, _, _, text| {
            assert!(matches!(text, Text::Present(t) if t == "α<\r&\n".as_bytes()));
            Ok(Value::Null)
        })
        .unwrap();
        let Value::List(revision) = &index.rows[0].1 else {
            panic!()
        };
        assert_eq!(
            revision[2],
            Value::Integer(xml.find("<revision>").unwrap() as i64)
        );
    }

    #[test]
    fn malformed_parts_never_complete() {
        let doc = format!(
            "<mediawiki version='0.11' xmlns='{}'/>",
            Wikipedia::INPUT_SCHEMA
        );
        for xml in [
            format!("{doc}{doc}"),
            format!("<!DOCTYPE mediawiki>{doc}"),
            doc.replace("/>", ">&unknown;</mediawiki>"),
            doc.replace("/>", ">"),
        ] {
            assert!(project(&member(xml.as_bytes()), |_, _, _, _, _| unreachable!()).is_err());
        }
    }
}
