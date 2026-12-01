use crate::{Error, Limits};
use covalence_proof_ir::{Backend, DeclarationKind, Module, Name, Sort, Term};

/// A Lean source backend with explicit resource and constructor-style settings.
#[derive(Clone, Debug, Default)]
pub struct Lean {
    /// Budgets applied independently to each emission operation.
    pub limits: Limits,
    /// Use `.ctor` syntax for constructors whose type is inferred by Lean.
    ///
    /// Disabled by default so a standalone constructor retains its qualification.
    pub inferred_constructors: bool,
}
impl Backend for Lean {
    type Output = String;
    type Error = Error;
    fn emit(&self, module: &Module) -> Result<String, Error> {
        let mut w = Writer::new(self);
        for import in &module.imports {
            w.put("import ")?;
            w.name(import)?;
            w.put("\n")?;
        }
        if !module.imports.is_empty() {
            w.put("\n")?;
        }
        for open in &module.opens {
            w.put("open ")?;
            w.name(open)?;
            w.put("\n")?;
        }
        if !module.opens.is_empty() {
            w.put("\n")?;
        }
        if let Some(ns) = &module.namespace {
            w.put("namespace ")?;
            w.name(ns)?;
            w.put("\n\n")?;
        }
        for d in &module.declarations {
            w.put(match d.kind {
                DeclarationKind::Definition => "def ",
                DeclarationKind::Theorem => "theorem ",
            })?;
            w.name(&d.name)?;
            for p in &d.parameters {
                w.put(" (")?;
                w.ident(&p.name)?;
                w.put(" : ")?;
                w.term(&p.ty, 0)?;
                w.put(")")?;
            }
            w.put(" : ")?;
            w.term(&d.ty, 0)?;
            w.put(" :=\n  ")?;
            w.term(&d.value, 0)?;
            w.put("\n\n")?;
        }
        if let Some(ns) = &module.namespace {
            w.put("end ")?;
            w.name(ns)?;
            w.put("\n")?;
        }
        Ok(w.out)
    }
}
impl Lean {
    /// Render a structured name, escaping components independently.
    pub fn name(&self, name: &Name) -> Result<String, Error> {
        let mut w = Writer::new(self);
        w.name(name)?;
        Ok(w.out)
    }
    /// Render a standalone term under this backend's settings and budgets.
    pub fn term(&self, term: &Term) -> Result<String, Error> {
        let mut w = Writer::new(self);
        w.term(term, 0)?;
        Ok(w.out)
    }
}
struct Writer<'a> {
    backend: &'a Lean,
    out: String,
    nodes: usize,
}
impl<'a> Writer<'a> {
    fn new(backend: &'a Lean) -> Self {
        Self {
            backend,
            out: String::new(),
            nodes: 0,
        }
    }
    fn put(&mut self, s: &str) -> Result<(), Error> {
        if s.len() > self.backend.limits.bytes.saturating_sub(self.out.len()) {
            return Err(Error::Limit { budget: "bytes" });
        }
        self.out.push_str(s);
        Ok(())
    }
    fn ident(&mut self, s: &str) -> Result<(), Error> {
        if s.is_empty() || s.chars().any(|c| c.is_control() || ['«', '»'].contains(&c)) {
            return Err(Error::Identifier { name: s.into() });
        }
        let mut chars = s.chars();
        let simple = chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c == '\'' || c.is_alphanumeric());
        if simple && s != "_" && !RESERVED.contains(&s) {
            self.put(s)
        } else {
            self.put("«")?;
            self.put(s)?;
            self.put("»")
        }
    }
    fn name(&mut self, name: &Name) -> Result<(), Error> {
        for (i, p) in name.parts().iter().enumerate() {
            if i > 0 {
                self.put(".")?;
            }
            self.ident(p)?;
        }
        Ok(())
    }
    fn term(&mut self, term: &Term, depth: usize) -> Result<(), Error> {
        if depth > self.backend.limits.depth {
            return Err(Error::Limit { budget: "depth" });
        }
        if self.nodes >= self.backend.limits.nodes {
            return Err(Error::Limit { budget: "nodes" });
        }
        self.nodes += 1;
        match term {
            Term::Global(n) => self.name(n),
            Term::Local(s) => self.ident(s),
            Term::Natural(n) => self.put(n.digits()),
            Term::String(s) => crate::quoted_with(s, |piece| self.put(piece)),
            Term::Sort(s) => self.put(match s {
                Sort::Prop => "Prop",
                Sort::Type => "Type",
            }),
            Term::Apply {
                function,
                arguments,
            } => {
                self.put("(")?;
                self.term(function, depth + 1)?;
                for a in arguments {
                    self.put(" ")?;
                    self.term(a, depth + 1)?;
                }
                self.put(")")
            }
            Term::Constructor { name, arguments } => {
                if !arguments.is_empty() {
                    self.put("(")?;
                }
                if self.backend.inferred_constructors {
                    self.put(".")?;
                    self.ident(name.parts().last().expect("nonempty Name"))?;
                } else {
                    self.name(name)?;
                }
                for a in arguments {
                    self.put(" ")?;
                    self.term(a, depth + 1)?;
                }
                if !arguments.is_empty() {
                    self.put(")")?;
                }
                Ok(())
            }
            Term::Arrow { domain, codomain } => {
                self.put("(")?;
                self.term(domain, depth + 1)?;
                self.put(" → ")?;
                self.term(codomain, depth + 1)?;
                self.put(")")
            }
        }
    }
}
// Quote keyword spellings even when they are legal after a dot. Quoting preserves
// name identity and avoids depending on the surrounding parser category.
const RESERVED: &[&str] = &[
    "abbrev",
    "axiom",
    "by",
    "class",
    "def",
    "deriving",
    "do",
    "else",
    "end",
    "example",
    "export",
    "extends",
    "false",
    "for",
    "forall",
    "from",
    "fun",
    "have",
    "if",
    "import",
    "in",
    "inductive",
    "infix",
    "instance",
    "let",
    "match",
    "module",
    "mutual",
    "namespace",
    "noncomputable",
    "opaque",
    "open",
    "partial",
    "prelude",
    "private",
    "protected",
    "public",
    "return",
    "section",
    "sorry",
    "structure",
    "syntax",
    "then",
    "theorem",
    "true",
    "unsafe",
    "variable",
    "where",
    "with",
    "Prop",
    "Type",
    "Sort",
];
