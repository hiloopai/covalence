//! Natural numbers carved out of the fixed infinite type by a least predicate.
//!
//! This is untrusted proof-writing code. The only nonconservative dependency is
//! the kernel's one sealed infinity fact; membership, the ordinary typedef laws,
//! constructors and induction are certificates using the existing HOL rules.
//! No builtin Nat term, literal, induction or recursion occurs in this module.

use crate::typedef::{TypedefProofs, application, lambda};
use crate::{Hol, NamedProof, all, bool_type, equal, forall, function_type, imp, not, variable};
use proof::{Proof, Writer};
use serde_json::{Value, json};

pub mod arithmetic;
pub mod cases;
pub mod evaluation;
pub mod iter;
pub mod library;
pub(crate) mod proof;
pub mod recursion;
pub mod special;

/// The inspected reference source, a semantic guide rather than proof authority.
pub const HOL_LIGHT_SOURCE_COMMIT: &str = "233b83c3202370e03c54de2bd090e4d34f677e91";

/// The fixed Ind type. Its descriptor must be authenticated by the receiver.
pub fn ind_type() -> Value {
    json!({"$type":"vc.cov.ty#app","op":{"$link":special::IND_TYPE_CID.to_string()},"arity":0,"args":[]})
}
fn exists(var: &Value, body: &Value) -> Value {
    not(&forall(var, &not(body)))
}
fn select(var: &Value, body: &Value) -> Value {
    json!({"$type":"vc.cov.tm#select","var":var,"body":body})
}
fn apply_ind(function: &Value, arg: &Value) -> Value {
    application(function, arg, &ind_type())
}
fn predicate_at(predicate: &Value, arg: &Value) -> Value {
    application(predicate, arg, &bool_type())
}
fn constant(cid: &str, ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid},"tys":[],"ty":ty})
}

/// Exact infinity syntax: an injective Ind endomap omitting an Ind element.
/// Existentials and implication are their ordinary classical Boolean encodings.
pub fn infinity_statement() -> Value {
    let ind = ind_type();
    let f = variable("f", &function_type(&ind, &ind));
    exists(&f, &infinite_function_property(&f))
}
fn injectivity(function: &Value) -> Value {
    let ind = ind_type();
    let x = variable("x", &ind);
    let y = variable("y", &ind);
    forall(
        &x,
        &forall(
            &y,
            &imp(
                &equal(&[apply_ind(function, &x), apply_ind(function, &y)]),
                &equal(&[x.clone(), y.clone()]),
            ),
        ),
    )
}
fn omission_term(function: &Value, zero: &Value) -> Value {
    let x = variable("x", &ind_type());
    forall(&x, &not(&equal(&[apply_ind(function, &x), zero.clone()])))
}
fn infinite_function_property(function: &Value) -> Value {
    let z = variable("z", &ind_type());
    all(&[
        injectivity(function),
        exists(&z, &omission_term(function, &z)),
    ])
}

/// Choice-derived representation successor; choice is used only after replaying
/// the exact infinity fact and deriving its inhabited predicate.
pub fn ind_successor_body() -> Value {
    let ind = ind_type();
    let f = variable("f", &function_type(&ind, &ind));
    select(&f, &infinite_function_property(&f))
}
/// Authenticated ordinary definition of the choice-derived Ind successor.
pub fn ind_successor() -> Value {
    constant(
        &special::IND_SUCC_DEF_CID.to_string(),
        &function_type(&ind_type(), &ind_type()),
    )
}
/// Choice-derived element outside the successor image.
pub fn ind_zero_body() -> Value {
    let z = variable("z", &ind_type());
    select(&z, &omission_term(&ind_successor(), &z))
}
/// Authenticated ordinary definition of the choice-derived Ind zero.
pub fn ind_zero() -> Value {
    constant(&special::IND_ZERO_DEF_CID.to_string(), &ind_type())
}
fn closed_condition(predicate: &Value, zero: &Value, successor: &Value, source: &Value) -> Value {
    let i = variable("i", source);
    all(&[
        predicate_at(predicate, zero),
        forall(
            &i,
            &imp(
                &predicate_at(predicate, &i),
                &predicate_at(predicate, &application(successor, &i, source)),
            ),
        ),
    ])
}
/// The direct least closed predicate, without a generic inductive framework or
/// totalization: `lambda i. forall P. closed(P) implies P(i)`.
pub fn representation_predicate() -> Value {
    let ind = ind_type();
    let i = variable("i", &ind);
    let p = variable("P", &function_type(&ind, &bool_type()));
    lambda(
        &i,
        &forall(
            &p,
            &imp(
                &closed_condition(&p, &ind_zero(), &ind_successor(), &ind),
                &predicate_at(&p, &i),
            ),
        ),
    )
}
/// Canonical ordinary typedef descriptor. Its actual witness is proved `N(z)`.
pub fn descriptor() -> Value {
    crate::canonical_syntax(
        &json!({"$type":"vc.cov.def#typedef","name":"Nat","params":[],"predicate":representation_predicate()}),
    )
}
/// The new nominal Nat, distinct from the legacy builtin natural type.
pub fn nat_type() -> Value {
    json!({"$type":"vc.cov.ty#app","op":{"$link":special::NAT_TYPE_CID.to_string()},"arity":0,"args":[]})
}
/// Canonical typedef abstraction declaration.
pub fn abs_declaration() -> Value {
    json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{}:abs",special::NAT_TYPE_CID.to_string()),"params":[],"ty":function_type(&ind_type(),&nat_type())})
}
/// Canonical typedef representation declaration.
pub fn rep_declaration() -> Value {
    json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{}:rep",special::NAT_TYPE_CID.to_string()),"params":[],"ty":function_type(&nat_type(),&ind_type())})
}
/// Authenticated abstraction constant. An address alone grants no typedef law.
pub fn abstraction() -> Value {
    constant(
        &special::NAT_ABS_CID.to_string(),
        &function_type(&ind_type(), &nat_type()),
    )
}
/// Authenticated representation constant.
pub fn representation() -> Value {
    constant(
        &special::NAT_REP_CID.to_string(),
        &function_type(&nat_type(), &ind_type()),
    )
}
fn abs(i: &Value) -> Value {
    application(&abstraction(), i, &nat_type())
}
fn rep(n: &Value) -> Value {
    application(&representation(), n, &ind_type())
}
/// Zero's closed RHS.
pub fn zero_body() -> Value {
    abs(&ind_zero())
}
/// Successor's closed RHS.
pub fn successor_body() -> Value {
    let n = variable("n", &nat_type());
    lambda(&n, &abs(&apply_ind(&ind_successor(), &rep(&n))))
}
/// Installed zero definition constant used in all exported Nat statements.
pub fn zero() -> Value {
    constant(&special::NAT_ZERO_DEF_CID.to_string(), &nat_type())
}
/// Installed successor definition constant used in all exported Nat statements.
pub fn successor() -> Value {
    constant(
        &special::NAT_SUCC_DEF_CID.to_string(),
        &function_type(&nat_type(), &nat_type()),
    )
}
/// Apply the installed Nat successor.
pub fn suc(n: &Value) -> Value {
    application(&successor(), n, &nat_type())
}
/// Closed conservative definition blocks explicitly carried by replay bundles.
pub fn definition_values() -> Vec<(covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>, Value)> {
    vec![
        (
            special::IND_SUCC_DEF_CID,
            json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":crate::canonical_syntax(&ind_successor_body())}),
        ),
        (
            special::IND_ZERO_DEF_CID,
            json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":crate::canonical_syntax(&ind_zero_body())}),
        ),
        (
            special::NAT_ZERO_DEF_CID,
            json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":crate::canonical_syntax(&zero_body())}),
        ),
        (
            special::NAT_SUCC_DEF_CID,
            json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":crate::canonical_syntax(&successor_body())}),
        ),
    ]
}

/// Every authenticated syntax dependency required before replay can decode
/// sibling certificate contexts. Installing these blocks establishes no law.
pub fn syntax_values() -> Vec<(covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>, Value)> {
    let mut values = definition_values();
    values.extend([
        (special::NAT_TYPE_CID, descriptor()),
        (special::NAT_ABS_CID, abs_declaration()),
        (special::NAT_REP_CID, rep_declaration()),
    ]);
    values
}

fn member(i: &Value) -> Value {
    predicate_at(&representation_predicate(), i)
}
fn abs_rep_statement() -> Value {
    let x = variable("x", &nat_type());
    forall(&x, &equal(&[abs(&rep(&x)), x.clone()]))
}
fn rep_abs_statement() -> Value {
    let y = variable("y", &ind_type());
    forall(
        &y,
        &equal(&[member(&y), equal(&[rep(&abs(&y)), y.clone()])]),
    )
}

/// Exact assumption-free statements, in the writer's export order.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let ind = ind_type();
    let i = variable("i", &ind);
    let p = variable("P", &function_type(&ind, &bool_type()));
    let n = variable("n", &nat_type());
    let m = variable("m", &nat_type());
    let q = variable("P", &function_type(&nat_type(), &bool_type()));
    vec![
        (
            "ind_successor_injective".into(),
            injectivity(&ind_successor()),
        ),
        (
            "ind_zero_outside_image".into(),
            omission_term(&ind_successor(), &ind_zero()),
        ),
        ("nat_rep_zero".into(), member(&ind_zero())),
        (
            "nat_rep_successor".into(),
            forall(
                &i,
                &imp(&member(&i), &member(&apply_ind(&ind_successor(), &i))),
            ),
        ),
        (
            "nat_rep_least".into(),
            forall(
                &p,
                &imp(
                    &closed_condition(&p, &ind_zero(), &ind_successor(), &ind),
                    &forall(&i, &imp(&member(&i), &predicate_at(&p, &i))),
                ),
            ),
        ),
        ("nat_abs_rep".into(), abs_rep_statement()),
        ("nat_rep_abs".into(), rep_abs_statement()),
        ("nat_rep_membership".into(), forall(&n, &member(&rep(&n)))),
        ("nat_zero_definition".into(), equal(&[zero(), zero_body()])),
        (
            "nat_successor_definition".into(),
            equal(&[successor(), successor_body()]),
        ),
        (
            "nat_successor_injective".into(),
            forall(
                &m,
                &forall(
                    &n,
                    &imp(&equal(&[suc(&m), suc(&n)]), &equal(&[m.clone(), n.clone()])),
                ),
            ),
        ),
        (
            "nat_successor_distinct_zero".into(),
            forall(&n, &not(&equal(&[suc(&n), zero()]))),
        ),
        (
            "nat_induction".into(),
            forall(
                &q,
                &imp(
                    &closed_condition(&q, &zero(), &successor(), &nat_type()),
                    &forall(&n, &predicate_at(&q, &n)),
                ),
            ),
        ),
    ]
}

struct FoundationProofs {
    injectivity: Proof,
    omission: Proof,
    zero_member: Proof,
    closure: Proof,
    least: Proof,
    abs_rep: Proof,
    rep_abs: Proof,
    membership: Proof,
    zero_def: Proof,
    succ_def: Proof,
}
fn reverse_beta<E>(
    w: &mut Writer<'_, '_, E>,
    body: &Proof,
    application: &Value,
) -> Result<Proof, E> {
    let beta = w.beta(application, &body.assumptions)?;
    let beta = w.symmetry(&beta)?;
    w.equality_mp(&beta, body)
}
fn unfold_member<E>(w: &mut Writer<'_, '_, E>, proof: &Proof) -> Result<Proof, E> {
    let beta = w.beta(&proof.term, &proof.assumptions)?;
    w.equality_mp(&beta, proof)
}
fn definition<E>(w: &mut Writer<'_, '_, E>, constant: &Value, body: &Value) -> Result<Proof, E> {
    let cid = w
        .hol
        .submit(&json!({"$type":"vc.cov.proof#defIntro","params":[],"body":body}))?;
    Ok(w.wrap(cid, equal(&[constant.clone(), body.clone()]), &[]))
}

fn transport_definition<E>(
    w: &mut Writer<'_, '_, E>,
    proof: &Proof,
    var: &Value,
    body: &Value,
    definition: &Proof,
) -> Result<Proof, E> {
    let predicate = lambda(var, body);
    let application = predicate_at(&predicate, &definition.term["args"][1]);
    let proof = reverse_beta(w, proof, &application)?;
    let reversed = w.symmetry(definition)?;
    let function = w.reflexivity(&predicate, &proof.assumptions)?;
    let equation = w.congruence(&function, &reversed)?;
    let proof = w.equality_mp(&equation, &proof)?;
    let beta = w.beta(&proof.term, &proof.assumptions)?;
    w.equality_mp(&beta, &proof)
}

fn foundation<E>(w: &mut Writer<'_, '_, E>) -> Result<FoundationProofs, E> {
    let cid=w.hol.submit(&json!({"$type":"vc.cov.proof#infinity","axiom":{"$link":special::INFINITY_AXIOM_CID.to_string()}}))?;
    let infinity = w.wrap(cid, infinity_statement(), &[]);
    let ind = ind_type();
    let f = variable("f", &function_type(&ind, &ind));
    let selected = w.select_exists(&infinity, &f, &infinite_function_property(&f))?;
    let sdef = definition(w, &ind_successor(), &ind_successor_body())?;
    let selected = transport_definition(w, &selected, &f, &infinite_function_property(&f), &sdef)?;
    let injectivity = w.project(&selected, 0)?;
    let z_exists = w.project(&selected, 1)?;
    let z = variable("z", &ind);
    let omission = w.select_exists(&z_exists, &z, &omission_term(&ind_successor(), &z))?;
    let zdef = definition(w, &ind_zero(), &ind_zero_body())?;
    let omission = transport_definition(
        w,
        &omission,
        &z,
        &omission_term(&ind_successor(), &z),
        &zdef,
    )?;
    let p = variable("P", &function_type(&ind, &bool_type()));
    let closed = closed_condition(&p, &ind_zero(), &ind_successor(), &ind);
    let assumed = w.assumption(std::slice::from_ref(&closed), 0)?;
    let pz = w.project(&assumed, 0)?;
    let pz = w.discharge(&pz)?;
    let pz = w.generalize(&pz, &p)?;
    let zero_member = reverse_beta(w, &pz, &member(&ind_zero()))?;
    let i = variable("i", &ind);
    let ni = member(&i);
    let contexts = vec![ni.clone(), closed.clone()];
    let member_i = w.assumption(&contexts, 0)?;
    let universal = unfold_member(w, &member_i)?;
    let conditional = w.specialize(&universal, &p)?;
    let closed_proof = w.assumption(&contexts, 1)?;
    let pi = w.mp(&conditional, &closed_proof)?;
    let step = w.project(&closed_proof, 1)?;
    let step = w.specialize(&step, &i)?;
    let psi = w.mp(&step, &pi)?;
    let psi = w.discharge(&psi)?;
    let psi = w.generalize(&psi, &p)?;
    let nsi = reverse_beta(w, &psi, &member(&apply_ind(&ind_successor(), &i)))?;
    let closure = w.discharge(&nsi)?;
    let closure = w.generalize(&closure, &i)?;
    let contexts = vec![closed.clone(), ni.clone()];
    let member_i = w.assumption(&contexts, 1)?;
    let universal = unfold_member(w, &member_i)?;
    let conditional = w.specialize(&universal, &p)?;
    let closed_proof = w.assumption(&contexts, 0)?;
    let pi = w.mp(&conditional, &closed_proof)?;
    let pi = w.discharge(&pi)?;
    let pi = w.generalize(&pi, &i)?;
    let least = w.discharge(&pi)?;
    let least = w.generalize(&least, &p)?;
    let TypedefProofs { abs_rep, rep_abs } =
        w.hol.new_basic_type_definition("Nat", &zero_member.cid)?;
    let abs_rep = w.wrap(abs_rep, abs_rep_statement(), &[]);
    let rep_abs = w.wrap(rep_abs, rep_abs_statement(), &[]);
    let n = variable("n", &nat_type());
    let nfix = w.specialize(&abs_rep, &n)?;
    let rep_refl = w.reflexivity(&representation(), &[])?;
    let representation_fix = w.congruence(&rep_refl, &nfix)?;
    let guarded = w.specialize(&rep_abs, &rep(&n))?;
    let guarded = w.symmetry(&guarded)?;
    let membership = w.equality_mp(&guarded, &representation_fix)?;
    let membership = w.generalize(&membership, &n)?;
    let zero_def = definition(w, &zero(), &zero_body())?;
    let succ_def = definition(w, &successor(), &successor_body())?;
    Ok(FoundationProofs {
        injectivity,
        omission,
        zero_member,
        closure,
        least,
        abs_rep,
        rep_abs,
        membership,
        zero_def,
        succ_def,
    })
}

fn succ_equation<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    n: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let definition = w.lift(&base.succ_def, assumptions)?;
    let arg = w.reflexivity(n, assumptions)?;
    let equation = w.congruence(&definition, &arg)?;
    let beta = w.beta(&equation.term["args"][1], assumptions)?;
    w.transitivity(&equation, &beta)
}
fn representation_fix<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    member_proof: &Proof,
    i: &Value,
) -> Result<Proof, E> {
    let law = w.lift(&base.rep_abs, &member_proof.assumptions)?;
    let law = w.specialize(&law, i)?;
    w.equality_mp(&law, member_proof)
}
fn successor_rep<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    n: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let equation = succ_equation(w, base, n, assumptions)?;
    let rep_refl = w.reflexivity(&representation(), assumptions)?;
    let mapped = w.congruence(&rep_refl, &equation)?;
    let membership = w.lift(&base.membership, assumptions)?;
    let membership = w.specialize(&membership, n)?;
    let closure = w.lift(&base.closure, assumptions)?;
    let closure = w.specialize(&closure, &rep(n))?;
    let closed = w.mp(&closure, &membership)?;
    let fix = representation_fix(w, base, &closed, &apply_ind(&ind_successor(), &rep(n)))?;
    w.transitivity(&mapped, &fix)
}

fn constructors<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
) -> Result<(Proof, Proof), E> {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    let equality = equal(&[suc(&m), suc(&n)]);
    let contexts = vec![equality];
    let assumed = w.assumption(&contexts, 0)?;
    let rep_refl = w.reflexivity(&representation(), &contexts)?;
    let mapped = w.congruence(&rep_refl, &assumed)?;
    let left = successor_rep(w, base, &m, &contexts)?;
    let right = successor_rep(w, base, &n, &contexts)?;
    let left = w.symmetry(&left)?;
    let mapped = w.transitivity(&left, &mapped)?;
    let mapped = w.transitivity(&mapped, &right)?;
    let inj = w.lift(&base.injectivity, &contexts)?;
    let inj = w.specialize(&inj, &rep(&m))?;
    let inj = w.specialize(&inj, &rep(&n))?;
    let represented = w.mp(&inj, &mapped)?;
    let abs_refl = w.reflexivity(&abstraction(), &contexts)?;
    let mapped = w.congruence(&abs_refl, &represented)?;
    let law = w.lift(&base.abs_rep, &contexts)?;
    let left = w.specialize(&law, &m)?;
    let right = w.specialize(&law, &n)?;
    let left = w.symmetry(&left)?;
    let mapped = w.transitivity(&left, &mapped)?;
    let mapped = w.transitivity(&mapped, &right)?;
    let inj = w.discharge(&mapped)?;
    let inj = w.generalize(&inj, &n)?;
    let inj = w.generalize(&inj, &m)?;
    let equality = equal(&[suc(&n), zero()]);
    let contexts = vec![equality];
    let assumed = w.assumption(&contexts, 0)?;
    let rep_refl = w.reflexivity(&representation(), &contexts)?;
    let mapped = w.congruence(&rep_refl, &assumed)?;
    let left = successor_rep(w, base, &n, &contexts)?;
    let left = w.symmetry(&left)?;
    let mapped = w.transitivity(&left, &mapped)?;
    let zdef = w.lift(&base.zero_def, &contexts)?;
    let zrep = w.congruence(&rep_refl, &zdef)?;
    let zmember = w.lift(&base.zero_member, &contexts)?;
    let zfix = representation_fix(w, base, &zmember, &ind_zero())?;
    let zrep = w.transitivity(&zrep, &zfix)?;
    let mapped = w.transitivity(&mapped, &zrep)?;
    let omitted = w.lift(&base.omission, &contexts)?;
    let omitted = w.specialize(&omitted, &rep(&n))?;
    let falsehood = w.mp(&omitted, &mapped)?;
    let distinct = w.discharge(&falsehood)?;
    let distinct = w.generalize(&distinct, &n)?;
    Ok((inj, distinct))
}

/// Produce checked Nat constructors and induction from fixed infinity only.
/// The callback must install the fixed Ind/infinity descriptor blocks before
/// accepting the first certificate. Returned proof strings require fresh replay.
pub fn run_nat_foundation_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let base = foundation(&mut w)?;
    let (injectivity, distinct) = constructors(&mut w, &base)?;
    let induction = induction(&mut w, &base)?;
    let proofs = vec![
        base.injectivity,
        base.omission,
        base.zero_member,
        base.closure,
        base.least,
        base.abs_rep,
        base.rep_abs,
        base.membership,
        base.zero_def,
        base.succ_def,
        injectivity,
        distinct,
        induction,
    ];
    Ok(proofs
        .into_iter()
        .zip(expected_theorems())
        .map(|(proof, (name, _))| NamedProof {
            name,
            proof: proof.cid,
        })
        .collect())
}

fn induction<E>(w: &mut Writer<'_, '_, E>, base: &FoundationProofs) -> Result<Proof, E> {
    let ind = ind_type();
    let nat = nat_type();
    let p = variable("P", &function_type(&nat, &bool_type()));
    let i = variable("i", &ind);
    let n = variable("n", &nat);
    let closed = closed_condition(&p, &zero(), &successor(), &nat);
    let main = vec![closed];
    let assumption = w.assumption(&main, 0)?;
    let pzero = w.project(&assumption, 0)?;
    let step = w.project(&assumption, 1)?;
    let zdef = w.lift(&base.zero_def, &main)?;
    let prefl = w.reflexivity(&p, &main)?;
    let pz_equation = w.congruence(&prefl, &zdef)?;
    let pz = w.equality_mp(&pz_equation, &pzero)?;
    let nz = w.lift(&base.zero_member, &main)?;
    let qz_body = w.conjoin(&[nz, pz])?;
    let q = lambda(&i, &all(&[member(&i), predicate_at(&p, &abs(&i))]));
    let qz = reverse_beta(w, &qz_body, &predicate_at(&q, &ind_zero()))?;
    let qi = predicate_at(&q, &i);
    let mut nested = main.clone();
    nested.push(qi.clone());
    let qi_proof = w.assumption(&nested, 1)?;
    let beta = w.beta(&qi, &nested)?;
    let qi_body = w.equality_mp(&beta, &qi_proof)?;
    let ni = w.project(&qi_body, 0)?;
    let pi = w.project(&qi_body, 1)?;
    let closure = w.lift(&base.closure, &nested)?;
    let closure = w.specialize(&closure, &i)?;
    let nsi = w.mp(&closure, &ni)?;
    let fix = representation_fix(w, base, &ni, &i)?;
    let srefl = w.reflexivity(&ind_successor(), &nested)?;
    let sfix = w.congruence(&srefl, &fix)?;
    let arefl = w.reflexivity(&abstraction(), &nested)?;
    let afix = w.congruence(&arefl, &sfix)?;
    let sucabs = succ_equation(w, base, &abs(&i), &nested)?;
    let sucabs = w.transitivity(&sucabs, &afix)?;
    let step = w.lift(&step, &nested)?;
    let step = w.specialize(&step, &abs(&i))?;
    let psuc = w.mp(&step, &pi)?;
    let prefl = w.reflexivity(&p, &nested)?;
    let peq = w.congruence(&prefl, &sucabs)?;
    let pasi = w.equality_mp(&peq, &psuc)?;
    let qsi_body = w.conjoin(&[nsi, pasi])?;
    let qsi = reverse_beta(
        w,
        &qsi_body,
        &predicate_at(&q, &apply_ind(&ind_successor(), &i)),
    )?;
    let qstep = w.discharge(&qsi)?;
    let qstep = w.generalize(&qstep, &i)?;
    let qclosed = w.conjoin(&[qz, qstep])?;
    let least = w.lift(&base.least, &main)?;
    let least = w.specialize(&least, &q)?;
    let conditional = w.mp(&least, &qclosed)?;
    let conditional = w.specialize(&conditional, &rep(&n))?;
    let membership = w.lift(&base.membership, &main)?;
    let membership = w.specialize(&membership, &n)?;
    let qr = w.mp(&conditional, &membership)?;
    let beta = w.beta(&qr.term, &main)?;
    let qr = w.equality_mp(&beta, &qr)?;
    let par = w.project(&qr, 1)?;
    let law = w.lift(&base.abs_rep, &main)?;
    let law = w.specialize(&law, &n)?;
    let prefl = w.reflexivity(&p, &main)?;
    let peq = w.congruence(&prefl, &law)?;
    let pn = w.equality_mp(&peq, &par)?;
    let pn = w.generalize(&pn, &n)?;
    let induction = w.discharge(&pn)?;
    w.generalize(&induction, &p)
}
