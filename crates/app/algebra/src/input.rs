//! Mathematical surface syntax, kept separate from Nat elaboration and proofs.
//!
//! Parsing proposes syntax only. An equation is a goal and cannot add an
//! assumption. No floating point or signed arithmetic enters this layer.

use crate::{Algebra, Json, Nat, Result, invalid};

const MAX_BYTES: usize = 2048;
const MAX_NODES: usize = 128;
const MAX_DEPTH: usize = 24;
const MAX_DIGITS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ast {
    Variable(char),
    Natural(String),
    Add(Box<Ast>, Box<Ast>),
    Multiply(Box<Ast>, Box<Ast>),
    Power(Box<Ast>, Box<Ast>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub lhs: Ast,
    pub goal: Option<Ast>,
}

/// The elaboration boundary lets future numeric domains share the input UI.
#[derive(Clone, Copy, Debug)]
pub enum Domain {
    Nat,
}

struct Parser<'a> {
    bytes: &'a [u8],
    cursor: usize,
    nodes: usize,
}

impl Parser<'_> {
    fn peek(&mut self) -> Option<u8> {
        while self
            .bytes
            .get(self.cursor)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.cursor += 1;
        }
        self.bytes.get(self.cursor).copied()
    }

    fn error(&self, message: &str) -> crate::Error {
        invalid(format!("{message} at column {}", self.cursor + 1))
    }

    fn expression(&mut self, minimum: u8, depth: usize) -> Result<Ast> {
        if depth > MAX_DEPTH {
            return Err(self.error("input is too deeply nested"));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(self.error("input has too many terms"));
        }
        let mut lhs = match self.peek() {
            Some(letter) if letter.is_ascii_alphabetic() => {
                self.cursor += 1;
                Ast::Variable(char::from(letter))
            }
            Some(digit) if digit.is_ascii_digit() => {
                let start = self.cursor;
                while self.bytes.get(self.cursor).is_some_and(u8::is_ascii_digit) {
                    self.cursor += 1;
                }
                if self.cursor - start > MAX_DIGITS {
                    return Err(self.error("natural numeral is too long"));
                }
                let digits =
                    std::str::from_utf8(&self.bytes[start..self.cursor]).expect("ASCII digits");
                Ast::Natural(digits.into())
            }
            Some(b'(') => {
                self.cursor += 1;
                let inside = self.expression(0, depth + 1)?;
                if self.peek() != Some(b')') {
                    return Err(self.error("expected a closing parenthesis"));
                }
                self.cursor += 1;
                inside
            }
            Some(b'-') => {
                return Err(self.error("negative numbers and subtraction are unsupported in Nat"));
            }
            Some(b'.') => return Err(self.error("nonintegral decimals are unsupported in Nat")),
            Some(b'/') => return Err(self.error("division is unsupported in Nat")),
            _ => return Err(self.error("expected a variable, natural numeral or parenthesis")),
        };
        loop {
            let operator = self.peek();
            let (left, right, implicit) = match operator {
                Some(b'+') => (1, 2, false),
                Some(b'*') => (3, 4, false),
                Some(b'^') => (5, 5, false), // Powers associate to the right.
                Some(next)
                    if next.is_ascii_alphabetic() || next.is_ascii_digit() || next == b'(' =>
                {
                    (3, 4, true)
                }
                Some(b'-') => {
                    return Err(
                        self.error("negative numbers and subtraction are unsupported in Nat")
                    );
                }
                Some(b'.') => return Err(self.error("nonintegral decimals are unsupported in Nat")),
                Some(b'/') => return Err(self.error("division is unsupported in Nat")),
                _ => break,
            };
            if left < minimum {
                break;
            }
            if !implicit {
                self.cursor += 1;
            }
            let rhs = Box::new(self.expression(right, depth + 1)?);
            lhs = match operator {
                Some(b'+') => Ast::Add(Box::new(lhs), rhs),
                Some(b'^') => Ast::Power(Box::new(lhs), rhs),
                _ => Ast::Multiply(Box::new(lhs), rhs),
            };
        }
        Ok(lhs)
    }
}

pub fn parse(text: &str) -> Result<Parsed> {
    if text.len() > MAX_BYTES {
        return Err(invalid("mathematical input is too long"));
    }
    let mut parser = Parser {
        bytes: text.as_bytes(),
        cursor: 0,
        nodes: 0,
    };
    let lhs = parser.expression(0, 0)?;
    let goal = if parser.peek() == Some(b'=') {
        parser.cursor += 1;
        Some(parser.expression(0, 0)?)
    } else {
        None
    };
    if parser.peek().is_some() {
        return Err(parser.error("unexpected input"));
    }
    // Left-associated chains also need a depth bound before curried elaboration.
    let mut pending = vec![(&lhs, 0)];
    if let Some(goal) = &goal {
        pending.push((goal, 0));
    }
    while let Some((ast, depth)) = pending.pop() {
        if depth > MAX_DEPTH {
            return Err(invalid("input is too deeply nested"));
        }
        if let Ast::Add(left, right) | Ast::Multiply(left, right) | Ast::Power(left, right) = ast {
            pending.extend([(left.as_ref(), depth + 1), (right.as_ref(), depth + 1)]);
        }
    }
    Ok(Parsed { lhs, goal })
}

pub fn elaborate(app: &mut Algebra, ast: &Ast, domain: Domain) -> Result<Json> {
    match domain {
        Domain::Nat => match ast {
            Ast::Variable(letter) => app.symbol(&letter.to_string(), None),
            Ast::Natural(digits) => {
                let number = digits
                    .parse::<Nat>()
                    .map_err(|_| invalid("invalid natural numeral"))?;
                Ok(covalence_math_nat::literal(&number))
            }
            Ast::Add(left, right) | Ast::Multiply(left, right) | Ast::Power(left, right) => {
                let left = elaborate(app, left, domain)?;
                let right = elaborate(app, right, domain)?;
                Ok(match ast {
                    Ast::Add(..) => app.add(&left, &right),
                    Ast::Multiply(..) => app.mul(&left, &right),
                    Ast::Power(..) => app.pow(&left, &right),
                    _ => unreachable!(),
                })
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventional_input_preserves_association_and_goal_syntax() {
        let x = Ast::Variable('x');
        assert_eq!(
            parse("xx").unwrap().lhs,
            Ast::Multiply(Box::new(x.clone()), Box::new(x.clone()))
        );
        assert_eq!(
            parse("2x").unwrap().lhs,
            Ast::Multiply(Box::new(Ast::Natural("2".into())), Box::new(x))
        );
        assert!(parse("(x+y)(x+yz^2+3)(2+z)").is_ok());
        assert!(parse("(x+y)^2=x^2+2xy+y^2").unwrap().goal.is_some());
        assert!(
            matches!(parse("x^y^z").unwrap().lhs, Ast::Power(_, exponent) if matches!(*exponent, Ast::Power(..)))
        );
        assert_ne!(parse("(x+y)+z").unwrap(), parse("x+(y+z)").unwrap());
    }

    #[test]
    fn unsupported_domains_and_malformed_or_excessive_input_are_rejected() {
        for text in [
            "", "-1", "x-y", "2.5x", "x/2", "x=", "x=y=z", "(x+y", "x+", "x_1", "x**y",
        ] {
            assert!(parse(text).is_err(), "accepted {text}");
        }
        assert!(parse(&format!("{}x{}", "(".repeat(25), ")".repeat(25))).is_err());
        assert!(parse(&"x+".repeat(129)).is_err());
        assert!(parse(&"9".repeat(257)).is_err());
        assert!(parse("9007199254740993").is_ok());
    }

    #[test]
    fn goals_and_parse_failures_preserve_the_explicit_assumptions_and_history() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let context = app.context.clone();
        let laws = app.laws.clone();
        let started = app.start_input("x+y=y+x")?;
        assert_eq!(app.context, context);
        assert_eq!(app.laws, laws);
        assert_eq!(started["receipt"]["judgment"]["lhs"], context);
        assert_eq!(
            started["receipt"]["judgment"]["rhs"],
            crate::eq(&app.start, &app.start)
        );
        assert_eq!(started["goal_reached"], false);
        let before = app.snapshot(None)?;
        for invalid in ["x+", "-1", "2.5", "x/2", "x=y=z"] {
            assert!(app.preview_input(invalid).is_err());
            assert!(app.start_input(invalid).is_err());
            assert!(app.next_input(&app.current.clone(), invalid).is_err());
            assert_eq!(app.snapshot(None)?["receipt"], before["receipt"]);
            assert_eq!(app.snapshot(None)?["history"], before["history"]);
        }
        assert!(app.next_input("unknown", "x+y").is_err());
        assert!(app.next_input(&app.current.clone(), "x+y=x").is_err());
        let result = app.next_input(&app.current.clone(), "y+x")?;
        assert_eq!(result["goal_reached"], true);
        assert_eq!(result["receipt"]["judgment"]["lhs"], context);
        assert_eq!(
            result["receipt"]["judgment"]["rhs"],
            crate::eq(&app.start, &app.goal)
        );
        assert_eq!(app.replay_fresh(None)?, result["receipt"]);
        let before = app.snapshot(None)?;
        assert!(app.next_input(&app.current.clone(), "x").is_err());
        assert_eq!(app.snapshot(None)?["receipt"], before["receipt"]);
        assert_eq!(app.snapshot(None)?["history"], before["history"]);
        Ok(())
    }

    #[test]
    fn square_and_double_are_bidirectional_checked_conversions_of_compound_terms() -> Result<()> {
        for (name, text, expanded) in [
            ("square", "(x+y)^2", "(x+y)(x+y)"),
            ("double", "2(x+y)", "(x+y)+(x+y)"),
        ] {
            let mut app = Algebra::new("basic")?;
            let context = app.context.clone();
            let laws = app.laws.clone();
            app.start_input(text)?;
            let expected = app.preview_input(expanded)?["expression"]["text"].clone();
            let result = app.rewrite_law(&app.current.clone(), &[], name, "forward")?;
            assert_eq!(result["expression"]["text"], expected);
            assert_eq!(result["receipt"]["judgment"]["lhs"], context);
            assert_eq!(app.laws, laws);
            assert_eq!(app.replay_fresh(None)?, result["receipt"]);
            let result = app.rewrite_law(&app.current.clone(), &[], name, "reverse")?;
            assert_eq!(crate::key(app.term(None)?), crate::key(&app.start));
            assert_eq!(result["receipt"]["judgment"]["lhs"], context);
            assert_eq!(app.replay_fresh(None)?, result["receipt"]);
            let exported = app.export(None)?;
            assert_eq!(exported["receipt"], result["receipt"]);
            assert_eq!(
                app.run_component(exported["component_cid"].as_str().unwrap())?["receipt"],
                result["receipt"]
            );
        }
        Ok(())
    }

    #[test]
    fn conversions_use_structural_identity_and_preserve_an_outer_selected_term() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        app.start_input("z+x^2")?;
        let result = app.convert_at(&app.current.clone(), &[1], "square", "forward")?;
        assert_eq!(result["expression"]["text"], "(z + (x × x))");
        assert_eq!(app.replay_fresh(None)?, result["receipt"]);
        app.start_input("x+y")?;
        let before = app.snapshot(None)?;
        assert!(
            app.convert_at(&app.current.clone(), &[], "double", "reverse")
                .is_err()
        );
        assert_eq!(app.snapshot(None)?["history"], before["history"]);
        let a = app.symbol("a-identity", Some("x"))?;
        let b = app.symbol("b-identity", Some("x"))?;
        app.seed_input(app.mul(&a, &b), Json::Null)?;
        assert!(
            app.convert_at(&app.current.clone(), &[], "square", "reverse")
                .is_err()
        );
        app.seed_input(app.add(&a, &b), Json::Null)?;
        assert!(
            app.convert_at(&app.current.clone(), &[], "double", "reverse")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn decimal_naturals_are_elaborated_exactly_without_runtime_floats() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let parsed = app.start_input("9007199254740993+1")?;
        assert_eq!(
            parsed["expression"]["tree"]["children"][0]["value"],
            "9007199254740993"
        );
        let result = app.next_input(&app.current.clone(), "9007199254740994")?;
        assert_eq!(result["expression"]["tree"]["value"], "9007199254740994");
        assert_eq!(app.replay_fresh(None)?, result["receipt"]);
        Ok(())
    }
}
