//! Untrusted HOL proof writing through checked certificate callbacks.
//!
//! This crate never constructs a theorem. Native sessions and WASM guests use
//! exactly the same procedures; every callback result is a claimed proof CID
//! until the receiving host authenticates and replays it. Implication is the
//! ordinary Boolean term `(all[p,q] = p)`, and negation is implication to false.

use serde_json::{Value, json};

pub mod list_foundation;
pub mod logic;
pub mod nat_foundation;
pub mod totalized;
pub mod totalized_nonempty;
pub mod typedef;

/// Canonical spelling of mathematical term fields in untrusted fixture data.
/// Term wrappers are separate domains: each complete term is normalized once.
/// This helper validates no types and grants no authentication or proof authority.
pub fn canonical_syntax(value: &Value) -> Value {
    if value["$type"]
        .as_str()
        .is_some_and(|tag| tag.starts_with("vc.cov.tm#"))
    {
        let term = covalence_lib_dasl::Value::from_json(&value.to_string())
            .expect("proof writer syntax has a DASL debugging representation");
        let canonical = covalence_lib_term::canonicalize(&term);
        return serde_json::from_str(&canonical.to_json().expect("canonical term debugging JSON"))
            .expect("canonical term debugging JSON is valid");
    }
    match value {
        Value::Array(values) => Value::Array(values.iter().map(canonical_syntax).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), canonical_syntax(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// One named certificate result. A name and string grant no theorem authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedProof {
    /// Stable userspace rule/example name.
    pub name: String,
    /// Claimed certificate CID; the host must replay it before displaying proof.
    pub proof: String,
}

/// Small certificate-writing facade over an untrusted inference callback.
/// It propagates the first callback failure and never substitutes JSON judgments
/// or successful execution for checked inference.
pub struct Hol<'a, E> {
    infer: &'a mut dyn FnMut(&str) -> Result<String, E>,
}

impl<'a, E> Hol<'a, E> {
    /// Borrow a native or guest callback accepting a debugging certificate.
    pub fn new(infer: &'a mut dyn FnMut(&str) -> Result<String, E>) -> Self {
        Self { infer }
    }

    /// Submit one certificate; returned strings still require host replay.
    pub fn submit(&mut self, certificate: &Value) -> Result<String, E> {
        (self.infer)(&certificate.to_string())
    }

    /// Identity with the proposition retained as its explicit assumption.
    pub fn identity(&mut self, term: &Value) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#id", "term":term}))
    }

    /// Checked conjunction projection.
    pub fn project(&mut self, premise: &str, index: usize) -> Result<String, E> {
        self.submit(
            &json!({"$type":"vc.cov.proof#allElim", "premise":link(premise), "index":index}),
        )
    }

    /// Checked conjunction introduction, requiring a common explicit context.
    pub fn conjoin(&mut self, premises: &[String]) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#allIntro", "premises":premises.iter().map(|p| link(p)).collect::<Vec<_>>()}))
    }

    /// Derive `Gamma |- p imp q` from `all[Gamma,p] |- q`. The procedure
    /// constructs both directions and uses checked deduction antisymmetry.
    /// The callback verifies the supplied premise and exact context nesting.
    pub fn implication_intro(
        &mut self,
        gamma: &Value,
        p: &Value,
        q: &Value,
        premise: &str,
    ) -> Result<String, E> {
        let assumed_p = self.identity(&all(&[gamma.clone(), p.clone()]))?;
        let p_proof = self.project(&assumed_p, 1)?;
        let conjunction = self.conjoin(&[p_proof, premise.to_owned()])?;
        let assumed_pq = self.identity(&all(&[gamma.clone(), all(&[p.clone(), q.clone()])]))?;
        let pq = self.project(&assumed_pq, 1)?;
        let other_direction = self.project(&pq, 0)?;
        self.submit(&json!({"$type":"vc.cov.proof#deductAntisym", "left":link(&conjunction), "right":link(&other_direction)}))
    }

    /// Derive implication elimination through equality modus ponens and
    /// conjunction projection. Both premises must have the same context.
    pub fn implication_elim(&mut self, implication: &str, antecedent: &str) -> Result<String, E> {
        let reversed =
            self.submit(&json!({"$type":"vc.cov.proof#eqSymm", "premise":link(implication)}))?;
        let conjunction = self.submit(&json!({"$type":"vc.cov.proof#eqMp", "equation":link(&reversed), "premise":link(antecedent)}))?;
        self.project(&conjunction, 1)
    }

    /// Prove a propositional tautology by ordinary checked Bool case steps.
    /// At each leaf, checked computation must return true. This procedure is
    /// deliberately untrusted: a bad variable list or a false formula fails in
    /// the kernel rather than producing a purported tautology theorem.
    pub fn propositional(&mut self, proposition: &Value, variables: &[Value]) -> Result<String, E> {
        if let Some((variable, rest)) = variables.split_first() {
            let when_true =
                self.propositional(&substitute_literal(proposition, variable, true), rest)?;
            let when_false =
                self.propositional(&substitute_literal(proposition, variable, false), rest)?;
            self.submit(&json!({"$type":"vc.cov.proof#boolCases", "var":variable, "term":proposition, "whenTrue":link(&when_true), "whenFalse":link(&when_false)}))
        } else {
            let truth = self.submit(&json!({"$type":"vc.cov.proof#truth"}))?;
            if proposition == &boolean(true) {
                return Ok(truth);
            }
            let reduction =
                self.submit(&json!({"$type":"vc.cov.proof#termReduce", "term":proposition}))?;
            let reversed =
                self.submit(&json!({"$type":"vc.cov.proof#eqSymm", "premise":link(&reduction)}))?;
            self.submit(&json!({"$type":"vc.cov.proof#eqMp", "equation":link(&reversed), "premise":link(&truth)}))
        }
    }

    fn propositional_examples(&mut self) -> Result<Vec<NamedProof>, E> {
        let p = variable("p", &bool_type());
        let q = variable("q", &bool_type());
        let context = all(&[p.clone(), imp(&p, &q)]);
        let assumptions = self.identity(&context)?;
        let antecedent = self.project(&assumptions, 0)?;
        let implication = self.project(&assumptions, 1)?;
        let modus_ponens = self.implication_elim(&implication, &antecedent)?;
        let double_negation = self.propositional(
            &equal(&[not(&not(&p)), p.clone()]),
            std::slice::from_ref(&p),
        )?;
        let de_morgan = self.propositional(
            &equal(&[not(&all(&[p.clone(), q.clone()])), or(&not(&p), &not(&q))]),
            &[p.clone(), q.clone()],
        )?;
        let excluded_middle = self.propositional(&or(&p, &not(&p)), &[p])?;
        Ok(vec![
            named("modus_ponens", modus_ponens),
            named("double_negation", double_negation),
            named("de_morgan", de_morgan),
            named("excluded_middle", excluded_middle),
        ])
    }
}

/// Produce several propositional examples through one checked-callback flow.
/// Exact assumptions are retained; double negation and excluded middle use the
/// explicitly declared classical builtin-Bool exhaustiveness rule.
pub fn prove_propositional<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    Hol::new(&mut infer).propositional_examples()
}

/// Produce the initial HOL library as multiple named proof certificates.
/// This is also the shared procedure for `hol.wasm`. It includes derived
/// implication/conjunction rules, propositional proofs, and concrete wrappers
/// demonstrating equality, quantification, congruence, type instantiation,
/// extensionality and checked-witness choice. See the crate README for limits.
pub fn run_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let p = variable("p", &bool_type());
    let q = variable("q", &bool_type());
    let a = type_variable("A");
    let x = variable("x", &a);
    let y = variable("y", &a);
    let z = variable("z", &a);
    let mut proofs = vec![named("identity", hol.identity(&p)?)];

    let conjunction = hol.identity(&all(&[p.clone(), q.clone()]))?;
    let q_proof = hol.project(&conjunction, 1)?;
    let p_proof = hol.project(&conjunction, 0)?;
    proofs.push(named("conjunction_swap", hol.conjoin(&[q_proof, p_proof])?));

    let xy = equal(&[x.clone(), y.clone()]);
    let equality = hol.identity(&xy)?;
    proofs.push(named(
        "equality_symmetry",
        hol.submit(&json!({"$type":"vc.cov.proof#eqSymm", "premise":link(&equality)}))?,
    ));
    let equations = hol.identity(&all(&[xy.clone(), equal(&[y.clone(), z.clone()])]))?;
    let first = hol.project(&equations, 0)?;
    let second = hol.project(&equations, 1)?;
    proofs.push(named(
        "equality_transitivity",
        hol.submit(
            &json!({"$type":"vc.cov.proof#eqTrans", "left":link(&first), "right":link(&second)}),
        )?,
    ));

    let gamma = all(&[]);
    let assumed = hol.identity(&all(&[gamma.clone(), p.clone()]))?;
    let p_from_context = hol.project(&assumed, 1)?;
    let implication = hol.implication_intro(&gamma, &p, &p, &p_from_context)?;
    proofs.push(named("implication_introduction", implication));

    let universal = forall(&x, &equal(&[x.clone(), x.clone()]));
    let universal_proof = hol.identity(&universal)?;
    proofs.push(named(
        "forall_specialization",
        hol.submit(
            &json!({"$type":"vc.cov.proof#forallElim", "premise":link(&universal_proof), "arg":y}),
        )?,
    ));
    let reflexivity = hol.submit(&json!({"$type":"vc.cov.proof#eqRefl", "term":x}))?;
    proofs.push(named(
        "forall_generalization",
        hol.submit(
            &json!({"$type":"vc.cov.proof#forallIntro", "premise":link(&reflexivity), "var":x}),
        )?,
    ));
    proofs.push(named(
        "lambda_congruence",
        hol.submit(
            &json!({"$type":"vc.cov.proof#lambdaCong", "premise":link(&reflexivity), "var":x}),
        )?,
    ));
    proofs.push(named("type_instantiation", hol.submit(&json!({"$type":"vc.cov.proof#typeInst", "premise":link(&reflexivity), "types":{"A":nat_type()}}))?));

    let f = variable("f", &function_type(&a, &a));
    let g = variable("g", &function_type(&a, &a));
    let function_context = equal(&[f.clone(), g.clone()]);
    let functions = hol.identity(&function_context)?;
    let arguments =
        hol.submit(&json!({"$type":"vc.cov.proof#eqRefl", "term":x, "lhs":function_context}))?;
    let application = hol.submit(&json!({"$type":"vc.cov.proof#appCong", "function":link(&functions), "argument":link(&arguments)}))?;
    proofs.push(named("application_congruence", application.clone()));
    proofs.push(named(
        "functional_extensionality",
        hol.submit(&json!({"$type":"vc.cov.proof#funExt", "premise":link(&application), "var":x}))?,
    ));

    let n = variable("n", &nat_type());
    let zero = json!({"$type":"vc.cov.tm#natLit", "value":{"$bytes":""}});
    let witness = hol.submit(&json!({"$type":"vc.cov.proof#eqRefl", "term":zero}))?;
    proofs.push(named("choice_witness", hol.submit(&json!({"$type":"vc.cov.proof#choose", "premise":link(&witness), "var":n, "body":equal(&[n.clone(), n.clone()]), "witness":zero}))?));

    let mut propositional = hol.propositional_examples()?;
    // This is the same derived procedure; expose its HOL-facing conventional name.
    let modus = propositional[0].proof.clone();
    proofs.push(named("implication_elimination", modus));
    proofs.append(&mut propositional);
    Ok(proofs)
}

fn named(name: &str, proof: String) -> NamedProof {
    NamedProof {
        name: name.to_owned(),
        proof,
    }
}

fn link(proof: &str) -> Value {
    json!({"$link":proof})
}

/// Boolean type syntax.
pub fn bool_type() -> Value {
    json!({"$type":"vc.cov.ty#bool"})
}
/// Builtin natural type syntax.
pub fn nat_type() -> Value {
    json!({"$type":"vc.cov.ty#nat"})
}
/// A named type-variable syntax value.
pub fn type_variable(name: &str) -> Value {
    json!({"$type":"vc.cov.ty#var", "name":name})
}
/// Function type syntax; the receiving kernel validates its use.
pub fn function_type(domain: &Value, codomain: &Value) -> Value {
    json!({"$type":"vc.cov.ty#fun", "dom":domain, "cod":codomain})
}
/// Named typed variable syntax.
pub fn variable(name: &str, ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#var", "name":name, "ty":ty})
}
/// Boolean literal syntax.
pub fn boolean(value: bool) -> Value {
    json!({"$type":"vc.cov.tm#boolLit", "value":value})
}
/// Ordered conjunction syntax, preserving explicit context nesting.
pub fn all(arguments: &[Value]) -> Value {
    json!({"$type":"vc.cov.tm#all", "args":arguments})
}
/// Equality-class syntax; the kernel checks operand types and arity.
pub fn equal(arguments: &[Value]) -> Value {
    json!({"$type":"vc.cov.tm#eq", "args":arguments})
}
/// The canonical implication body `(all[p,q] = p)`.
pub fn imp(p: &Value, q: &Value) -> Value {
    equal(&[all(&[p.clone(), q.clone()]), p.clone()])
}
/// Negation as implication to false.
pub fn not(p: &Value) -> Value {
    imp(p, &boolean(false))
}
/// Disjunction via negation and conjunction.
pub fn or(p: &Value, q: &Value) -> Value {
    not(&all(&[not(p), not(q)]))
}
/// Universal quantifier syntax.
pub fn forall(variable: &Value, body: &Value) -> Value {
    json!({"$type":"vc.cov.tm#forall", "var":variable, "body":body})
}

// Literal substitution introduces no free variables and therefore cannot
// capture a binder. Typed variable identity and binder shadowing are preserved.
fn substitute_literal(term: &Value, variable: &Value, value: bool) -> Value {
    if term == variable {
        return boolean(value);
    }
    match term {
        Value::Array(args) => Value::Array(
            args.iter()
                .map(|arg| substitute_literal(arg, variable, value))
                .collect(),
        ),
        Value::Object(fields) => {
            let binds_variable = fields.get("var") == Some(variable)
                && fields
                    .get("$type")
                    .and_then(Value::as_str)
                    .is_some_and(|tag| {
                        matches!(
                            tag,
                            "vc.cov.tm#forall" | "vc.cov.tm#lambda" | "vc.cov.tm#select"
                        )
                    });
            Value::Object(
                fields
                    .iter()
                    .map(|(key, field)| {
                        let result = if key == "var" || (key == "body" && binds_variable) {
                            field.clone()
                        } else {
                            substitute_literal(field, variable, value)
                        };
                        (key.clone(), result)
                    })
                    .collect(),
            )
        }
        _ => term.clone(),
    }
}
