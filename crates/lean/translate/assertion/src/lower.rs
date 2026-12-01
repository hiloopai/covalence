use crate::{Arithmetic, Comparison, Contract, Error, Expr, Formula, Logic, Mode};
use covalence_proof_ir::{Declaration, DeclarationKind, Module, Name, Parameter, Sort, Term};
fn name(parts: &[&str]) -> Name {
    Name::new(parts.iter().copied()).expect("fixed, nonempty names")
}
fn global(parts: &[&str]) -> Term {
    Term::Global(name(parts))
}
fn ctor(ty: &str, constructor: &str, arguments: Vec<Term>) -> Term {
    Term::Constructor {
        name: name(&[ty, constructor]),
        arguments,
    }
}
/// Lower integer syntax to constructors in the Silmaril pure-assertion profile.
pub fn lower_expr(expr: &Expr) -> Term {
    match expr {
        Expr::Lit(n) => ctor("Term", "literal", vec![Term::Natural(n.clone())]),
        Expr::Var(s) => ctor("Term", "var", vec![Term::String(s.clone())]),
        Expr::Neg(a) => ctor(
            "Term",
            "sub",
            vec![
                ctor("Term", "literal", vec![Term::Natural(0u64.into())]),
                lower_expr(a),
            ],
        ),
        Expr::Bin(op, a, b) => ctor(
            "Term",
            match op {
                Arithmetic::Add => "add",
                Arithmetic::Subtract => "sub",
                Arithmetic::Multiply => "mul",
            },
            vec![lower_expr(a), lower_expr(b)],
        ),
    }
}
/// Lower a proposition to constructors in the Silmaril pure-assertion profile.
pub fn lower_formula(formula: &Formula) -> Term {
    match formula {
        Formula::Bool(b) => ctor("Formula", if *b { "truth" } else { "falsity" }, vec![]),
        Formula::Not(f) => ctor("Formula", "not", vec![lower_formula(f)]),
        Formula::Bin(op, a, b) => ctor(
            "Formula",
            match op {
                Logic::And => "and",
                Logic::Or => "or",
                Logic::Implies => "implies",
            },
            vec![lower_formula(a), lower_formula(b)],
        ),
        Formula::Cmp(op, a, b) => {
            let (constructor, a, b) = match op {
                Comparison::Equal | Comparison::NotEqual => ("eq", a, b),
                Comparison::Less => ("lt", a, b),
                Comparison::LessEqual => ("le", a, b),
                Comparison::Greater => ("lt", b, a),
                Comparison::GreaterEqual => ("le", b, a),
            };
            let body = ctor("Formula", constructor, vec![lower_expr(a), lower_expr(b)]);
            if *op == Comparison::NotEqual {
                ctor("Formula", "not", vec![body])
            } else {
                body
            }
        }
    }
}
/// Lower a sequence to a right-associated conjunction ending in truth.
pub fn lower_conjunction(formulas: &[Formula]) -> Term {
    formulas
        .iter()
        .rev()
        .fold(ctor("Formula", "truth", vec![]), |rest, f| {
            ctor("Formula", "and", vec![lower_formula(f), rest])
        })
}
/// Build definitions and explicit correctness proof terms independently of a printer.
///
/// The selected library profile is Silmaril's mathematical-integer assertion
/// library. Other provers need corresponding library symbols and proofs.
pub fn lower(contract: &Contract, mode: Mode) -> Result<Module, Error> {
    let values = match mode {
        Mode::Assertion if contract.pre.is_empty() && contract.post.len() == 1 => {
            vec![("translatedAssertion", lower_formula(&contract.post[0]))]
        }
        Mode::Contract if !contract.pre.is_empty() || !contract.post.is_empty() => vec![
            ("translatedRequires", lower_conjunction(&contract.pre)),
            ("translatedEnsures", lower_conjunction(&contract.post)),
        ],
        _ => {
            return Err(Error {
                message: "contract does not match the requested input mode".into(),
            });
        }
    };
    let mut module = Module::new(name(&["TranslatedAssertion"]));
    module
        .imports
        .push(name(&["Silmaril", "Cerberus", "Assertion", "Pure"]));
    module
        .opens
        .push(name(&["Silmaril", "Cerberus", "Assertion", "Pure"]));
    for (decl, value) in values {
        module.declarations.push(Declaration {
            kind: DeclarationKind::Definition,
            name: name(&[decl]),
            parameters: vec![],
            ty: global(&["Formula"]),
            value,
        });
        let goal = format!("{decl}Goal");
        let params = || {
            vec![Parameter {
                name: "ρ".into(),
                ty: global(&["Env"]),
            }]
        };
        let rho = || Term::Local("ρ".into());
        let call = |symbol: Term, args: Vec<Term>| Term::apply(symbol, args);
        module.declarations.push(Declaration {
            kind: DeclarationKind::Definition,
            name: name(&[&goal]),
            parameters: params(),
            ty: Term::Sort(Sort::Prop),
            value: call(
                global(&["Formula", "leanGoal"]),
                vec![rho(), global(&[decl])],
            ),
        });
        module.declarations.push(Declaration {
            kind: DeclarationKind::Theorem,
            name: name(&[&format!("{goal}_correct")]),
            parameters: params(),
            ty: call(
                global(&["Iff"]),
                vec![
                    call(global(&[&goal]), vec![rho()]),
                    call(global(&["Formula", "holds"]), vec![rho(), global(&[decl])]),
                ],
            ),
            value: call(
                global(&["Formula", "leanGoal_correct"]),
                vec![rho(), global(&[decl])],
            ),
        });
    }
    Ok(module)
}
