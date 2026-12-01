//! Canonical CLIF printer (lane b).
//!
//! Prints a document in a normalized layout (one item per line group, two-space indentation,
//! ASCII quotes). Round-trip property, tested on every vendored file:
//! `strip_spans(parse(print(parse(src)))) == strip_spans(parse(src))`.
//!
//! Layout: the header comment verbatim, then each text as `(cl-text name` followed by its items
//! separated by blank lines and a closing `)` on its own line. A sentence is printed on one line
//! when that fits in `WIDTH` columns; otherwise each operand goes on its own line, indented two
//! spaces past its operator. Quoted strings use `'…'` with `\\` and `\'` escaped; names that are
//! not bare CLIF names are quoted. An anonymous first text (items outside any `cl-text`) is
//! printed as bare top-level items.

use crate::ast::{Arg, Binding, Document, Item, ModuleKeyword, Sentence, Span, Term, Text};
use crate::lexer::is_bare_name;

/// Target line width for the pretty printer.
const WIDTH: usize = 90;

/// A quoted string literal.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\\' || c == '\'' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// A name in item position (text, module, import and excluded names): bare when possible.
fn name(s: &str) -> String {
    if is_bare_name(s) {
        s.to_string()
    } else {
        quote(s)
    }
}

/// Print a whole document (the header comment first, verbatim).
pub fn print_document(doc: &Document) -> String {
    let mut out = String::new();
    if let Some(h) = &doc.header {
        out.push_str(h);
        out.push_str("\n\n");
    }
    for (i, t) in doc.texts.iter().enumerate() {
        if i == 0 && t.name.is_none() {
            for item in &t.items {
                print_item(item, 0, &mut out);
                out.push_str("\n\n");
            }
        } else {
            print_text(t, 0, &mut out);
            out.push_str("\n\n");
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

fn indent(out: &mut String, n: usize) {
    out.extend(std::iter::repeat_n(' ', n));
}

fn print_text(t: &Text, ind: usize, out: &mut String) {
    out.push_str("(cl-text");
    if let Some(n) = &t.name {
        out.push(' ');
        out.push_str(&name(n));
    }
    for item in &t.items {
        out.push_str("\n\n");
        indent(out, ind);
        print_item(item, ind, out);
    }
    out.push('\n');
    indent(out, ind);
    out.push(')');
}

fn print_item(item: &Item, ind: usize, out: &mut String) {
    match item {
        Item::Sentence(s) => out.push_str(&pretty(s, ind)),
        Item::Imports { iri, .. } => {
            out.push_str("(cl-imports ");
            out.push_str(&name(iri));
            out.push(')');
        }
        Item::Comment { text, .. } => {
            out.push_str("(cl-comment ");
            out.push_str(&quote(text));
            out.push(')');
        }
        Item::Module {
            keyword,
            name: n,
            excludes,
            items,
            ..
        } => {
            out.push_str(match keyword {
                ModuleKeyword::ClModule => "(cl-module ",
                ModuleKeyword::ClDomain => "(cl-domain ",
            });
            out.push_str(&name(n));
            if !excludes.is_empty() {
                out.push_str(" (cl-excludes");
                for x in excludes {
                    out.push(' ');
                    out.push_str(&name(x));
                }
                out.push(')');
            }
            for item in items {
                out.push('\n');
                indent(out, ind + 2);
                print_item(item, ind + 2, out);
            }
            out.push(')');
        }
        Item::OutDiscourse { names, .. } => {
            out.push_str("(cl:outdiscourse");
            for n in names {
                out.push(' ');
                out.push_str(&name(n));
            }
            out.push(')');
        }
        Item::Text(t) => print_text(t, ind, out),
    }
}

/// Print one sentence (on one line).
pub fn print_sentence(s: &Sentence) -> String {
    let mut out = String::new();
    flat(s, &mut out);
    out
}

/// Print one term.
pub fn print_term(t: &Term) -> String {
    let mut out = String::new();
    term(t, &mut out);
    out
}

fn term(t: &Term, out: &mut String) {
    match t {
        Term::Name(n) => out.push_str(&name(n)),
        Term::Quoted(q) => out.push_str(&quote(q)),
        Term::Numeral(n) => out.push_str(n),
        Term::App { head, args: a } => {
            out.push('(');
            term(head, out);
            args(a, out);
            out.push(')');
        }
    }
}

fn args(a: &[Arg], out: &mut String) {
    for x in a {
        out.push(' ');
        match x {
            Arg::Term(t) => term(t, out),
            Arg::SeqMarker(m) => out.push_str(m),
        }
    }
}

fn bindings(bs: &[Binding], out: &mut String) {
    out.push('(');
    for (i, b) in bs.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match b {
            Binding::Name(n) => out.push_str(&name(n)),
            Binding::SeqMarker(m) => out.push_str(m),
            Binding::Restricted { name: n, sort } => {
                out.push('(');
                out.push_str(&name(n));
                out.push(' ');
                term(sort, out);
                out.push(')');
            }
        }
    }
    out.push(')');
}

/// The operator prefix and operand sentences of a compound sentence (`None` for atoms and
/// equations, which are always printed flat).
fn shape(s: &Sentence) -> Option<(String, Vec<&Sentence>)> {
    Some(match s {
        Sentence::Atom { .. } | Sentence::Eq { .. } => return None,
        Sentence::And { conjuncts, .. } => ("and".into(), conjuncts.iter().collect()),
        Sentence::Or { disjuncts, .. } => ("or".into(), disjuncts.iter().collect()),
        Sentence::Not { body, .. } => ("not".into(), vec![body]),
        Sentence::If {
            antecedent,
            consequent,
            ..
        } => ("if".into(), vec![antecedent, consequent]),
        Sentence::Iff { lhs, rhs, .. } => ("iff".into(), vec![lhs, rhs]),
        Sentence::Forall {
            bindings: bs, body, ..
        }
        | Sentence::Exists {
            bindings: bs, body, ..
        } => {
            let mut p = if matches!(s, Sentence::Forall { .. }) {
                "forall "
            } else {
                "exists "
            }
            .to_string();
            bindings(bs, &mut p);
            (p, vec![body])
        }
        Sentence::Commented { comment, body, .. } => {
            (format!("cl-comment {}", quote(comment)), vec![body])
        }
    })
}

fn flat(s: &Sentence, out: &mut String) {
    match s {
        Sentence::Atom { head, args: a, .. } => {
            out.push('(');
            term(head, out);
            args(a, out);
            out.push(')');
        }
        Sentence::Eq { lhs, rhs, .. } => {
            out.push_str("(= ");
            term(lhs, out);
            out.push(' ');
            term(rhs, out);
            out.push(')');
        }
        _ => {
            let (op, subs) = shape(s).expect("compound sentence");
            out.push('(');
            out.push_str(&op);
            for sub in subs {
                out.push(' ');
                flat(sub, out);
            }
            out.push(')');
        }
    }
}

/// Pretty-print a sentence starting at column `col`.
fn pretty(s: &Sentence, col: usize) -> String {
    let one = print_sentence(s);
    if col + one.len() <= WIDTH {
        return one;
    }
    let Some((op, subs)) = shape(s) else {
        return one;
    };
    let mut out = format!("({op}");
    for sub in subs {
        out.push('\n');
        indent(&mut out, col + 2);
        out.push_str(&pretty(sub, col + 2));
    }
    out.push(')');
    out
}

/// Zero every span and drop diagnostics, for round-trip comparison.
pub fn strip_spans(doc: &Document) -> Document {
    let mut d = doc.clone();
    d.diagnostics.clear();
    for t in &mut d.texts {
        strip_text(t);
    }
    d
}

fn strip_text(t: &mut Text) {
    t.span = Span::default();
    for i in &mut t.items {
        strip_item(i);
    }
}

fn strip_item(i: &mut Item) {
    match i {
        Item::Sentence(s) => strip_sentence(s),
        Item::Imports { span, .. }
        | Item::Comment { span, .. }
        | Item::OutDiscourse { span, .. } => *span = Span::default(),
        Item::Module { items, span, .. } => {
            *span = Span::default();
            for i in items {
                strip_item(i);
            }
        }
        Item::Text(t) => strip_text(t),
    }
}

fn strip_sentence(s: &mut Sentence) {
    match s {
        Sentence::Atom { span, .. } | Sentence::Eq { span, .. } => *span = Span::default(),
        Sentence::And { conjuncts: v, span } | Sentence::Or { disjuncts: v, span } => {
            *span = Span::default();
            v.iter_mut().for_each(strip_sentence);
        }
        Sentence::Not { body, span }
        | Sentence::Forall { body, span, .. }
        | Sentence::Exists { body, span, .. }
        | Sentence::Commented { body, span, .. } => {
            *span = Span::default();
            strip_sentence(body);
        }
        Sentence::If {
            antecedent: a,
            consequent: b,
            span,
        }
        | Sentence::Iff {
            lhs: a,
            rhs: b,
            span,
        } => {
            *span = Span::default();
            strip_sentence(a);
            strip_sentence(b);
        }
    }
}

/// Whether `doc` survives printing and re-parsing unchanged up to spans and diagnostics
/// (the path and hash of the reprint are those of the original).
pub fn roundtrips(doc: &Document) -> Result<bool, crate::parser::ParseError> {
    let printed = print_document(doc);
    let mut again = crate::parser::parse_document(&doc.path, &printed)?;
    again.sha256 = doc.sha256.clone();
    Ok(strip_spans(&again) == strip_spans(doc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{parse_document, parse_sentence};

    #[test]
    fn prints_and_reparses() {
        let src = "/* h */ (cl-text t (cl-comment 'it\\'s') (forall (x ...s (y T)) (iff (p x ...s) (= (f x) 'q\\\\'))) (cl-module m (cl-excludes a) (cl-imports i)) (cl:outdiscourse m))";
        let d = parse_document("x", src).unwrap();
        assert!(roundtrips(&d).unwrap(), "{}", print_document(&d));
        let s = parse_sentence("(and (p) (q))").unwrap();
        assert_eq!(print_sentence(&s), "(and (p) (q))");
    }

    #[test]
    fn long_sentences_break() {
        let long = format!("(and (p {0}) (q {0}))", "x".repeat(60));
        let d = parse_document("x", &format!("(cl-text t {long})")).unwrap();
        let printed = print_document(&d);
        assert!(printed.lines().all(|l| l.len() <= WIDTH), "{printed}");
        assert!(roundtrips(&d).unwrap());
    }
}
