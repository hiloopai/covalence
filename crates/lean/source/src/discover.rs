//! In-memory source discovery without filesystem or compilation assumptions.
use covalence_proof_inspect::{
    Coverage, Dependency, Entity, Evidence, Inspection, Kind, Provider, Role, Symbol, Unit,
};

/// A source unit supplied by disk, a store, or another caller-owned loader.
#[derive(Clone, Debug)]
pub struct Source {
    /// Logical module label, used only to resolve unambiguous local imports.
    pub module: String,
    /// Complete original Lean source.
    pub text: String,
}
/// Unit identity within one immutable source catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnitId(pub usize);
/// Declaration identity within one immutable source catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolId {
    /// Owning catalog unit.
    pub unit: UnitId,
    /// Position in that unit's approximate declaration outline.
    pub index: usize,
}
/// A snapshot of source units with approximate, backend-independent inspection.
///
/// This adapter does not resolve names, expand macros or enumerate custom syntax.
/// It reports both symbol and dependency coverage as partial, even for simple files.
#[derive(Clone, Debug)]
pub struct Catalog {
    sources: Vec<Source>,
}
/// A requested unit is not present in the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("unit is not in this source catalog"))]
pub struct MissingUnit;
impl Catalog {
    /// Take ownership of a fixed source snapshot without accessing disk.
    pub fn new(sources: Vec<Source>) -> Self {
        Self { sources }
    }
    /// Retrieve original source without interpreting a unit key as a path.
    pub fn source(&self, id: UnitId) -> Option<&Source> {
        self.sources.get(id.0)
    }
}
impl Provider for Catalog {
    type UnitKey = UnitId;
    type SymbolKey = SymbolId;
    type Error = MissingUnit;
    fn units(&self) -> Result<Vec<Unit<UnitId>>, MissingUnit> {
        Ok(self
            .sources
            .iter()
            .enumerate()
            .map(|(i, s)| Unit {
                key: UnitId(i),
                label: s.module.clone(),
            })
            .collect())
    }
    fn inspect(&self, key: &UnitId) -> Result<Inspection<UnitId, SymbolId>, MissingUnit> {
        let source = self.source(*key).ok_or(MissingUnit)?;
        let code = crate::lexer::strip_comments(&source.text);
        let outline = crate::outline::outline(&code, &source.text);
        let symbols = outline
            .decls
            .into_iter()
            .enumerate()
            .map(|(index, d)| Symbol {
                key: SymbolId { unit: *key, index },
                label: (!d.name.is_empty()).then_some(d.name),
                kind: match d.kind {
                    crate::outline::Kind::Theorem => Kind::Theorem,
                    crate::outline::Kind::Def => Kind::Definition,
                    crate::outline::Kind::Type => Kind::Type,
                    crate::outline::Kind::Axiom => Kind::Axiom,
                    _ => Kind::Other,
                },
                line: Some(d.line),
            })
            .collect();
        // Missing and ambiguous imports remain unreported, hence partial coverage.
        let dependencies = crate::header::parse_header(&code)
            .1
            .into_iter()
            .filter_map(|import| {
                let mut matches = self
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.module == import.module);
                let (target, _) = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                Some(Dependency {
                    source: Entity::Unit(*key),
                    target: Entity::Unit(UnitId(target)),
                    role: Role::Import,
                })
            })
            .collect();
        Ok(Inspection {
            unit: Unit {
                key: *key,
                label: source.module.clone(),
            },
            evidence: Evidence::SourceEstimate,
            symbols_coverage: Coverage::Partial,
            dependencies_coverage: Coverage::Partial,
            symbols,
            dependencies,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_keeps_estimates_distinct_from_semantic_graphs() {
        let c = Catalog::new(vec![Source { module: "A".into(), text: "import B\nimport Missing\nnamespace N\ndef x := 1\nsyntax \"custom\" : command\ncustom\n".into() }, Source { module: "B".into(), text: String::new() }]);
        let report = c.inspect(&UnitId(0)).unwrap();
        assert_eq!(report.evidence, Evidence::SourceEstimate);
        assert_eq!(report.symbols_coverage, Coverage::Partial);
        assert_eq!(report.dependencies_coverage, Coverage::Partial);
        assert_eq!(report.symbols.len(), 1);
        assert_eq!(report.symbols[0].label.as_deref(), Some("N.x"));
        assert_eq!(report.dependencies.len(), 1);
        assert_eq!(report.dependencies[0].target, Entity::Unit(UnitId(1)));
        assert_eq!(c.inspect(&UnitId(99)), Err(MissingUnit));
    }
    #[test]
    fn duplicate_module_labels_do_not_choose_an_arbitrary_import() {
        let c = Catalog::new(vec![
            Source {
                module: "A".into(),
                text: "import B".into(),
            },
            Source {
                module: "B".into(),
                text: String::new(),
            },
            Source {
                module: "B".into(),
                text: String::new(),
            },
        ]);
        assert!(c.inspect(&UnitId(0)).unwrap().dependencies.is_empty());
    }
}
