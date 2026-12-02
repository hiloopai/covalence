use crate::{Error, Operation, invalid, model::*};
use covalence_lib_cid::Format;

pub(crate) trait Validate {
    fn validate(&self) -> Result<(), Error>;
}
fn require(ok: bool, rule: &'static str) -> Result<(), Error> {
    if ok { Ok(()) } else { Err(invalid(rule)) }
}
pub(crate) fn slug_valid(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_./".contains(&b))
        && s.split('/').all(|p| !matches!(p, "" | "." | ".."))
}
/// Normalize a DOI or DOI URL to a lowercase identifier.
pub fn normalize_doi(input: &str) -> Option<String> {
    let text = input.trim().to_ascii_lowercase();
    let id = [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
    ]
    .into_iter()
    .find_map(|p| text.strip_prefix(p))
    .unwrap_or(&text)
    .trim();
    let (prefix, suffix) = id.split_once('/')?;
    let registrant = prefix.strip_prefix("10.")?;
    (!registrant.is_empty()
        && registrant.bytes().all(|b| b.is_ascii_digit())
        && !suffix.is_empty()
        && !suffix.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then(|| id.into())
}
/// Return the base arXiv identifier and optional full versioned identifier.
pub fn normalize_arxiv(input: &str) -> Option<(String, Option<String>)> {
    let text = input.trim().to_ascii_lowercase();
    let id = [
        "https://arxiv.org/abs/",
        "https://arxiv.org/pdf/",
        "http://arxiv.org/abs/",
        "arxiv:",
    ]
    .into_iter()
    .find_map(|p| text.strip_prefix(p))
    .unwrap_or(&text)
    .trim();
    let id = id.strip_suffix(".pdf").unwrap_or(id);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (base, version) = match id.rsplit_once('v') {
        Some((base, v)) if digits(v) => {
            let version = v.parse::<u64>().ok().filter(|v| *v > 0)?;
            (base, Some(format!("{base}v{version}")))
        }
        _ => (id, None),
    };
    let valid = if let Some((p, s)) = base.split_once('/') {
        slug_valid(p) && s.len() == 7 && digits(s)
    } else {
        base.split_once('.').is_some_and(|(a, b)| {
            a.len() == 4 && (4..=5).contains(&b.len()) && digits(a) && digits(b)
        })
    };
    valid.then(|| (base.into(), version))
}
/// Remove spaces and hyphens from a numeric ISBN-10 or ISBN-13.
pub fn normalize_isbn(input: &str) -> Option<String> {
    let id: String = input
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect();
    (matches!(id.len(), 10 | 13) && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

impl ExternalIds {
    /// Normalize DOI, arXiv and ISBN identifiers.
    pub fn normalize(&mut self) -> Result<(), Error> {
        let mut ids = self.clone();
        if let Some(id) = &mut ids.doi {
            *id = normalize_doi(id).ok_or_else(|| invalid("DOI"))?;
        }
        let mut base = None;
        let mut version = None;
        for (id, needs_version) in [(&ids.arxiv_base, false), (&ids.arxiv_version, true)] {
            if let Some(id) = id {
                let (b, v) = normalize_arxiv(id).ok_or_else(|| invalid("arXiv ID"))?;
                require(!needs_version || v.is_some(), "arXiv version")?;
                require(
                    base.as_ref().is_none_or(|old| *old == b),
                    "conflicting arXiv IDs",
                )?;
                require(
                    version.as_ref().zip(v.as_ref()).is_none_or(|(a, b)| a == b),
                    "conflicting arXiv versions",
                )?;
                base = Some(b);
                version = v.or(version);
            }
        }
        ids.arxiv_base = base;
        ids.arxiv_version = version;
        for (id, len) in [(&mut ids.isbn_13, 13), (&mut ids.isbn_10, 10)] {
            if let Some(id) = id {
                *id = normalize_isbn(id)
                    .filter(|s| s.len() == len)
                    .ok_or_else(|| invalid("ISBN"))?;
            }
        }
        *self = ids;
        Ok(())
    }
}
pub(crate) fn split_selector(token: &str) -> Option<(&str, Option<Locator>)> {
    let (selector, location) = match token.rsplit_once('@') {
        Some((doi, suffix)) if token.starts_with("doi:") => {
            match parse_locator(suffix).filter(|_| normalize_doi(doi).is_some()) {
                Some(locator) => (doi, Some(locator)),
                None if normalize_doi(token).is_some() => (token, None),
                None => return None,
            }
        }
        Some((selector, suffix)) => (selector, Some(parse_locator(suffix)?)),
        None => (token, None),
    };
    if let Some(number) = selector.strip_prefix('#') {
        if number.starts_with('0')
            || !number.bytes().all(|b| b.is_ascii_digit())
            || number.parse::<std::num::NonZeroU64>().is_err()
        {
            return None;
        }
    } else if !slug_valid(selector)
        && !(selector.len() == 64 && selector.bytes().all(|b| b.is_ascii_hexdigit()))
        && ![
            "doi:",
            "arxiv:",
            "isbn:",
            "work:",
            "note:",
            "distillation:",
            "collection:",
        ]
        .iter()
        .any(|prefix| selector.starts_with(prefix))
    {
        return None;
    }
    Some((selector, location))
}

fn parse_locator(text: &str) -> Option<Locator> {
    let mut loc = Locator::default();
    let mut page = None;
    if let Some(chapter) = text.strip_prefix("ch") {
        let (chapter, tail) = chapter
            .split_once(':')
            .map_or((chapter, None), |(a, b)| (a, Some(b)));
        let (chapter, section) = chapter
            .split_once(".sec")
            .map_or((chapter, None), |(a, b)| (a, Some(b)));
        if !slug_valid(chapter) || section.is_some_and(|s| !slug_valid(s)) {
            return None;
        }
        loc.chapter = Some(chapter.into());
        loc.section = section.map(str::to_owned);
        if let Some(tail) = tail {
            page = Some(tail.strip_prefix('p')?);
        }
    } else if let Some(equation) = text.strip_prefix("eq") {
        if !slug_valid(equation) {
            return None;
        }
        loc.equation_label = Some(equation.into());
    } else {
        page = Some(text.strip_prefix('p')?);
    }
    if let Some(page) = page {
        let (start, end) = page
            .split_once('-')
            .map_or((page, None), |(a, b)| (a, Some(b)));
        loc.page_start = Some(start.parse().ok()?);
        if let Some(end) = end {
            loc.page_end = Some(end.parse().ok()?);
        }
        locator(Some(&loc)).ok()?;
    }
    Some(loc)
}

/// Extract bracketed number and slug selectors from a body.
pub fn parse_inline_refs(mut text: &str) -> Vec<InlineRef> {
    let mut refs = Vec::new();
    while let Some((_, tail)) = text.split_once("[[") {
        let Some((candidate, rest)) = tail.split_once("]]") else {
            break;
        };
        let token = candidate.rsplit("[[").next().unwrap_or(candidate);
        if split_selector(token).is_some() {
            refs.push(InlineRef {
                token: token.into(),
                resolved: None,
            });
        }
        text = rest;
    }
    refs
}
fn locator(loc: Option<&Locator>) -> Result<(), Error> {
    if let Some(loc) = loc {
        require(
            loc.page_start.zip(loc.page_end).is_none_or(|(a, b)| a <= b)
                && loc.line_range.is_none_or(|(a, b)| a <= b)
                && loc.byte_range.is_none_or(|(a, b)| a <= b)
                && loc.bbox.as_ref().is_none_or(|b| {
                    b.x0_bp <= b.x1_bp && b.y0_bp <= b.y1_bp && b.x1_bp <= 10000 && b.y1_bp <= 10000
                }),
            "locator range",
        )?;
    }
    Ok(())
}
fn anchor(
    target: &crate::EntityRef,
    cut: Option<&crate::AtCutCitation>,
    loc: Option<&Locator>,
) -> Result<(), Error> {
    require(
        cut.is_none_or(|c| {
            c.object == target.object
                && c.commit.format() == Format::DRISL_BLAKE3
                && target
                    .expected_profile
                    .as_ref()
                    .zip(c.profile.as_ref())
                    .is_none_or(|(a, b)| a == b)
        }),
        "citation binding",
    )?;
    locator(loc)
}
fn identity(slug: &str, title: &str, status: &EntityStatus, rights: &Rights) -> Result<(), Error> {
    require(
        slug_valid(slug) && !title.trim().is_empty(),
        "entity slug or title",
    )?;
    require(
        (status.state == EntityState::Merged) == status.merged_into.is_some(),
        "merge target",
    )?;
    require(!rights.status.trim().is_empty(), "rights status")
}
fn body(
    format: Format,
    encoding: BodyEncoding,
    inline: Option<&str>,
    refs: &[InlineRef],
) -> Result<(), Error> {
    require(
        match encoding {
            BodyEncoding::Raw => format == Format::BLAKE3 || format == Format::SHA2_256,
            BodyEncoding::FsDir => format == Format::DRISL_BLAKE3,
        },
        "body codec",
    )?;
    require(
        inline.is_none_or(|s| s.len() <= crate::INLINE_BODY_LIMIT),
        "inline body limit",
    )?;
    for reference in refs {
        require(
            split_selector(&reference.token).is_some(),
            "inline reference selector",
        )?;
        if let Some(r) = &reference.resolved {
            anchor(&r.target, r.at_cut.as_ref(), r.locator.as_ref())?;
        }
    }
    Ok(())
}
fn raw_link(link: Option<covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>>) -> bool {
    link.is_none_or(|cid| matches!(cid.format(), Format::BLAKE3 | Format::SHA2_256))
}

impl Validate for Work {
    fn validate(&self) -> Result<(), Error> {
        identity(&self.slug, &self.title, &self.status, &self.rights_default)?;
        require(
            raw_link(self.moria_record)
                && (self.moria_record.is_none() || self.external_ids.moria_id.is_some())
                && raw_link(self.moria_notes)
                && ((self.moria_artifacts.is_none() && self.moria_notes.is_none())
                    || self.moria_record.is_some()),
            "Moria work record link",
        )?;
        let mut ids = self.external_ids.clone();
        ids.normalize()?;
        require(
            ids == self.external_ids,
            "noncanonical external identifiers",
        )?;
        require(
            self.issued_date.len() <= 3
                && self.issued_date.get(1).is_none_or(|m| (1..=12).contains(m))
                && self.issued_date.get(2).is_none_or(|d| (1..=31).contains(d)),
            "date parts",
        )?;
        require(
            !self.title_key.trim().is_empty() && self.title_key == self.title_key.to_lowercase(),
            "title key",
        )?;
        for contributor in self.authors.iter().chain(&self.contributors) {
            require(
                !contributor.name_key.trim().is_empty()
                    && contributor.name_key == contributor.name_key.to_lowercase(),
                "contributor name key",
            )?;
        }
        let mut artifacts = std::collections::BTreeSet::new();
        for artifact in &self.artifacts {
            require(
                !artifact.artifact_id.is_empty() && artifacts.insert(&artifact.artifact_id),
                "duplicate or empty artifact ID",
            )?;
            require(
                !artifact.rights.status.trim().is_empty(),
                "artifact rights status",
            )?;
            require(
                match artifact.encoding {
                    ArtifactEncoding::Raw => {
                        matches!(artifact.content.format(), Format::BLAKE3 | Format::SHA2_256)
                    }
                    ArtifactEncoding::Xorb | ArtifactEncoding::FsDir => {
                        artifact.content.format() == Format::DRISL_BLAKE3
                    }
                },
                "artifact codec",
            )?;
        }
        let mut toc = std::collections::BTreeSet::new();
        for entry in &self.toc {
            require(
                !entry.id.is_empty()
                    && toc.insert(&entry.id)
                    && entry
                        .page_start
                        .zip(entry.page_end)
                        .is_none_or(|(a, b)| a <= b)
                    && entry
                        .artifact_id
                        .as_ref()
                        .is_none_or(|id| artifacts.contains(id)),
                "table of contents entry",
            )?;
        }
        Ok(())
    }
}
impl Validate for Note {
    fn validate(&self) -> Result<(), Error> {
        identity(&self.slug, &self.title, &self.status, &self.rights)?;
        for r in &self.targets {
            anchor(&r.target, r.at_cut.as_ref(), r.locator.as_ref())?;
        }
        let encoding = if self.body_link.format() == Format::DRISL_BLAKE3 {
            BodyEncoding::FsDir
        } else {
            BodyEncoding::Raw
        };
        body(
            self.body_link.format(),
            encoding,
            self.body_inline.as_deref(),
            &self.outbound_refs,
        )
    }
}
impl Validate for Distillation {
    fn validate(&self) -> Result<(), Error> {
        identity(&self.slug, &self.title, &self.status, &self.rights)?;
        require(!self.sources.is_empty(), "distillation has no sources")?;
        for r in &self.sources {
            anchor(&r.target, Some(&r.at_cut), r.locator.as_ref())?;
        }
        let mut ids = std::collections::BTreeSet::new();
        for claim in &self.key_claims {
            require(!claim.id.is_empty() && ids.insert(&claim.id), "claim ID")?;
            for r in &claim.source_anchors {
                anchor(&r.target, Some(&r.at_cut), r.locator.as_ref())?;
            }
        }
        body(
            self.body_link.format(),
            self.body_encoding,
            self.body_inline.as_deref(),
            &self.outbound_refs,
        )
    }
}
impl Validate for Collection {
    fn validate(&self) -> Result<(), Error> {
        identity(&self.slug, &self.title, &self.status, &self.rights)?;
        require(
            raw_link(self.guide_link) && raw_link(self.moria_record),
            "collection guide or Moria record link",
        )?;
        for r in &self.items {
            anchor(&r.target, r.at_cut.as_ref(), r.locator.as_ref())?;
        }
        Ok(())
    }
}
pub(crate) fn edge_key(r: &Relation) -> (crate::ObjectId, crate::ObjectId, RelationKind) {
    (r.from, r.to, r.kind)
}
impl Validate for RelationSet {
    fn validate(&self) -> Result<(), Error> {
        require(
            [&self.explicit, &self.edges]
                .into_iter()
                .all(|edges| edges.windows(2).all(|p| edge_key(&p[0]) < edge_key(&p[1])))
                && self.explicit.iter().all(|r| {
                    self.edges
                        .binary_search_by_key(&edge_key(r), edge_key)
                        .is_ok()
                }),
            "relation order or membership",
        )
    }
}
impl BatchManifest {
    /// Parse a JSON batch, rejecting duplicate keys and floating-point values.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        let value = covalence_lib_dasl::Value::from_json(text).context("parse batch JSON")?;
        crate::wire::decode(&value)
    }
    /// Parse a YAML batch with the same record fields as JSON.
    pub fn from_yaml(text: &str) -> Result<Self, Error> {
        crate::wire::parse_yaml(text).and_then(|value| crate::wire::decode(&value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locators_preserve_parts_and_reject_malformed_selectors() {
        let (target, locator) = split_selector("#842@ch7.sec40:p132").unwrap();
        assert_eq!(target, "#842");
        assert_eq!(
            locator,
            Some(Locator {
                chapter: Some("7".into()),
                section: Some("40".into()),
                page_start: Some(132),
                ..Locator::default()
            })
        );
        for invalid in [
            "#0",
            "#001",
            "#18446744073709551616",
            "#1@ch",
            "#1@p",
            "#1@p1:p2",
            "#1@p95-91",
            "#1@eq",
            "#1@ch7.sec40:p95-91",
        ] {
            assert!(split_selector(invalid).is_none(), "{invalid}");
        }
        assert_eq!(split_selector("my-slug"), Some(("my-slug", None)));
        let (target, location) = split_selector("arxiv:2401.00001v2@p91-95").unwrap();
        assert_eq!(target, "arxiv:2401.00001v2");
        let location = location.unwrap();
        assert_eq!(
            (location.page_start, location.page_end),
            (Some(91), Some(95))
        );
    }

    #[test]
    fn locator_rejects_reversed_offsets_and_accepts_full_page_bounds() {
        let mut location = Locator {
            bbox: Some(BBox {
                page: 2,
                x0_bp: 0,
                y0_bp: 0,
                x1_bp: 10000,
                y1_bp: 10000,
            }),
            byte_range: Some((4, 4)),
            ..Locator::default()
        };
        assert!(locator(Some(&location)).is_ok());
        location.byte_range = Some((4, 3));
        assert!(locator(Some(&location)).is_err());
    }
}
