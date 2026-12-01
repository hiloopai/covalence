//! Totalized subtypes written entirely through ordinary checked certificates.
//!
//! The original predicate needs no caller witness or emptiness decision. Its
//! totalization is a new exact nominal identity; it never relabels an old type.

use crate::totalized_nonempty::{TotalizedNonemptiness, syntax};
use crate::typedef::{TypedefProofs, application, lambda};
use crate::{
    Hol, NamedProof, all, bool_type, equal, forall, function_type, imp, not, or, type_variable,
    variable,
};
use serde_json::{Value, json};

/// Proof claims returned by the proof-producing wrapper; receiving hosts replay
/// every address before granting theorem authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotalSubtypeProofs {
    /// Exact assumption-free `T_P (epsilon P)` certificate and its syntax.
    pub nonempty: TotalizedNonemptiness,
    /// The unchanged ordinary HOL typedef certificates.
    pub ordinary: TypedefProofs,
}

/// Useful projection and contextual laws, all ordinary replayable certificates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotalSubtypeLaws {
    pub target_composite: String,
    pub fixed_iff_totalized: String,
    pub projection_idempotent: String,
    pub projection_composite: String,
    pub image_totalized: String,
    pub empty_source_identity: String,
    pub empty_composite_identity: String,
    pub inhabited_predicate: String,
    pub inhabited_image: String,
    pub inhabited_characteristic: String,
    pub pointwise_fixed: String,
}

impl TotalSubtypeLaws {
    /// Stable names shared by native result maps and the multiple-result guest.
    pub fn named(&self) -> [(&'static str, &str); 11] {
        [
            ("target_composite", &self.target_composite),
            ("fixed_iff_totalized", &self.fixed_iff_totalized),
            ("projection_idempotent", &self.projection_idempotent),
            ("projection_composite", &self.projection_composite),
            ("image_totalized", &self.image_totalized),
            ("empty_source_identity", &self.empty_source_identity),
            ("empty_composite_identity", &self.empty_composite_identity),
            ("inhabited_predicate", &self.inhabited_predicate),
            ("inhabited_image", &self.inhabited_image),
            ("inhabited_characteristic", &self.inhabited_characteristic),
            ("pointwise_fixed", &self.pointwise_fixed),
        ]
    }
}

impl<E> Hol<'_, E> {
    /// Construct `T_P`, prove its nonemptiness, and invoke the existing ordinary
    /// rule. The duplicated source annotation is checked by actual applications.
    pub fn total_subtype(
        &mut self,
        name: &str,
        predicate: &Value,
        source: &Value,
    ) -> Result<TotalSubtypeProofs, E> {
        let nonempty = self.totalized_nonemptiness(predicate, source)?;
        let ordinary = self.new_basic_type_definition(name, &nonempty.proof)?;
        Ok(TotalSubtypeProofs { nonempty, ordinary })
    }

    /// Derive the laws using checked handles supplied by a host. Wrong handles,
    /// types or contexts fail ordinary congruence and equality checks. Composition
    /// `f;g` means first `f`, then `g`; hence `R` is `abs;rep`.
    pub fn total_subtype_laws(
        &mut self,
        proofs: &TotalSubtypeProofs,
        source: &Value,
        ty: &Value,
        abs: &Value,
        rep: &Value,
    ) -> Result<TotalSubtypeLaws, E> {
        let s = LawSyntax::new(&proofs.nonempty, source, ty, abs, rep);
        let abs_rep_a = self.forall_elim(&proofs.ordinary.abs_rep, &s.a)?;
        let target_composite = self.lambda_congruence(&abs_rep_a, &s.a)?;
        let characteristic_x = self.forall_elim(&proofs.ordinary.rep_abs, &s.x)?;
        let reversed = self.symmetry(&characteristic_x)?;
        let fixed_iff_totalized = self.forall_intro(&reversed, &s.x)?;

        // abs(rep(abs x)) = abs x, followed by rep congruence.
        let abs_rep_abs_x = self.forall_elim(&proofs.ordinary.abs_rep, &s.abs_x)?;
        let rep_refl = self.reflexivity(rep, None)?;
        let idempotent_x = self.application_congruence(&rep_refl, &abs_rep_abs_x)?;
        let projection_composite = self.lambda_congruence(&idempotent_x, &s.x)?;
        let projection_idempotent = self.forall_intro(&idempotent_x, &s.x)?;

        // Every representation is fixed, so the characteristic law gives T_P.
        let fixed_rep_a = self.application_congruence(&rep_refl, &abs_rep_a)?;
        let characteristic_rep_a = self.forall_elim(&proofs.ordinary.rep_abs, &s.rep_a)?;
        let reversed = self.symmetry(&characteristic_rep_a)?;
        let image_a = self.equality_mp(&reversed, &fixed_rep_a)?;
        let image_totalized = self.forall_intro(&image_a, &s.a)?;

        let h = not(&proofs.nonempty.existence);
        let h_context = all(&[all(&[]), h.clone()]);
        let assumed = self.identity(&h_context)?;
        let h_proof = self.project(&assumed, 1)?;
        let p_atom = variable("$law_p", &bool_type());
        let h_atom = variable("$law_h", &bool_type());
        let introduction = self.boolean_tautology(
            &imp(&h_atom, &or(&p_atom, &h_atom)),
            &[(p_atom.clone(), s.px.clone()), (h_atom, h.clone())],
        )?;
        let introduction = self.weaken(&introduction, &h)?;
        let body = self.implication_elim(&introduction, &h_proof)?;
        let beta = self.beta(&s.tx, Some(&h_context))?;
        let reverse_beta = self.symmetry(&beta)?;
        let totalized_x = self.equality_mp(&reverse_beta, &body)?;
        let characteristic = self.weaken(&characteristic_x, &h)?;
        let empty_fixed_x = self.equality_mp(&characteristic, &totalized_x)?;
        let empty_composite_identity = self.lambda_congruence(&empty_fixed_x, &s.x)?;
        let empty_source_identity = self.forall_intro(&empty_fixed_x, &s.x)?;

        // In the inhabited context T_P x = P x, with the context retained.
        let e = &proofs.nonempty.existence;
        let e_context = all(&[all(&[]), e.clone()]);
        let assumed = self.identity(&e_context)?;
        let e_proof = self.project(&assumed, 1)?;
        let e_atom = variable("$law_e", &bool_type());
        let equivalence = self.boolean_tautology(
            &imp(
                &e_atom,
                &equal(&[or(&p_atom, &not(&e_atom)), p_atom.clone()]),
            ),
            &[(p_atom.clone(), s.px.clone()), (e_atom, e.clone())],
        )?;
        let equivalence = self.weaken(&equivalence, e)?;
        let body_equivalence = self.implication_elim(&equivalence, &e_proof)?;
        let beta = self.beta(&s.tx, Some(&e_context))?;
        let equivalence_x = self.transitivity(&beta, &body_equivalence)?;
        let inhabited_predicate = self.forall_intro(&equivalence_x, &s.x)?;
        let equivalence_a = self.forall_elim(&inhabited_predicate, &s.rep_a)?;
        let image = self.weaken(&image_a, e)?;
        let original_image = self.equality_mp(&equivalence_a, &image)?;
        let inhabited_image = self.forall_intro(&original_image, &s.a)?;
        let reversed_equivalence = self.symmetry(&equivalence_x)?;
        let characteristic = self.weaken(&characteristic_x, e)?;
        let original_characteristic = self.transitivity(&reversed_equivalence, &characteristic)?;
        let inhabited_characteristic = self.forall_intro(&original_characteristic, &s.x)?;

        // Pointwise P x alone is enough. Discharge and quantify the full law.
        let p_context = all(&[all(&[]), s.px.clone()]);
        let assumed = self.identity(&p_context)?;
        let px_proof = self.project(&assumed, 1)?;
        let h_atom = variable("$law_h", &bool_type());
        let introduction = self.boolean_tautology(
            &imp(&p_atom, &or(&p_atom, &h_atom)),
            &[(p_atom, s.px.clone()), (h_atom, h)],
        )?;
        let introduction = self.weaken(&introduction, &s.px)?;
        let body = self.implication_elim(&introduction, &px_proof)?;
        let beta = self.beta(&s.tx, Some(&p_context))?;
        let reverse_beta = self.symmetry(&beta)?;
        let totalized_x = self.equality_mp(&reverse_beta, &body)?;
        let characteristic = self.weaken(&characteristic_x, &s.px)?;
        let pointwise = self.equality_mp(&characteristic, &totalized_x)?;
        let conditional = self.implication_intro(&all(&[]), &s.px, &s.fixed, &pointwise)?;
        let pointwise_fixed = self.forall_intro(&conditional, &s.x)?;
        Ok(TotalSubtypeLaws {
            target_composite,
            fixed_iff_totalized,
            projection_idempotent,
            projection_composite,
            image_totalized,
            empty_source_identity,
            empty_composite_identity,
            inhabited_predicate,
            inhabited_image,
            inhabited_characteristic,
            pointwise_fixed,
        })
    }

    fn lambda_congruence(&mut self, premise: &str, var: &Value) -> Result<String, E> {
        self.submit(
            &json!({"$type":"vc.cov.proof#lambdaCong","premise":{"$link":premise},"var":var}),
        )
    }
}

struct LawSyntax {
    x: Value,
    a: Value,
    px: Value,
    tx: Value,
    abs_x: Value,
    rep_a: Value,
    rx: Value,
    rrx: Value,
    fixed: Value,
    target: Value,
}
impl LawSyntax {
    fn new(
        n: &TotalizedNonemptiness,
        source: &Value,
        ty: &Value,
        abs: &Value,
        rep: &Value,
    ) -> Self {
        let x = variable("v", source);
        let a = variable("a", ty);
        let px = application(&n.original_predicate, &x, &bool_type());
        let tx = application(&n.totalized_predicate, &x, &bool_type());
        let abs_x = application(abs, &x, ty);
        let rep_a = application(rep, &a, source);
        let rx = application(rep, &abs_x, source);
        let rrx = application(rep, &application(abs, &rx, ty), source);
        let fixed = equal(&[rx.clone(), x.clone()]);
        let target = application(abs, &rep_a, ty);
        Self {
            x,
            a,
            px,
            tx,
            abs_x,
            rep_a,
            rx,
            rrx,
            fixed,
            target,
        }
    }
    fn statements(&self, n: &TotalizedNonemptiness) -> [(&'static str, Value, Value); 11] {
        let empty = all(&[]);
        let h_context = all(&[empty.clone(), not(&n.existence)]);
        let e_context = all(&[empty.clone(), n.existence.clone()]);
        let ta = application(&n.totalized_predicate, &self.rep_a, &bool_type());
        let pa = application(&n.original_predicate, &self.rep_a, &bool_type());
        [
            (
                "target_composite",
                empty.clone(),
                equal(&[lambda(&self.a, &self.target), lambda(&self.a, &self.a)]),
            ),
            (
                "fixed_iff_totalized",
                empty.clone(),
                forall(&self.x, &equal(&[self.fixed.clone(), self.tx.clone()])),
            ),
            (
                "projection_idempotent",
                empty.clone(),
                forall(&self.x, &equal(&[self.rrx.clone(), self.rx.clone()])),
            ),
            (
                "projection_composite",
                empty.clone(),
                equal(&[lambda(&self.x, &self.rrx), lambda(&self.x, &self.rx)]),
            ),
            ("image_totalized", empty.clone(), forall(&self.a, &ta)),
            (
                "empty_source_identity",
                h_context.clone(),
                forall(&self.x, &self.fixed),
            ),
            (
                "empty_composite_identity",
                h_context,
                equal(&[lambda(&self.x, &self.rx), lambda(&self.x, &self.x)]),
            ),
            (
                "inhabited_predicate",
                e_context.clone(),
                forall(&self.x, &equal(&[self.tx.clone(), self.px.clone()])),
            ),
            ("inhabited_image", e_context.clone(), forall(&self.a, &pa)),
            (
                "inhabited_characteristic",
                e_context,
                forall(&self.x, &equal(&[self.px.clone(), self.fixed.clone()])),
            ),
            (
                "pointwise_fixed",
                empty,
                forall(&self.x, &imp(&self.px, &self.fixed)),
            ),
        ]
    }
}

/// Fixed examples used by native and actual WASM certificate writers.
#[derive(Clone, Debug)]
pub struct TotalizedExample {
    pub name: &'static str,
    pub prefix: &'static str,
    pub parameters: &'static [&'static str],
    pub predicate: Value,
    pub source: Value,
    descriptor_cid: String,
    abs_cid: String,
    rep_cid: String,
}
impl TotalizedExample {
    pub fn nonempty_syntax(&self) -> TotalizedNonemptiness {
        syntax(&self.predicate, &self.source)
    }
    pub fn totalized_predicate(&self) -> Value {
        self.nonempty_syntax().totalized_predicate
    }
    pub fn witness(&self) -> Value {
        self.nonempty_syntax().witness
    }
    pub fn descriptor(&self) -> Value {
        json!({"$type":"vc.cov.def#typedef","name":self.name,"params":self.parameters,"predicate":crate::canonical_syntax(&self.nonempty_syntax().totalized_predicate)})
    }
    pub fn descriptor_cid(&self) -> &str {
        &self.descriptor_cid
    }
    pub fn type_application(&self, arguments: &[Value]) -> Value {
        json!({"$type":"vc.cov.ty#app","op":{"$link":self.descriptor_cid.to_string()},"arity":self.parameters.len(),"args":arguments})
    }
    fn arguments(&self) -> Vec<Value> {
        self.parameters.iter().map(|p| type_variable(p)).collect()
    }
    pub fn generic_type(&self) -> Value {
        self.type_application(&self.arguments())
    }
    fn declaration(&self, role: &str, domain: &Value, codomain: &Value) -> Value {
        json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{}:{role}", self.descriptor_cid),"params":self.parameters,"ty":function_type(domain,codomain)})
    }
    pub fn abs_declaration(&self) -> Value {
        self.declaration("abs", &self.source, &self.generic_type())
    }
    pub fn rep_declaration(&self) -> Value {
        self.declaration("rep", &self.generic_type(), &self.source)
    }
    pub fn abs(&self) -> Value {
        constant(
            &self.abs_cid,
            &self.arguments(),
            &function_type(&self.source, &self.generic_type()),
        )
    }
    pub fn rep(&self) -> Value {
        constant(
            &self.rep_cid,
            &self.arguments(),
            &function_type(&self.generic_type(), &self.source),
        )
    }
    fn statements(&self) -> Vec<(&'static str, Value, Value)> {
        let n = self.nonempty_syntax();
        let ty = self.generic_type();
        let abs = self.abs();
        let rep = self.rep();
        let x = variable("x", &ty);
        let y = variable("y", &self.source);
        let mut result = vec![
            (
                "nonempty",
                all(&[]),
                application(&n.totalized_predicate, &n.witness, &bool_type()),
            ),
            (
                "abs_rep",
                all(&[]),
                forall(
                    &x,
                    &equal(&[
                        application(&abs, &application(&rep, &x, &self.source), &ty),
                        x.clone(),
                    ]),
                ),
            ),
            (
                "characteristic",
                all(&[]),
                forall(
                    &y,
                    &equal(&[
                        application(&n.totalized_predicate, &y, &bool_type()),
                        equal(&[
                            application(&rep, &application(&abs, &y, &ty), &self.source),
                            y.clone(),
                        ]),
                    ]),
                ),
            ),
        ];
        result.extend(LawSyntax::new(&n, &self.source, &ty, &abs, &rep).statements(&n));
        result
    }
}

fn constant(cid: &str, arguments: &[Value], ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid},"tys":arguments,"ty":ty})
}

pub fn examples() -> Vec<TotalizedExample> {
    let a = type_variable("A");
    let b = type_variable("B");
    let c = type_variable("C");
    let f = function_type(&a, &b);
    let r = variable("r", &a);
    let rb = variable("r", &bool_type());
    let rf = variable("r", &f);
    let z = variable("z", &c);
    vec![
        TotalizedExample {
            name: "TotalEmpty",
            prefix: "empty",
            parameters: &["A"],
            predicate: lambda(&r, &crate::boolean(false)),
            source: a.clone(),
            descriptor_cid: special::EMPTY_DEF_CID.to_string(),
            abs_cid: special::EMPTY_ABS_CID.to_string(),
            rep_cid: special::EMPTY_REP_CID.to_string(),
        },
        TotalizedExample {
            name: "TotalTrue",
            prefix: "true",
            parameters: &["A"],
            predicate: lambda(&r, &all(&[])),
            source: a,
            descriptor_cid: special::TRUE_DEF_CID.to_string(),
            abs_cid: special::TRUE_ABS_CID.to_string(),
            rep_cid: special::TRUE_REP_CID.to_string(),
        },
        TotalizedExample {
            name: "TotalBool",
            prefix: "proper_bool",
            parameters: &[],
            predicate: lambda(&rb, &rb),
            source: bool_type(),
            descriptor_cid: special::BOOL_DEF_CID.to_string(),
            abs_cid: special::BOOL_ABS_CID.to_string(),
            rep_cid: special::BOOL_REP_CID.to_string(),
        },
        TotalizedExample {
            name: "TotalHidden",
            prefix: "hidden",
            parameters: &["A", "B", "C"],
            predicate: lambda(&rf, &forall(&z, &equal(&[z.clone(), z.clone()]))),
            source: f,
            descriptor_cid: special::HIDDEN_DEF_CID.to_string(),
            abs_cid: special::HIDDEN_ABS_CID.to_string(),
            rep_cid: special::HIDDEN_REP_CID.to_string(),
        },
    ]
}

fn instantiations(examples: &[TotalizedExample]) -> Vec<(&'static str, usize, Value)> {
    let nat = crate::nat_type();
    vec![
        ("empty_bool", 0, json!({"A":bool_type()})),
        ("hidden_merged", 3, json!({"A":nat,"B":nat,"C":nat})),
        (
            "hidden_nested",
            3,
            json!({"A":examples[0].type_application(std::slice::from_ref(&nat)),"B":examples[1].type_application(&[bool_type()]),"C":examples[0].type_application(&[bool_type()])}),
        ),
        ("hidden_staged", 3, json!({"A":nat,"B":nat,"C":nat})),
    ]
}

/// Full ordered contexts and conclusions, not merely result labels or examples.
pub fn expected_sequents() -> Vec<(String, Value)> {
    let examples = examples();
    let mut results = Vec::new();
    for example in &examples {
        append_statements(&mut results, example.prefix, example.statements());
    }
    for (prefix, index, types) in instantiations(&examples) {
        append_statements(
            &mut results,
            prefix,
            examples[index]
                .statements()
                .into_iter()
                .map(|(suffix, lhs, rhs)| {
                    (
                        suffix,
                        instantiate_syntax(&lhs, &types),
                        instantiate_syntax(&rhs, &types),
                    )
                })
                .collect(),
        );
    }
    for example in &examples {
        append_statements(&mut results, example.prefix, branch_statements(example));
    }
    let source = type_variable("A");
    let q = variable("Q", &function_type(&source, &bool_type()));
    let n = syntax(&q, &source);
    results.push((
        "general_choice_nonempty".into(),
        judgment(
            &all(&[]),
            &forall(
                &q,
                &application(&n.totalized_predicate, &n.witness, &bool_type()),
            ),
        ),
    ));
    results.push((
        "general_choice_inhabited".into(),
        judgment(
            &all(&[]),
            &forall(
                &q,
                &imp(&n.existence, &application(&q, &n.witness, &bool_type())),
            ),
        ),
    ));
    results
        .into_iter()
        .map(|(name, value)| (name, crate::canonical_syntax(&value)))
        .collect()
}
fn judgment(lhs: &Value, rhs: &Value) -> Value {
    json!({"$type":"vc.cov.judgment","lhs":lhs,"rhs":rhs})
}
fn append_statements(
    out: &mut Vec<(String, Value)>,
    prefix: &str,
    statements: Vec<(&str, Value, Value)>,
) {
    for (suffix, lhs, rhs) in statements {
        out.push((
            format!("{prefix}_{suffix}"),
            json!({"$type":"vc.cov.judgment","lhs":lhs,"rhs":rhs}),
        ));
    }
}

/// The exact same reusable procedures run natively and inside `hol.wasm`.
pub fn run_totalized_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let examples = examples();
    let mut results = Vec::new();
    let mut base = Vec::new();
    let mut branches = Vec::new();
    for example in &examples {
        let p = hol.total_subtype(example.name, &example.predicate, &example.source)?;
        let laws = hol.total_subtype_laws(
            &p,
            &example.source,
            &example.generic_type(),
            &example.abs(),
            &example.rep(),
        )?;
        let mut named = vec![
            ("nonempty", p.nonempty.proof.clone()),
            ("abs_rep", p.ordinary.abs_rep.clone()),
            ("characteristic", p.ordinary.rep_abs.clone()),
        ];
        named.extend(
            laws.named()
                .into_iter()
                .map(|(name, proof)| (name, proof.to_owned())),
        );
        for (suffix, proof) in &named {
            results.push(NamedProof {
                name: format!("{}_{suffix}", example.prefix),
                proof: proof.clone(),
            });
        }
        base.push(named);
        branches.push((p, laws));
    }
    for (prefix, index, types) in instantiations(&examples) {
        for (suffix, proof) in &base[index] {
            let proof = if prefix == "hidden_staged" {
                let first = instantiate_proof(
                    &mut hol,
                    proof,
                    &json!({"A":type_variable("E"),"B":type_variable("F"),"C":type_variable("G")}),
                )?;
                instantiate_proof(
                    &mut hol,
                    &first,
                    &json!({"E":crate::nat_type(),"F":crate::nat_type(),"G":crate::nat_type()}),
                )?
            } else {
                instantiate_proof(&mut hol, proof, &types)?
            };
            results.push(NamedProof {
                name: format!("{prefix}_{suffix}"),
                proof,
            });
        }
    }
    for (example, (proofs, laws)) in examples.iter().zip(&branches) {
        for (suffix, proof) in branch_proofs(&mut hol, example, proofs, laws)? {
            results.push(NamedProof {
                name: format!("{}_{suffix}", example.prefix),
                proof,
            });
        }
    }
    let choice = hol.totalized_choice_principle(&type_variable("A"))?;
    results.push(NamedProof {
        name: "general_choice_nonempty".into(),
        proof: choice.nonempty,
    });
    results.push(NamedProof {
        name: "general_choice_inhabited".into(),
        proof: choice.inhabited,
    });
    Ok(results)
}

fn branch_statements(example: &TotalizedExample) -> Vec<(&'static str, Value, Value)> {
    let n = example.nonempty_syntax();
    let s = LawSyntax::new(
        &n,
        &example.source,
        &example.generic_type(),
        &example.abs(),
        &example.rep(),
    );
    let empty = all(&[]);
    if example.prefix == "empty" {
        vec![
            ("existence_false", empty.clone(), not(&n.existence)),
            (
                "global_source_identity",
                empty.clone(),
                forall(&s.x, &s.fixed),
            ),
            (
                "global_composite_identity",
                empty.clone(),
                equal(&[lambda(&s.x, &s.rx), lambda(&s.x, &s.x)]),
            ),
            (
                "original_exclusion",
                empty,
                forall(
                    &s.a,
                    &not(&application(&example.predicate, &s.rep_a, &bool_type())),
                ),
            ),
        ]
    } else {
        let mut out = vec![
            ("existence", empty.clone(), n.existence),
            (
                "global_image",
                empty.clone(),
                forall(
                    &s.a,
                    &application(&example.predicate, &s.rep_a, &bool_type()),
                ),
            ),
        ];
        if example.prefix == "proper_bool" {
            let false_rx = application(
                &example.rep(),
                &application(
                    &example.abs(),
                    &crate::boolean(false),
                    &example.generic_type(),
                ),
                &example.source,
            );
            out.push((
                "excludes_false",
                empty,
                not(&equal(&[false_rx, crate::boolean(false)])),
            ));
        }
        out
    }
}

fn branch_proofs<E>(
    hol: &mut Hol<'_, E>,
    example: &TotalizedExample,
    p: &TotalSubtypeProofs,
    laws: &TotalSubtypeLaws,
) -> Result<Vec<(&'static str, String)>, E> {
    let source = &example.source;
    let x = variable("x", source);
    let px = application(&example.predicate, &x, &bool_type());
    let atom = variable("$branch_p", &bool_type());
    if example.prefix == "empty" {
        let beta = hol.beta(&px, None)?;
        let negative = hol.boolean_tautology(
            &imp(&equal(&[atom.clone(), crate::boolean(false)]), &not(&atom)),
            &[(atom.clone(), px.clone())],
        )?;
        let not_px = hol.implication_elim(&negative, &beta)?;
        let n = hol.forall_intro(&not_px, &x)?;
        let universal = forall(&x, &not(&px));
        let double_negative =
            hol.boolean_tautology(&imp(&atom, &not(&not(&atom))), &[(atom, universal)])?;
        let h = hol.implication_elim(&double_negative, &n)?;
        let h_term = not(&p.nonempty.existence);
        let s = LawSyntax::new(
            &p.nonempty,
            source,
            &example.generic_type(),
            &example.abs(),
            &example.rep(),
        );
        let source_identity = remove_assumption(
            hol,
            &h_term,
            &forall(&s.x, &s.fixed),
            &laws.empty_source_identity,
            &h,
        )?;
        let composite_term = equal(&[lambda(&s.x, &s.rx), lambda(&s.x, &s.x)]);
        let composite_identity = remove_assumption(
            hol,
            &h_term,
            &composite_term,
            &laws.empty_composite_identity,
            &h,
        )?;
        let pa = application(&example.predicate, &s.rep_a, &bool_type());
        let beta = hol.beta(&pa, None)?;
        let atom = variable("$branch_p", &bool_type());
        let negative = hol.boolean_tautology(
            &imp(&equal(&[atom.clone(), crate::boolean(false)]), &not(&atom)),
            &[(atom, pa)],
        )?;
        let not_pa = hol.implication_elim(&negative, &beta)?;
        let exclusion = hol.forall_intro(&not_pa, &s.a)?;
        return Ok(vec![
            ("existence_false", h),
            ("global_source_identity", source_identity),
            ("global_composite_identity", composite_identity),
            ("original_exclusion", exclusion),
        ]);
    }
    let witness = if example.prefix == "proper_bool" {
        crate::boolean(true)
    } else {
        x.clone()
    };
    let pw = application(&example.predicate, &witness, &bool_type());
    let body = if example.prefix == "hidden" {
        let z = variable("z", &type_variable("C"));
        let reflexivity = hol.reflexivity(&z, None)?;
        hol.forall_intro(&reflexivity, &z)?
    } else if example.prefix == "proper_bool" {
        hol.submit(&json!({"$type":"vc.cov.proof#truth"}))?
    } else {
        hol.propositional(&all(&[]), &[])?
    };
    let beta = hol.beta(&pw, None)?;
    let reversed = hol.symmetry(&beta)?;
    let pw_proof = hol.equality_mp(&reversed, &body)?;
    // E = not N, where N is exactly the canonical universal nonmembership.
    let universal = forall(&x, &not(&px));
    let assumed = hol.identity(&all(&[all(&[]), universal.clone()]))?;
    let assumed = hol.project(&assumed, 1)?;
    let not_pw = hol.forall_elim(&assumed, &witness)?;
    let pw_under_n = hol.weaken(&pw_proof, &universal)?;
    let false_under_n = hol.implication_elim(&not_pw, &pw_under_n)?;
    let existence = hol.implication_intro(
        &all(&[]),
        &universal,
        &crate::boolean(false),
        &false_under_n,
    )?;
    let s = LawSyntax::new(
        &p.nonempty,
        source,
        &example.generic_type(),
        &example.abs(),
        &example.rep(),
    );
    let pa = application(&example.predicate, &s.rep_a, &bool_type());
    let global_image = remove_assumption(
        hol,
        &p.nonempty.existence,
        &forall(&s.a, &pa),
        &laws.inhabited_image,
        &existence,
    )?;
    let mut out = vec![
        ("existence", existence.clone()),
        ("global_image", global_image),
    ];
    if example.prefix == "proper_bool" {
        let characteristic = remove_assumption(
            hol,
            &p.nonempty.existence,
            &forall(&s.x, &equal(&[s.px.clone(), s.fixed.clone()])),
            &laws.inhabited_characteristic,
            &existence,
        )?;
        let characteristic = hol.forall_elim(&characteristic, &crate::boolean(false))?;
        let p_false = application(&example.predicate, &crate::boolean(false), &bool_type());
        let beta = hol.beta(&p_false, None)?;
        let reversed = hol.symmetry(&beta)?;
        let false_equals_fixed = hol.transitivity(&reversed, &characteristic)?;
        let fixed_equals_false = hol.symmetry(&false_equals_fixed)?;
        let fixed = equal(&[
            application(
                &example.rep(),
                &application(
                    &example.abs(),
                    &crate::boolean(false),
                    &example.generic_type(),
                ),
                source,
            ),
            crate::boolean(false),
        ]);
        let atom = variable("$branch_p", &bool_type());
        let negative = hol.boolean_tautology(
            &imp(&equal(&[atom.clone(), crate::boolean(false)]), &not(&atom)),
            &[(atom, fixed)],
        )?;
        out.push((
            "excludes_false",
            hol.implication_elim(&negative, &fixed_equals_false)?,
        ));
    }
    Ok(out)
}

fn remove_assumption<E>(
    hol: &mut Hol<'_, E>,
    assumption: &Value,
    conclusion: &Value,
    premise: &str,
    evidence: &str,
) -> Result<String, E> {
    let implication = hol.implication_intro(&all(&[]), assumption, conclusion, premise)?;
    hol.implication_elim(&implication, evidence)
}
fn instantiate_proof<E>(hol: &mut Hol<'_, E>, premise: &str, types: &Value) -> Result<String, E> {
    hol.submit(&json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":premise},"types":types}))
}
fn instantiate_type_syntax(value: &Value, types: &Value) -> Value {
    if value["$type"] == "vc.cov.ty#var"
        && let Some(replacement) = value["name"].as_str().and_then(|name| types.get(name))
    {
        return replacement.clone();
    }
    match value {
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|v| instantiate_type_syntax(v, types))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), instantiate_type_syntax(v, types)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

// Capture-avoiding type substitution for untrusted expected fixtures only.
// Canonical encoding erases the temporary binder spellings. Actual typeInst
// certificates and fresh replay check the resulting mathematical statements.
fn instantiate_syntax(value: &Value, types: &Value) -> Value {
    use std::collections::BTreeSet;
    fn is_binder(value: &Value) -> bool {
        matches!(
            value["$type"].as_str(),
            Some("vc.cov.tm#lambda" | "vc.cov.tm#forall" | "vc.cov.tm#select")
        )
    }
    fn collect(
        value: &Value,
        bound: &mut Vec<Value>,
        free: &mut Vec<Value>,
        names: &mut BTreeSet<String>,
    ) {
        if value["$type"] == "vc.cov.tm#var" {
            names.insert(value["name"].as_str().unwrap().to_owned());
            if !bound.contains(value) && !free.contains(value) {
                free.push(value.clone());
            }
        } else if is_binder(value) {
            let var = value["var"].clone();
            names.insert(var["name"].as_str().unwrap().to_owned());
            bound.push(var);
            collect(&value["body"], bound, free, names);
            bound.pop();
        } else {
            match value {
                Value::Array(v) => {
                    for item in v {
                        collect(item, bound, free, names)
                    }
                }
                Value::Object(fields) => {
                    for item in fields.values() {
                        collect(item, bound, free, names)
                    }
                }
                _ => {}
            }
        }
    }
    fn walk(
        value: &Value,
        types: &Value,
        bound: &mut Vec<(Value, Value)>,
        free: &[Value],
        names: &mut BTreeSet<String>,
    ) -> Value {
        if value["$type"] == "vc.cov.tm#var" {
            return bound
                .iter()
                .rev()
                .find(|(old, _)| old == value)
                .map(|(_, new)| new.clone())
                .unwrap_or_else(|| instantiate_type_syntax(value, types));
        }
        if is_binder(value) {
            let old = value["var"].clone();
            let mut new = instantiate_type_syntax(&old, types);
            if free.contains(&new) || bound.iter().any(|(_, current)| current == &new) {
                let mut name = old["name"].as_str().unwrap().to_owned();
                while names.contains(&name) {
                    name.push('\'');
                }
                names.insert(name.clone());
                new["name"] = name.into();
            }
            bound.push((old, new.clone()));
            let body = walk(&value["body"], types, bound, free, names);
            bound.pop();
            let mut result = value.clone();
            result["var"] = new;
            result["body"] = body;
            return result;
        }
        if value["$type"] == "vc.cov.tm#app" {
            let function = walk(&value["fn"], types, bound, free, names);
            let argument = walk(&value["arg"], types, bound, free, names);
            return application(
                &function,
                &argument,
                &instantiate_type_syntax(&value["ty"], types),
            );
        }
        match value {
            Value::Array(v) => Value::Array(
                v.iter()
                    .map(|v| walk(v, types, bound, free, names))
                    .collect(),
            ),
            Value::Object(fields) => {
                if value["$type"]
                    .as_str()
                    .is_some_and(|tag| tag.starts_with("vc.cov.ty#") || tag == "vc.cov.tm#const")
                {
                    return instantiate_type_syntax(value, types);
                }
                Value::Object(
                    fields
                        .iter()
                        .map(|(k, v)| (k.clone(), walk(v, types, bound, free, names)))
                        .collect(),
                )
            }
            _ => value.clone(),
        }
    }
    let mut names = BTreeSet::new();
    let mut free = Vec::new();
    collect(value, &mut vec![], &mut free, &mut names);
    let free = free
        .iter()
        .map(|v| instantiate_type_syntax(v, types))
        .collect::<Vec<_>>();
    walk(value, types, &mut vec![], &free, &mut names)
}

/// Fixed declaration identities asserted against canonical Value hashes.
pub mod special;
