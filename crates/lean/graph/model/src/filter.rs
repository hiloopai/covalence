//! Filters: node and edge predicates that choose a subgraph, as plug-ins.
//!
//! A [`Filter`] sees the whole [`Graph`] and the nodes still kept by the
//! filters before it ([`Filter::prepare`]), then answers per node and per
//! edge. [`Config`] is the declarative form (TOML or JSON) that
//! [`Config::filters`] turns into the built-in filters, in a fixed order;
//! [`Selection::new`] applies any list of filters, and
//! [`Selection::view`] builds the folded [`View`] analyses run on.
//!
//! To add a filter: implement [`Filter`], add a field to [`Config`] if it
//! should be configurable, and push it in [`Config::filters`].

use crate::{
    DeclId, Edge, EdgeKind, Graph, Kind,
    view::{self, Adj, ConeMode, Fold, KindMask, View},
};
use serde::{Deserialize, Serialize};

/// A node and edge predicate.
pub trait Filter {
    /// A short name, for reports.
    fn name(&self) -> String;
    /// Called once, in order, with the mask left by the previous filters.
    fn prepare(&mut self, _g: &Graph, _keep: &[bool]) {}
    #[doc = "Whether this filter retains the declaration."]
    fn keep_node(&self, _g: &Graph, _d: DeclId) -> bool {
        true
    }
    #[doc = "Whether this filter retains the dependency edge."]
    fn keep_edge(&self, _g: &Graph, _e: &Edge) -> bool {
        true
    }
}

/// Is `name` equal to `prefix` or below it (`A.B` is below `A`, `AB` is not)?
pub fn under(name: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || name == prefix
        || (name.len() > prefix.len()
            && name.starts_with(prefix)
            && name.as_bytes()[prefix.len()] == b'.')
}

/// The modules of the Lean toolchain.
pub const CORE_MODULES: &[&str] = &["Init", "Std", "Lean", "Lake"];

/// Keeps declarations whose user-facing name is under one of the prefixes.
pub struct Namespaces(pub Vec<String>);

impl Filter for Namespaces {
    fn name(&self) -> String {
        format!("namespaces({})", self.0.join(","))
    }
    fn keep_node(&self, g: &Graph, d: DeclId) -> bool {
        let n = crate::user_name(&g.decls[d as usize].name);
        self.0.iter().any(|p| under(n, p))
    }
}

/// Keeps declarations in modules under `include` (if any) and not under
/// `exclude`; `drop_external` also drops declarations of unscanned modules.
pub struct Modules {
    #[doc = "The include recorded for this value."]
    pub include: Vec<String>,
    #[doc = "The exclude recorded for this value."]
    pub exclude: Vec<String>,
    #[doc = "The drop external recorded for this value."]
    pub drop_external: bool,
}

impl Filter for Modules {
    fn name(&self) -> String {
        format!(
            "modules(+{} -{})",
            self.include.join(","),
            self.exclude.join(",")
        )
    }
    fn keep_node(&self, g: &Graph, d: DeclId) -> bool {
        let Some(m) = g.decls[d as usize].module else {
            return !self.drop_external && self.include.is_empty();
        };
        let m = &g.modules[m as usize].name;
        (self.include.is_empty() || self.include.iter().any(|p| under(m, p)))
            && !self.exclude.iter().any(|p| under(m, p))
    }
}

/// Keeps declarations of the given packages.
pub struct Packages(pub Vec<String>);

impl Filter for Packages {
    fn name(&self) -> String {
        format!("packages({})", self.0.join(","))
    }
    fn keep_node(&self, g: &Graph, d: DeclId) -> bool {
        g.decls[d as usize]
            .module
            .and_then(|m| g.modules[m as usize].package.as_deref())
            .is_some_and(|p| self.0.iter().any(|q| q == p))
    }
}

/// Keeps declarations of the given kinds.
pub struct Kinds(pub Vec<Kind>);

impl Filter for Kinds {
    fn name(&self) -> String {
        format!(
            "kinds({})",
            self.0
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )
    }
    fn keep_node(&self, g: &Graph, d: DeclId) -> bool {
        self.0.contains(&g.decls[d as usize].kind)
    }
}

/// Drops auxiliary declarations (instead of folding them).
pub struct HideAux;

impl Filter for HideAux {
    fn name(&self) -> String {
        "hide_aux".into()
    }
    fn keep_node(&self, g: &Graph, d: DeclId) -> bool {
        g.decls[d as usize].aux.is_none()
    }
}

/// Keeps the cone of some roots (or, reversed, everything that uses them).
pub struct Cone {
    #[doc = "The root declaration indices."]
    pub roots: Vec<String>,
    #[doc = "The mode recorded for this value."]
    pub mode: ConeMode,
    #[doc = "The reverse recorded for this value."]
    pub reverse: bool,
    /// Declarations whose bodies a statement cone does not enter.
    pub subjects: Vec<String>,
    /// Trusted-base patterns ([`crate::trust::Pattern`]): reached but not entered.
    pub trust: Vec<String>,
    mask: Vec<bool>,
}

impl Cone {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new(roots: Vec<String>, mode: ConeMode, reverse: bool) -> Cone {
        Cone {
            roots,
            mode,
            reverse,
            subjects: Vec::new(),
            trust: Vec::new(),
            mask: Vec::new(),
        }
    }
}

impl Filter for Cone {
    fn name(&self) -> String {
        format!(
            "{}cone[{:?}]({})",
            if self.reverse { "reverse-" } else { "" },
            self.mode,
            self.roots.join(",")
        )
    }
    fn prepare(&mut self, g: &Graph, _keep: &[bool]) {
        let roots: Vec<DeclId> = self.roots.iter().filter_map(|r| g.decl(r)).collect();
        self.mask = if self.reverse {
            view::reverse_cone(g, &Adj::new(g, true), &roots)
        } else {
            let subjects: Vec<DeclId> = self.subjects.iter().filter_map(|r| g.decl(r)).collect();
            let trusted = crate::trust::Patterns::parse(&self.trust).mask(g);
            let cut = view::Cut::new(g, &subjects, trusted);
            view::cone_with(g, &Adj::new(g, false), &roots, self.mode, &cut)
        };
    }
    fn keep_node(&self, _g: &Graph, d: DeclId) -> bool {
        self.mask[d as usize]
    }
}

/// The declarative filter configuration.
///
/// ```toml
/// fold = "aux"                 # none | aux | aux+ctors
/// hide_aux = false             # drop auxiliaries instead of folding them
/// drop_core = true             # drop Init/Std/Lean/Lake and unscanned modules
/// namespaces = ["Silmaril.Compile.Core"]
/// modules = ["Silmaril.Compile"]
/// exclude_modules = []
/// packages = []
/// kinds = []                   # theorem, def, inductive, …
/// roots = ["Silmaril.Compile.Core.Verified.compile_sound"]
/// cone = "proof"               # proof | statement
/// subjects = []                # statement cones skip these bodies
/// trust = []                   # cones stop at this trusted base (crate::trust)
/// reverse = false              # users of the roots instead
/// edge_kinds = ["type", "value", "ctor"]
/// ```
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[doc = "The fold recorded for this value."]
    pub fold: Fold,
    #[doc = "The hide aux recorded for this value."]
    pub hide_aux: bool,
    #[doc = "The drop core recorded for this value."]
    pub drop_core: bool,
    #[doc = "The namespaces recorded for this value."]
    pub namespaces: Vec<String>,
    #[doc = "Modules in dense index order."]
    pub modules: Vec<String>,
    #[doc = "The exclude modules recorded for this value."]
    pub exclude_modules: Vec<String>,
    #[doc = "The packages recorded for this value."]
    pub packages: Vec<String>,
    #[doc = "The kinds recorded for this value."]
    pub kinds: Vec<Kind>,
    #[doc = "The root declaration indices."]
    pub roots: Vec<String>,
    #[doc = "The cone recorded for this value."]
    pub cone: ConeMode,
    #[doc = "The reverse recorded for this value."]
    pub reverse: bool,
    #[doc = "The subjects recorded for this value."]
    pub subjects: Vec<String>,
    #[doc = "The trust recorded for this value."]
    pub trust: Vec<String>,
    #[doc = "The edge kinds recorded for this value."]
    pub edge_kinds: Vec<EdgeKind>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            fold: Fold::Aux,
            hide_aux: false,
            drop_core: true,
            namespaces: Vec::new(),
            modules: Vec::new(),
            exclude_modules: Vec::new(),
            packages: Vec::new(),
            kinds: Vec::new(),
            roots: Vec::new(),
            cone: ConeMode::Proof,
            reverse: false,
            subjects: Vec::new(),
            trust: Vec::new(),
            edge_kinds: vec![EdgeKind::Type, EdgeKind::Value, EdgeKind::Ctor],
        }
    }
}

#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[doc = "The config error representation."]
pub enum ConfigError {
    #[snafu(context(false), display("filter config: {source}"))]
    #[doc = "The toml case."]
    Toml {
        #[doc = "The underlying error."]
        source: toml::de::Error,
    },
    #[snafu(context(false), display("filter config: {source}"))]
    #[doc = "The json case."]
    Json {
        #[doc = "The underlying error."]
        source: serde_json::Error,
    },
}

impl Config {
    #[doc = "Return or compute from toml from the supplied inputs."]
    pub fn from_toml(s: &str) -> Result<Config, ConfigError> {
        Ok(toml::from_str(s)?)
    }

    #[doc = "Return or compute from json from the supplied inputs."]
    pub fn from_json(s: &str) -> Result<Config, ConfigError> {
        Ok(serde_json::from_str(s)?)
    }

    /// The built-in filters this configuration asks for, in application order.
    pub fn filters(&self) -> Vec<Box<dyn Filter>> {
        let mut f: Vec<Box<dyn Filter>> = Vec::new();
        let mut exclude = self.exclude_modules.clone();
        if self.drop_core {
            exclude.extend(CORE_MODULES.iter().map(|s| s.to_string()));
        }
        if !self.modules.is_empty() || !exclude.is_empty() || self.drop_core {
            f.push(Box::new(Modules {
                include: self.modules.clone(),
                exclude,
                drop_external: self.drop_core,
            }));
        }
        if !self.packages.is_empty() {
            f.push(Box::new(Packages(self.packages.clone())));
        }
        if !self.namespaces.is_empty() {
            f.push(Box::new(Namespaces(self.namespaces.clone())));
        }
        if !self.kinds.is_empty() {
            f.push(Box::new(Kinds(self.kinds.clone())));
        }
        if self.hide_aux {
            f.push(Box::new(HideAux));
        }
        if !self.roots.is_empty() {
            let mut c = Cone::new(self.roots.clone(), self.cone, self.reverse);
            c.subjects = self.subjects.clone();
            c.trust = self.trust.clone();
            f.push(Box::new(c));
        }
        f
    }

    /// A stable one-line description, used to label metrics and runs.
    pub fn label(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The result of applying filters: kept declarations, representatives
/// under folding, and the edge kinds to use.
pub struct Selection {
    #[doc = "The keep recorded for this value."]
    pub keep: Vec<bool>,
    #[doc = "The rep recorded for this value."]
    pub rep: Vec<DeclId>,
    #[doc = "The kinds recorded for this value."]
    pub kinds: KindMask,
    #[doc = "The filters recorded for this value."]
    pub filters: Vec<Box<dyn Filter>>,
}

impl Selection {
    /// Applies `filters` in order (cones see the whole graph, so a cone
    /// filter's roots may lie outside the namespaces kept by earlier ones).
    pub fn new(
        g: &Graph,
        mut filters: Vec<Box<dyn Filter>>,
        fold: Fold,
        kinds: KindMask,
    ) -> Selection {
        let mut keep = vec![true; g.decls.len()];
        for f in filters.iter_mut() {
            f.prepare(g, &keep);
            for (d, k) in keep.iter_mut().enumerate() {
                if *k && !f.keep_node(g, d as DeclId) {
                    *k = false;
                }
            }
        }
        Selection {
            keep,
            rep: view::representatives(g, fold),
            kinds,
            filters,
        }
    }

    #[doc = "Return or compute from config from the supplied inputs."]
    pub fn from_config(g: &Graph, c: &Config) -> Selection {
        let fold = if c.hide_aux { Fold::None } else { c.fold };
        Selection::new(g, c.filters(), fold, view::mask(&c.edge_kinds))
    }

    #[doc = "The filtered graph view."]
    pub fn view<'g>(&self, g: &'g Graph) -> View<'g> {
        let edge_ok = |e: &Edge| self.filters.iter().all(|f| f.keep_edge(g, e));
        View::build(g, &self.keep, &self.rep, self.kinds, &edge_ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_respect_components() {
        assert!(under("Init.Core", "Init"));
        assert!(under("Init", "Init"));
        assert!(!under("Initial", "Init"));
        assert!(under("anything", ""));
    }

    #[test]
    fn config_round_trips_and_rejects_typos() {
        let c = Config::from_toml("fold = \"aux+ctors\"\nroots = [\"A.b\"]\ncone = \"statement\"\nedge_kinds = [\"type\"]").unwrap();
        assert_eq!(c.fold, Fold::AuxCtors);
        assert_eq!(c.cone, ConeMode::Statement);
        assert_eq!(c.edge_kinds, vec![EdgeKind::Type]);
        assert!(Config::from_toml("rots = []").is_err());
        assert_eq!(Config::from_json(&c.label()).unwrap(), c);
    }
}
