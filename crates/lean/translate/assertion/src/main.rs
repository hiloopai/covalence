//! Fail-closed parser for a deliberately small mathematical-integer assertion fragment.
use std::{
    env, fs,
    io::{self, Read},
};
type Result<T> = std::result::Result<T, String>;
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Expr {
    Lit(String),
    Var(String),
    Neg(Box<Expr>),
    Bin(String, Box<Expr>, Box<Expr>),
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Formula {
    Bool(bool),
    Cmp(String, Expr, Expr),
    Not(Box<Formula>),
    Bin(String, Box<Formula>, Box<Formula>),
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Contract {
    pub(crate) pre: Vec<Formula>,
    pub(crate) post: Vec<Formula>,
}
fn lex(s: &str) -> Result<Vec<String>> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = vec![];
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] == b'\\' {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(s[start..i].into());
            continue;
        }
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            out.push(s[start..i].into());
            continue;
        }
        let rest = &s[i..];
        if let Some(op) = ["==>", "&&", "||", "==", "!=", "<=", ">="]
            .into_iter()
            .find(|x| rest.starts_with(x))
        {
            out.push(op.into());
            i += op.len();
            continue;
        }
        if b"()+-*!<>;".contains(&b[i]) {
            out.push((b[i] as char).to_string());
            i += 1;
        } else {
            return Err(format!(
                "unsupported character at byte {i}: {:?}",
                rest.chars().next()
            ));
        }
    }
    Ok(out)
}
struct Parser {
    tokens: Vec<String>,
    i: usize,
    cn: bool,
    result_allowed: bool,
}
impl Parser {
    fn peek(&self) -> &str {
        self.tokens.get(self.i).map(String::as_str).unwrap_or("")
    }
    fn eat(&mut self, x: &str) -> bool {
        if self.peek() == x {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn need(&mut self, x: &str) -> Result<()> {
        if self.eat(x) {
            Ok(())
        } else {
            Err(format!(
                "expected {x:?} at token {}, found {:?}",
                self.i,
                self.peek()
            ))
        }
    }
    fn term(&mut self, min: u8) -> Result<Expr> {
        let mut lhs = if self.eat("-") {
            Expr::Neg(Box::new(self.term(3)?))
        } else if self.eat("(") {
            let e = self.term(0)?;
            self.need(")")?;
            e
        } else {
            let t = self.peek().to_owned();
            self.i += 1;
            if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                if t.len() > 1 && t.starts_with('0') {
                    return Err(
                        "leading-zero literals are unsupported (possible source octal)".into(),
                    );
                }
                Expr::Lit(t)
            } else if t == "\\result" {
                if !self.result_allowed {
                    return Err(
                        "ACSL \\result is allowed only in ensures or standalone post assertions"
                            .into(),
                    );
                }
                Expr::Var("$result".into())
            } else if t
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && !["true", "false", "requires", "ensures"].contains(&t.as_str())
            {
                Expr::Var(t)
            } else {
                return Err(format!("expected integer term, found {t:?}"));
            }
        };
        loop {
            let op = self.peek().to_owned();
            let prec = match op.as_str() {
                "+" | "-" => 1,
                "*" => 2,
                _ => break,
            };
            if prec < min {
                break;
            }
            self.i += 1;
            let rhs = self.term(prec + 1)?;
            lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }
    fn formula(&mut self, min: u8) -> Result<Formula> {
        let mut lhs = if self.eat("!") {
            let operand = if self.eat("(") {
                let f = self.formula(0)?;
                self.need(")")?;
                f
            } else if self.peek() == "!"
                || self.peek() == if self.cn { "true" } else { "\\true" }
                || self.peek() == if self.cn { "false" } else { "\\false" }
            {
                self.formula(4)?
            } else {
                return Err("negation requires a parenthesized formula or Boolean constant".into());
            };
            Formula::Not(Box::new(operand))
        } else if self.eat(if self.cn { "true" } else { "\\true" }) {
            Formula::Bool(true)
        } else if self.eat(if self.cn { "false" } else { "\\false" }) {
            Formula::Bool(false)
        } else {
            // Parentheses may group either arithmetic or a proposition. Backtrack only
            // over the complete comparison parser, never skip source tokens.
            let start = self.i;
            let cmp = (|| {
                let a = self.term(0)?;
                let op = self.peek().to_owned();
                if !["==", "!=", "<", "<=", ">", ">="].contains(&op.as_str()) {
                    return Err("expected integer comparison".into());
                }
                self.i += 1;
                Ok(Formula::Cmp(op, a, self.term(0)?))
            })();
            match cmp {
                Ok(f) => f,
                Err(err) => {
                    self.i = start;
                    if self.eat("(") {
                        let f = self.formula(0)?;
                        self.need(")")?;
                        f
                    } else {
                        return Err(err);
                    }
                }
            }
        };
        loop {
            let op = self.peek().to_owned();
            let prec = match op.as_str() {
                "==>" if !self.cn => 1,
                "||" => 2,
                "&&" => 3,
                _ => break,
            };
            if prec < min {
                break;
            }
            self.i += 1;
            let rhs = self.formula(if op == "==>" { prec } else { prec + 1 })?;
            lhs = Formula::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }
}
fn unwrap_annotation(s: &str) -> Result<&str> {
    let s = s.trim();
    if let Some(s) = s.strip_prefix("/*@") {
        s.strip_suffix("@*/")
            .or_else(|| s.strip_suffix("*/"))
            .ok_or_else(|| "unterminated annotation".into())
    } else {
        Ok(s)
    }
}
pub(crate) fn parse(s: &str, cn: bool, contract: bool) -> Result<Contract> {
    let mut p = Parser {
        tokens: lex(unwrap_annotation(s)?)?,
        i: 0,
        cn,
        result_allowed: !cn && !contract,
    };
    let mut c = Contract {
        pre: vec![],
        post: vec![],
    };
    if contract {
        while !p.peek().is_empty() {
            let pre = if p.eat("requires") {
                true
            } else if p.eat("ensures") {
                false
            } else {
                return Err(format!("unsupported contract clause {:?}", p.peek()));
            };
            p.result_allowed = !cn && !pre;
            let f = p.formula(0)?;
            p.need(";")?;
            if pre {
                c.pre.push(f);
            } else {
                c.post.push(f);
            }
        }
        if c.pre.is_empty() && c.post.is_empty() {
            return Err("empty contract".into());
        }
    } else {
        c.post.push(p.formula(0)?);
    }
    if !p.peek().is_empty() {
        return Err(format!("unexpected token {:?} at {}", p.peek(), p.i));
    }
    Ok(c)
}
fn quoted(s: &str) -> String {
    format!("{s:?}")
}
pub(crate) fn term(e: &Expr) -> String {
    match e {
        Expr::Lit(n) => format!("(.literal {n})"),
        Expr::Var(x) => format!("(.var {})", quoted(x)),
        Expr::Neg(a) => format!("(.sub (.literal 0) {})", term(a)),
        Expr::Bin(op, a, b) => format!(
            "(.{} {} {})",
            match op.as_str() {
                "+" => "add",
                "-" => "sub",
                "*" => "mul",
                _ => unreachable!(),
            },
            term(a),
            term(b)
        ),
    }
}
pub(crate) fn formula(f: &Formula) -> String {
    match f {
        Formula::Bool(b) => format!(".{}", if *b { "truth" } else { "falsity" }),
        Formula::Not(a) => format!("(.not {})", formula(a)),
        Formula::Bin(op, a, b) => format!(
            "(.{} {} {})",
            match op.as_str() {
                "&&" => "and",
                "||" => "or",
                "==>" => "implies",
                _ => unreachable!(),
            },
            formula(a),
            formula(b)
        ),
        Formula::Cmp(op, a, b) => {
            let (name, a, b, neg) = match op.as_str() {
                "==" => ("eq", a, b, false),
                "!=" => ("eq", a, b, true),
                "<" => ("lt", a, b, false),
                "<=" => ("le", a, b, false),
                ">" => ("lt", b, a, false),
                ">=" => ("le", b, a, false),
                _ => unreachable!(),
            };
            let s = format!("(.{name} {} {})", term(a), term(b));
            if neg { format!("(.not {s})") } else { s }
        }
    }
}
fn conjunction(fs: &[Formula]) -> String {
    fs.iter().rev().fold(".truth".into(), |rest, f| {
        format!("(.and {} {rest})", formula(f))
    })
}
fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() != 3
        || !["acsl", "cn"].contains(&args[0].as_str())
        || !["assertion", "contract"].contains(&args[1].as_str())
    {
        return Err("usage: assertion-lean <acsl|cn> <assertion|contract> <FILE|->".into());
    }
    let s = if args[2] == "-" {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| e.to_string())?;
        s
    } else {
        fs::read_to_string(&args[2]).map_err(|e| e.to_string())?
    };
    let c = parse(&s, args[0] == "cn", args[1] == "contract")?;
    println!("import Silmaril.Cerberus.Assertion.Pure\n\nopen Silmaril.Cerberus.Assertion.Pure\n");
    if args[1] == "contract" {
        println!(
            "def translatedRequires : Formula := {}\ndef translatedEnsures : Formula := {}",
            conjunction(&c.pre),
            conjunction(&c.post)
        );
    } else {
        println!(
            "def translatedAssertion : Formula := {}",
            formula(&c.post[0])
        );
    }
    for name in if args[1] == "contract" {
        vec!["translatedRequires", "translatedEnsures"]
    } else {
        vec!["translatedAssertion"]
    } {
        println!(
            "\ndef {name}Goal (ρ : Env) : Prop := {name}.leanGoal ρ\n\ntheorem {name}Goal_correct (ρ : Env) :\n    {name}Goal ρ ↔ {name}.holds ρ :=\n  Formula.leanGoal_correct ρ {name}"
        );
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("assertion-lean: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precedence() {
        let c = parse("x + 2 * y <= 10 && !(z == 3)", true, false).unwrap();
        assert_eq!(
            formula(&c.post[0]),
            "(.and (.le (.add (.var \"x\") (.mul (.literal 2) (.var \"y\"))) (.literal 10)) (.not (.eq (.var \"z\") (.literal 3))))"
        );
    }
    #[test]
    fn grouped_arithmetic_and_logic() {
        assert!(parse("((x + 1) < y || x == 0) && y >= -5", true, false).is_ok());
    }
    #[test]
    fn acsl_contract() {
        let c = parse(
            r"/*@ requires x >= 0; requires y > 0; ensures x + y > x; */",
            false,
            true,
        )
        .unwrap();
        assert_eq!(c.pre.len(), 2);
        assert_eq!(c.post.len(), 1);
    }
    #[test]
    fn cn_contract() {
        assert!(parse("/*@ requires x >= 0; ensures x == x; @*/", true, true).is_ok());
    }
    #[test]
    fn cn_return_is_an_explicit_environment_key() {
        let c = parse("ensures return == x + 1;", true, true).unwrap();
        assert_eq!(
            formula(&c.post[0]),
            "(.eq (.var \"return\") (.add (.var \"x\") (.literal 1)))"
        );
        // Elaboration gives this spelling no special machine typing or state
        // access: a client must map the key to an observed return value.
        assert_ne!(
            parse("return == x", true, false).unwrap(),
            parse("result == x", true, false).unwrap()
        );
    }
    #[test]
    fn acsl_result_is_reserved_post_state_key() {
        let c = parse(r"ensures \result == x + 1;", false, true).unwrap();
        assert_eq!(
            formula(&c.post[0]),
            "(.eq (.var \"$result\") (.add (.var \"x\") (.literal 1)))"
        );
        assert!(parse(r"\result > 0", false, false).is_ok());
        assert_ne!(
            parse(r"\result == x", false, false).unwrap(),
            parse("result == x", false, false).unwrap()
        );
        for source in [
            r"requires \result == 0;",
            r"requires !(\result == 0); ensures x == 1;",
            r"ensures x == 1; requires \result == 0;",
        ] {
            assert!(parse(source, false, true).is_err(), "accepted {source}");
        }
        for contract in [false, true] {
            let source = if contract {
                r"ensures \result == x;"
            } else {
                r"\result == x"
            };
            assert!(parse(source, true, contract).is_err());
        }
        for source in [r"\result() == 0", r"\result_extra == 0", "$result == 0"] {
            assert!(parse(source, false, false).is_err(), "accepted {source}");
        }
    }
    #[test]
    fn rejects_ambiguous_leading_zero_literals() {
        for source in ["x == 00042", "x == 000", "x == 010"] {
            assert!(parse(source, false, false).is_err());
            assert!(parse(source, true, false).is_err());
        }
        assert!(parse("x == 0", true, false).is_ok());
    }
    #[test]
    fn booleans_and_implication() {
        assert!(parse(r"\true ==> (x == 1 ==> \false)", false, false).is_ok());
        assert!(parse("true || false", true, false).is_ok());
        assert!(parse("true ==> false", true, false).is_err());
    }
    #[test]
    fn negation_requires_unambiguous_boolean_operand() {
        for source in ["!x == 0", "!x < y", "!(x) == 0", "!true == false"] {
            assert!(parse(source, true, false).is_err(), "accepted {source}");
        }
        for source in ["!(x == 0)", "!true", "!!false", "!(x == 0 || y == 1)"] {
            assert!(parse(source, true, false).is_ok(), "rejected {source}");
        }
    }
    #[test]
    fn rejects_every_unsupported_obligation() {
        for s in [
            "requires x == 1; assigns x;",
            "requires x == 1; ensures take v = Owned<int>(p);",
            r"ensures \old(x) == x;",
            "ensures *p == 1;",
            "behavior foo: ensures x == 1;",
            "requires x == 1; garbage",
        ] {
            assert!(parse(s, false, true).is_err(), "accepted {s}");
        }
    }
    #[test]
    fn rejects_lossy_terms_and_injection() {
        for s in [
            "x / 2 == 1",
            "x % 2 == 1",
            "x == 0; x == 1",
            "x == 1 trailing",
            "x == 1 /* ignored */",
            "f(x) == 1",
            "x == 0x10",
            "x == 1u",
            "x == 1.0",
            "x == 1\nend Injected",
            "\"x\" == 1",
            "x == 1 ∧ x == 2",
            "",
            "x",
            "x < y < z",
        ] {
            assert!(parse(s, true, false).is_err(), "accepted {s}");
        }
    }
    #[test]
    fn integer_literals_have_no_machine_bound() {
        assert!(parse("x == 9999999999999999999999999999999999999999", true, false).is_ok());
    }
    #[test]
    fn annotation_must_consume_everything() {
        assert!(parse("/*@ x == 1 */ int x;", false, false).is_err());
        assert!(parse("/*@ x == 1", false, false).is_err());
        assert!(parse("", false, true).is_err());
    }
    #[test]
    fn identifier_strings_are_safe() {
        assert_eq!(
            term(&Expr::Var("end_namespace_123".into())),
            "(.var \"end_namespace_123\")"
        );
        assert!(parse("x\\\" == 1", true, false).is_err());
    }
}
