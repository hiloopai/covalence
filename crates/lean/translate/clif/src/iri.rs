//! COLORE IRIs and repository paths.
//!
//! COLORE names a module `http://colore.oor.net/<family>/<…>/<module>.clif`; the file is
//! `ontologies/<family>/<…>/<module>.clif` in the repository. Some imports in COLORE are relative
//! paths or point outside the repository (`test/…`, Windows separators); those resolve to `None`
//! and are recorded as unresolved imports.

/// The IRI prefix of COLORE modules.
pub const COLORE_PREFIX: &str = "http://colore.oor.net/";

/// The repository path of a COLORE IRI, if it is one.
pub fn iri_to_path(iri: &str) -> Option<String> {
    let rest = iri.strip_prefix(COLORE_PREFIX)?;
    if rest.is_empty() || rest.contains('\\') || rest.contains("..") {
        return None;
    }
    Some(format!("ontologies/{rest}"))
}

/// The IRI of a repository path under `ontologies/`.
pub fn path_to_iri(path: &str) -> Option<String> {
    let rest = path.strip_prefix("ontologies/")?;
    Some(format!("{COLORE_PREFIX}{rest}"))
}

/// The family of a repository path: the first directory under `ontologies/`.
pub fn family(path: &str) -> Option<&str> {
    path.strip_prefix("ontologies/")?.split('/').next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let iri = "http://colore.oor.net/between/betweenness.clif";
        let path = iri_to_path(iri).unwrap();
        assert_eq!(path, "ontologies/between/betweenness.clif");
        assert_eq!(path_to_iri(&path).as_deref(), Some(iri));
        assert_eq!(family(&path), Some("between"));
        assert_eq!(iri_to_path("test/most_group.clif"), None);
    }
}
