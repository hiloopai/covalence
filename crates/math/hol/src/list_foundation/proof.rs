//! Ordinary certificate construction for leastness, typedef, and induction.

use super::*;

struct FoundationProofs {
    raw_empty_def: Proof,
    raw_cons_def: Proof,
    empty_member: Proof,
    closure: Proof,
    least: Proof,
    abs_rep: Proof,
    rep_abs: Proof,
    membership: Proof,
    empty_def: Proof,
    cons_def: Proof,
}

fn definition<E>(w: &mut Writer<'_, '_, E>, symbol: &Value, body: &Value) -> Result<Proof, E> {
    let cid = w
        .hol
        .submit(&json!({"$type":"vc.cov.proof#defIntro","params":["A"],"body":body}))?;
    Ok(w.wrap(cid, equal(&[symbol.clone(), body.clone()]), &[]))
}
fn reverse_beta<E>(
    w: &mut Writer<'_, '_, E>,
    body: &Proof,
    application: &Value,
) -> Result<Proof, E> {
    let equation = w.beta(application, &body.assumptions)?;
    let equation = w.symmetry(&equation)?;
    w.equality_mp(&equation, body)
}
fn unfold_member<E>(w: &mut Writer<'_, '_, E>, proof: &Proof) -> Result<Proof, E> {
    let equation = w.beta(&proof.term, &proof.assumptions)?;
    w.equality_mp(&equation, proof)
}

fn foundation<E>(w: &mut Writer<'_, '_, E>) -> Result<FoundationProofs, E> {
    let element = generic_element();
    // Raw schemes are conservative definitions. Their addresses are not laws.
    let raw_empty_def = definition(w, &raw_empty(&element), &raw_empty_body(&element))?;
    let raw_cons_def = definition(w, &raw_cons(&element), &raw_cons_body(&element))?;
    let predicate = variable("P", &function_type(&source_type(&element), &bool_type()));
    let closed = source_closed(&element, &predicate);
    let assumed = w.assumption(std::slice::from_ref(&closed), 0)?;
    let at_empty = w.project(&assumed, 0)?;
    let at_empty = w.discharge(&at_empty)?;
    let at_empty = w.generalize(&at_empty, &predicate)?;
    let empty_member = reverse_beta(w, &at_empty, &member(&element, &raw_empty(&element)))?;

    let head = variable("x", &element);
    let graph = variable("r", &source_type(&element));
    let membership = member(&element, &graph);
    let contexts = vec![membership.clone(), closed.clone()];
    let member_graph = w.assumption(&contexts, 0)?;
    let universal = unfold_member(w, &member_graph)?;
    let conditional = w.specialize(&universal, &predicate)?;
    let closed_proof = w.assumption(&contexts, 1)?;
    let at_graph = w.mp(&conditional, &closed_proof)?;
    let step = w.project(&closed_proof, 1)?;
    let step = w.specialize(&step, &head)?;
    let step = w.specialize(&step, &graph)?;
    let at_next = w.mp(&step, &at_graph)?;
    let at_next = w.discharge(&at_next)?;
    let at_next = w.generalize(&at_next, &predicate)?;
    let next_member = reverse_beta(
        w,
        &at_next,
        &member(&element, &raw_prepend(&element, &head, &graph)),
    )?;
    let closure = w.discharge(&next_member)?;
    let closure = w.generalize(&closure, &graph)?;
    let closure = w.generalize(&closure, &head)?;

    let contexts = vec![closed, membership];
    let member_graph = w.assumption(&contexts, 1)?;
    let universal = unfold_member(w, &member_graph)?;
    let conditional = w.specialize(&universal, &predicate)?;
    let closed_proof = w.assumption(&contexts, 0)?;
    let at_graph = w.mp(&conditional, &closed_proof)?;
    let at_graph = w.discharge(&at_graph)?;
    let at_graph = w.generalize(&at_graph, &graph)?;
    let least = w.discharge(&at_graph)?;
    let least = w.generalize(&least, &predicate)?;

    let TypedefProofs { abs_rep, rep_abs } =
        w.hol.new_basic_type_definition("List", &empty_member.cid)?;
    let abs_rep = w.wrap(abs_rep, abs_rep_statement(&element), &[]);
    let rep_abs = w.wrap(rep_abs, rep_abs_statement(&element), &[]);
    let list = variable("xs", &list_type(&element));
    let fix = w.specialize(&abs_rep, &list)?;
    let rep_refl = w.reflexivity(&representation(&element), &[])?;
    let represented_fix = w.congruence(&rep_refl, &fix)?;
    let guarded = w.specialize(&rep_abs, &rep(&element, &list))?;
    let guarded = w.symmetry(&guarded)?;
    let membership = w.equality_mp(&guarded, &represented_fix)?;
    let membership = w.generalize(&membership, &list)?;
    let empty_def = definition(w, &empty(&element), &empty_body(&element))?;
    let cons_def = definition(w, &constructor(&element), &cons_body(&element))?;
    Ok(FoundationProofs {
        raw_empty_def,
        raw_cons_def,
        empty_member,
        closure,
        least,
        abs_rep,
        rep_abs,
        membership,
        empty_def,
        cons_def,
    })
}

mod constructors;
pub use constructors::{constructor_theorems, run_list_constructor_library};

fn representation_fix<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    membership: &Proof,
    graph: &Value,
) -> Result<Proof, E> {
    let guarded = w.lift(&base.rep_abs, &membership.assumptions)?;
    let guarded = w.specialize(&guarded, graph)?;
    w.equality_mp(&guarded, membership)
}
fn cons_equation<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    head: &Value,
    tail: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let definition = w.lift(&base.cons_def, assumptions)?;
    let head_refl = w.reflexivity(head, assumptions)?;
    let applied = w.congruence(&definition, &head_refl)?;
    let beta = w.beta(&applied.term["args"][1], assumptions)?;
    let applied = w.transitivity(&applied, &beta)?;
    let tail_refl = w.reflexivity(tail, assumptions)?;
    let applied = w.congruence(&applied, &tail_refl)?;
    let beta = w.beta(&applied.term["args"][1], assumptions)?;
    w.transitivity(&applied, &beta)
}

fn induction<E>(w: &mut Writer<'_, '_, E>, base: &FoundationProofs) -> Result<Proof, E> {
    let element = generic_element();
    let predicate = variable("P", &function_type(&list_type(&element), &bool_type()));
    let graph = variable("r", &source_type(&element));
    let head = variable("x", &element);
    let list = variable("xs", &list_type(&element));
    let main = vec![list_closed(&element, &predicate)];
    let closed = w.assumption(&main, 0)?;
    let at_empty = w.project(&closed, 0)?;
    let step = w.project(&closed, 1)?;
    let empty_def = w.lift(&base.empty_def, &main)?;
    let predicate_refl = w.reflexivity(&predicate, &main)?;
    let at_empty_equation = w.congruence(&predicate_refl, &empty_def)?;
    let at_raw_empty = w.equality_mp(&at_empty_equation, &at_empty)?;
    let empty_membership = w.lift(&base.empty_member, &main)?;
    let empty_body = w.conjoin(&[empty_membership, at_raw_empty])?;
    let lifted_predicate = lambda(
        &graph,
        &all(&[
            member(&element, &graph),
            predicate_at(&predicate, &abs(&element, &graph)),
        ]),
    );
    let lifted_empty = reverse_beta(
        w,
        &empty_body,
        &predicate_at(&lifted_predicate, &raw_empty(&element)),
    )?;

    let at_graph = predicate_at(&lifted_predicate, &graph);
    let mut nested = main.clone();
    nested.push(at_graph.clone());
    let at_graph_proof = w.assumption(&nested, 1)?;
    let beta = w.beta(&at_graph, &nested)?;
    let body = w.equality_mp(&beta, &at_graph_proof)?;
    let membership = w.project(&body, 0)?;
    let at_abstract = w.project(&body, 1)?;
    let closure = w.lift(&base.closure, &nested)?;
    let closure = w.specialize(&closure, &head)?;
    let closure = w.specialize(&closure, &graph)?;
    let next_membership = w.mp(&closure, &membership)?;
    let fix = representation_fix(w, base, &membership, &graph)?;
    let raw_constructor = w.reflexivity(&raw_cons(&element), &nested)?;
    let head_refl = w.reflexivity(&head, &nested)?;
    let raw_head = w.congruence(&raw_constructor, &head_refl)?;
    let raw_fix = w.congruence(&raw_head, &fix)?;
    let abs_refl = w.reflexivity(&abstraction(&element), &nested)?;
    let abstract_fix = w.congruence(&abs_refl, &raw_fix)?;
    let constructed = cons_equation(w, base, &head, &abs(&element, &graph), &nested)?;
    let constructed = w.transitivity(&constructed, &abstract_fix)?;
    let step = w.lift(&step, &nested)?;
    let step = w.specialize(&step, &head)?;
    let step = w.specialize(&step, &abs(&element, &graph))?;
    let at_cons = w.mp(&step, &at_abstract)?;
    let predicate_refl = w.reflexivity(&predicate, &nested)?;
    let mapped = w.congruence(&predicate_refl, &constructed)?;
    let at_next = w.equality_mp(&mapped, &at_cons)?;
    let lifted_next_body = w.conjoin(&[next_membership, at_next])?;
    let lifted_next = reverse_beta(
        w,
        &lifted_next_body,
        &predicate_at(&lifted_predicate, &raw_prepend(&element, &head, &graph)),
    )?;
    let lifted_step = w.discharge(&lifted_next)?;
    let lifted_step = w.generalize(&lifted_step, &graph)?;
    let lifted_step = w.generalize(&lifted_step, &head)?;
    let lifted_closed = w.conjoin(&[lifted_empty, lifted_step])?;
    let least = w.lift(&base.least, &main)?;
    let least = w.specialize(&least, &lifted_predicate)?;
    let conditional = w.mp(&least, &lifted_closed)?;
    let conditional = w.specialize(&conditional, &rep(&element, &list))?;
    let membership = w.lift(&base.membership, &main)?;
    let membership = w.specialize(&membership, &list)?;
    let at_rep = w.mp(&conditional, &membership)?;
    let beta = w.beta(&at_rep.term, &main)?;
    let body = w.equality_mp(&beta, &at_rep)?;
    let at_abs_rep = w.project(&body, 1)?;
    let abs_rep = w.lift(&base.abs_rep, &main)?;
    let abs_rep = w.specialize(&abs_rep, &list)?;
    let predicate_refl = w.reflexivity(&predicate, &main)?;
    let mapped = w.congruence(&predicate_refl, &abs_rep)?;
    let at_list = w.equality_mp(&mapped, &at_abs_rep)?;
    let universal = w.generalize(&at_list, &list)?;
    let conditional = w.discharge(&universal)?;
    w.generalize(&conditional, &predicate)
}

/// Produce the first checked List representation and induction checkpoint.
/// The caller supplies authenticated new-Nat/recursor definition dependencies.
/// Constructor injectivity and generic List recursion are separate derived laws.
pub fn run_list_foundation_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut writer = Writer { hol: &mut hol };
    let base = foundation(&mut writer)?;
    let induction = induction(&mut writer, &base)?;
    let proofs = vec![
        base.empty_member,
        base.closure,
        base.least,
        base.abs_rep,
        base.rep_abs,
        base.membership,
        base.empty_def,
        base.cons_def,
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
