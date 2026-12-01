//! A minimal, tolerant CLIF reader used by the emitter tests and by the interim COLORE run
//! (`tests/emit.rs`, `emit_colore`) until the real parser (lane b, `src/parser.rs`) and the
//! database land. It is test code: the emitters themselves read only `ast::Document`s.
//!
//! It accepts what COLORE uses: `/* … */` and `//` comments (the first block comment is the
//! header), `'…'`, `"…"` and `‘…’` quotes, `cl-text`/`cl:text` (also nested or closed early),
//! `cl-imports`, `cl-comment`/`cl:comment`/`cl-commennt`, `cl-module`/`cl-domain` with
//! `cl-excludes`, `cl:outdiscourse`, quantifiers with name, marker and restricted bindings,
//! the connectives and `=`; unbalanced parentheses are closed at end of file.

use crate::ast::*;

#[derive(Debug, Clone)]
enum Sx {
    Atom(String, bool, u32), // text, quoted, line
    List(Vec<Sx>, u32),
}

fn read(src: &str) -> (Option<String>, Vec<Sx>) {
    let cs: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut line = 1u32;
    let mut header = None;
    let mut stack: Vec<(Vec<Sx>, u32)> = vec![(Vec::new(), 1)];
    while i < cs.len() {
        let c = cs[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && cs.get(i + 1) == Some(&'*') {
            let start = i;
            i += 2;
            while i < cs.len() && !(cs[i] == '*' && cs.get(i + 1) == Some(&'/')) {
                if cs[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            i = (i + 2).min(cs.len());
            if header.is_none() {
                header = Some(cs[start..i].iter().collect());
            }
        } else if c == '/' && cs.get(i + 1) == Some(&'/') {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
        } else if c == '(' {
            stack.push((Vec::new(), line));
            i += 1;
        } else if c == ')' {
            if stack.len() > 1 {
                let (xs, l) = stack.pop().unwrap();
                stack.last_mut().unwrap().0.push(Sx::List(xs, l));
            }
            i += 1;
        } else if c == '\'' || c == '"' || c == '‘' || c == '“' {
            let close = match c {
                '‘' => '’',
                '“' => '”',
                c => c,
            };
            let l = line;
            i += 1;
            let mut s = String::new();
            while i < cs.len() && cs[i] != close {
                if cs[i] == '\\' && i + 1 < cs.len() {
                    i += 1;
                }
                if cs[i] == '\n' {
                    line += 1;
                }
                s.push(cs[i]);
                i += 1;
            }
            i += 1;
            stack.last_mut().unwrap().0.push(Sx::Atom(s, true, l));
        } else {
            let mut s = String::new();
            while i < cs.len()
                && !cs[i].is_whitespace()
                && !matches!(cs[i], '(' | ')' | '\'' | '"' | '‘' | '“')
            {
                s.push(cs[i]);
                i += 1;
            }
            stack.last_mut().unwrap().0.push(Sx::Atom(s, false, line));
        }
    }
    while stack.len() > 1 {
        let (xs, l) = stack.pop().unwrap();
        stack.last_mut().unwrap().0.push(Sx::List(xs, l));
    }
    (header, stack.pop().unwrap().0)
}

fn span(line: u32) -> Span {
    Span {
        start: 0,
        end: 0,
        line,
    }
}

fn line_of(x: &Sx) -> u32 {
    match x {
        Sx::Atom(_, _, l) | Sx::List(_, l) => *l,
    }
}

fn kw(x: &Sx) -> Option<&str> {
    match x {
        Sx::List(xs, _) => match xs.first() {
            Some(Sx::Atom(s, false, _)) => Some(s.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn atom_text(x: &Sx) -> String {
    match x {
        Sx::Atom(s, _, _) => s.clone(),
        Sx::List(..) => String::new(),
    }
}

fn term(x: &Sx) -> Term {
    match x {
        Sx::Atom(s, true, _) => Term::Quoted(s.clone()),
        Sx::Atom(s, false, _) if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => {
            Term::Numeral(s.clone())
        }
        Sx::Atom(s, false, _) => Term::Name(s.clone()),
        Sx::List(xs, _) => {
            let head = xs.first().map(term).unwrap_or(Term::Name(String::new()));
            Term::App {
                head: Box::new(head),
                args: xs.iter().skip(1).map(arg).collect(),
            }
        }
    }
}

fn arg(x: &Sx) -> Arg {
    match x {
        Sx::Atom(s, false, _) if s.starts_with("...") => Arg::SeqMarker(s.clone()),
        x => Arg::Term(term(x)),
    }
}

fn binding(x: &Sx) -> Binding {
    match x {
        Sx::Atom(s, false, _) if s.starts_with("...") => Binding::SeqMarker(s.clone()),
        Sx::List(xs, _) if xs.len() == 2 => Binding::Restricted {
            name: atom_text(&xs[0]),
            sort: term(&xs[1]),
        },
        x => Binding::Name(atom_text(x)),
    }
}

fn sentence(x: &Sx) -> Sentence {
    let l = line_of(x);
    let sp = span(l);
    let Sx::List(xs, _) = x else {
        return Sentence::Atom {
            head: term(x),
            args: vec![],
            span: sp,
        };
    };
    let rest: Vec<Sentence> = xs.iter().skip(1).map(sentence).collect();
    let empty = Sx::List(vec![], l);
    let at = |i: usize| xs.get(i).unwrap_or(&empty);
    let b = |i: usize| Box::new(sentence(at(i)));
    match kw(x) {
        Some("and") => Sentence::And {
            conjuncts: rest,
            span: sp,
        },
        Some("or") => Sentence::Or {
            disjuncts: rest,
            span: sp,
        },
        Some("not") => Sentence::Not {
            body: b(1),
            span: sp,
        },
        Some("if") => Sentence::If {
            antecedent: b(1),
            consequent: b(2),
            span: sp,
        },
        Some("iff") => Sentence::Iff {
            lhs: b(1),
            rhs: b(2),
            span: sp,
        },
        Some("=") => Sentence::Eq {
            lhs: term(at(1)),
            rhs: term(at(2)),
            span: sp,
        },
        Some(q @ ("forall" | "exists")) => {
            let bindings = match at(1) {
                Sx::List(bs, _) => bs.iter().map(binding).collect(),
                a => vec![binding(a)],
            };
            let body = b(2);
            if q == "forall" {
                Sentence::Forall {
                    bindings,
                    body,
                    span: sp,
                }
            } else {
                Sentence::Exists {
                    bindings,
                    body,
                    span: sp,
                }
            }
        }
        Some("cl-comment" | "cl:comment" | "cl-commennt") if xs.len() >= 3 => Sentence::Commented {
            comment: atom_text(&xs[1]),
            body: b(2),
            span: sp,
        },
        _ => {
            let head = term(at(0));
            Sentence::Atom {
                head,
                args: xs.iter().skip(1).map(arg).collect(),
                span: sp,
            }
        }
    }
}

fn items(xs: &[Sx]) -> Vec<Item> {
    xs.iter().map(item).collect()
}

fn item(x: &Sx) -> Item {
    let sp = span(line_of(x));
    let xs = match x {
        Sx::List(xs, _) => xs.as_slice(),
        _ => &[],
    };
    match kw(x) {
        Some("cl-imports" | "cl:imports") => Item::Imports {
            iri: xs.get(1).map(atom_text).unwrap_or_default(),
            span: sp,
        },
        Some("cl-comment" | "cl:comment" | "cl-commennt") if xs.len() <= 2 => Item::Comment {
            text: xs.get(1).map(atom_text).unwrap_or_default(),
            span: sp,
        },
        Some(k @ ("cl-module" | "cl-domain")) => {
            let mut excludes = Vec::new();
            let mut body = Vec::new();
            for y in &xs[2..] {
                if kw(y) == Some("cl-excludes") {
                    if let Sx::List(es, _) = y {
                        excludes.extend(es.iter().skip(1).map(atom_text));
                    }
                } else {
                    body.push(item(y));
                }
            }
            Item::Module {
                keyword: if k == "cl-module" {
                    ModuleKeyword::ClModule
                } else {
                    ModuleKeyword::ClDomain
                },
                name: atom_text(&xs[1]),
                excludes,
                items: body,
                span: sp,
            }
        }
        Some("cl:outdiscourse" | "cl-outdiscourse") => Item::OutDiscourse {
            names: xs.iter().skip(1).map(atom_text).collect(),
            span: sp,
        },
        Some("cl-text" | "cl:text") => Item::Text(text(xs, sp)),
        _ => Item::Sentence(sentence(x)),
    }
}

fn text(xs: &[Sx], sp: Span) -> Text {
    let (name, body) = match xs.get(1) {
        Some(Sx::Atom(s, _, _)) => (Some(s.clone()), &xs[2..]),
        _ => (None, &xs[1..]),
    };
    Text {
        name,
        items: items(body),
        span: sp,
    }
}

/// Parse a file into a document (spans carry lines only).
pub fn parse(path: &str, src: &str, sha256: &str) -> Document {
    let (header, top) = read(src);
    let mut texts: Vec<Text> = Vec::new();
    for x in &top {
        match kw(x) {
            Some("cl-text" | "cl:text") => {
                let Sx::List(xs, l) = x else { unreachable!() };
                texts.push(text(xs, span(*l)));
            }
            _ => {
                // Items after an early-closed text are attached to it.
                let it = item(x);
                match texts.last_mut() {
                    Some(t) => t.items.push(it),
                    None => texts.push(Text {
                        name: None,
                        items: vec![it],
                        span: span(1),
                    }),
                }
            }
        }
    }
    Document {
        path: path.into(),
        sha256: sha256.into(),
        header,
        texts,
        diagnostics: vec![],
    }
}

/// Whether a header states CC BY-SA 4.0 (the same test as `licence::detect`, lane d).
pub fn cc_by_sa(header: &str) -> bool {
    let norm: String = header
        .split_whitespace()
        .filter(|w| *w != "*")
        .collect::<Vec<_>>()
        .join(" ")
        .replace("- ", "-");
    norm.contains("Creative Commons Attribution-ShareAlike 4.0") && norm.contains("by-sa/4.0")
}

/// Copyright line and contributors from a COLORE header.
pub fn attribution(header: &str) -> crate::licence::Attribution {
    let mut copyright = None;
    let mut contributors = Vec::new();
    let mut in_contrib = false;
    for raw in header.lines() {
        let l = raw
            .trim()
            .trim_start_matches('/')
            .trim_start_matches('*')
            .trim_end_matches('/');
        let l = l.trim_end_matches('*').trim();
        if l.starts_with("Copyright") {
            copyright = Some(l.to_string());
        } else if l.starts_with("Contributors") {
            in_contrib = true;
        } else if in_contrib && !l.is_empty() {
            contributors.push(l.to_string());
        }
    }
    crate::licence::Attribution {
        copyright,
        contributors,
    }
}
