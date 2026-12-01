use crate::{Arithmetic, Comparison, Contract, Expr, Formula, Logic, Natural};
type ParseResult<T> = std::result::Result<T, String>;
fn lex(s: &str) -> ParseResult<Vec<String>> {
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
    fn need(&mut self, x: &str) -> ParseResult<()> {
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
    fn term(&mut self, min: u8) -> ParseResult<Expr> {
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
                Expr::Lit(Natural::new(t).map_err(|e| e.to_string())?)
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
            lhs = Expr::Bin(
                match op.as_str() {
                    "+" => Arithmetic::Add,
                    "-" => Arithmetic::Subtract,
                    "*" => Arithmetic::Multiply,
                    _ => unreachable!(),
                },
                Box::new(lhs),
                Box::new(rhs),
            );
        }
        Ok(lhs)
    }
    fn formula(&mut self, min: u8) -> ParseResult<Formula> {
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
                Ok(Formula::Cmp(
                    match op.as_str() {
                        "==" => Comparison::Equal,
                        "!=" => Comparison::NotEqual,
                        "<" => Comparison::Less,
                        "<=" => Comparison::LessEqual,
                        ">" => Comparison::Greater,
                        ">=" => Comparison::GreaterEqual,
                        _ => unreachable!(),
                    },
                    a,
                    self.term(0)?,
                ))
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
            lhs = Formula::Bin(
                match op.as_str() {
                    "&&" => Logic::And,
                    "||" => Logic::Or,
                    "==>" => Logic::Implies,
                    _ => unreachable!(),
                },
                Box::new(lhs),
                Box::new(rhs),
            );
        }
        Ok(lhs)
    }
}
fn unwrap_annotation(s: &str) -> ParseResult<&str> {
    let s = s.trim();
    if let Some(s) = s.strip_prefix("/*@") {
        s.strip_suffix("@*/")
            .or_else(|| s.strip_suffix("*/"))
            .ok_or_else(|| "unterminated annotation".into())
    } else {
        Ok(s)
    }
}
pub(crate) fn parse_impl(s: &str, cn: bool, contract: bool) -> ParseResult<Contract> {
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
