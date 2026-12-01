//! Choice and classical Boolean reasoning establish a totalized predicate's
//! nonemptiness through ordinary checked certificates, without deciding whether
//! the original predicate is inhabited.

use crate::typedef::{application, lambda};
use crate::{Hol, all, bool_type, forall, function_type, imp, not, or, variable};
use serde_json::{Value, json};

/// Syntax and a claimed checked-certificate address. The receiving kernel must
/// authenticate/replay `proof`; these values alone confer no theorem authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotalizedNonemptiness {
    /// The original predicate, supplied without a nonemptiness proof.
    pub original_predicate: Value,
    /// `lambda r:S. P r or not(exists x:S. P x)`.
    pub totalized_predicate: Value,
    /// Classical existence: `not(forall x:S. not(P x))`.
    pub existence: Value,
    /// Choice syntax `epsilon x:S. P x`; selection itself proves nothing.
    pub witness: Value,
    /// Proof of the exact empty-context application `T_P (epsilon P)`.
    pub proof: String,
}

/// Universally quantified choice principles over an arbitrary predicate.
/// Both proof addresses require checked replay, including the choice steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotalizedChoicePrinciples {
    /// The bound predicate variable `Q:S -> Bool`.
    pub predicate: Value,
    /// `|- forall Q. T_Q (epsilon Q)`.
    pub nonempty: String,
    /// `|- forall Q. (exists x. Q x) imp Q (epsilon Q)`.
    pub inhabited: String,
}

/// Canonical totalization syntax. The receiver checks the predicate/source
/// types; callers must not treat constructing this JSON as establishing a law.
pub fn syntax(predicate: &Value, source: &Value) -> TotalizedNonemptiness {
    let x = variable("x", source);
    let body = application(predicate, &x, &bool_type());
    let existence = not(&forall(&x, &not(&body)));
    let witness = json!({"$type":"vc.cov.tm#select","var":x,"body":body});
    let r = variable("r", source);
    let totalized_predicate = lambda(
        &r,
        &or(&application(predicate, &r, &bool_type()), &not(&existence)),
    );
    TotalizedNonemptiness {
        original_predicate: predicate.clone(),
        totalized_predicate,
        existence,
        witness,
        proof: String::new(),
    }
}

impl<E> Hol<'_, E> {
    /// Derive general, fully quantified choice principles for a source type.
    /// This does not construct a typedef with an open predicate. It first
    /// proves ordinary propositions with free `Q`, then checks generalization.
    pub fn totalized_choice_principle(
        &mut self,
        source: &Value,
    ) -> Result<TotalizedChoicePrinciples, E> {
        let predicate = variable("Q", &function_type(source, &bool_type()));
        let evidence = self.totalized_nonemptiness(&predicate, source)?;
        let nonempty = self.forall_intro(&evidence.proof, &predicate)?;
        let q = application(&predicate, &evidence.witness, &bool_type());
        let e = evidence.existence;
        let gamma = all(&[]);

        // Unfold the known exact totalized application, then under E use
        // propositional reasoning to select q from q or not(E).
        let application = application(
            &evidence.totalized_predicate,
            &evidence.witness,
            &bool_type(),
        );
        let beta = self.beta(&application, None)?;
        let totalized_body = self.equality_mp(&beta, &evidence.proof)?;
        let totalized_body = self.weaken(&totalized_body, &e)?;
        let assumptions = self.identity(&all(&[gamma.clone(), e.clone()]))?;
        let existence = self.project(&assumptions, 1)?;
        let e_atom = variable("$choice_e", &bool_type());
        let q_atom = variable("$choice_q", &bool_type());
        let selection = self.boolean_tautology(
            &imp(&e_atom, &imp(&or(&q_atom, &not(&e_atom)), &q_atom)),
            &[(e_atom, e.clone()), (q_atom, q.clone())],
        )?;
        let selection = self.weaken(&selection, &e)?;
        let body_implies_q = self.implication_elim(&selection, &existence)?;
        let q_under_e = self.implication_elim(&body_implies_q, &totalized_body)?;
        let inhabited = self.implication_intro(&gamma, &e, &q, &q_under_e)?;
        let inhabited = self.forall_intro(&inhabited, &predicate)?;
        Ok(TotalizedChoicePrinciples {
            predicate,
            nonempty,
            inhabited,
        })
    }

    /// Produce exact checked nonemptiness for `T_P`, using choice under a
    /// hypothetical witness and ordinary Boolean-atom specialization. No caller
    /// nonemptiness theorem, emptiness decision or new trusted inference is used.
    ///
    /// `source` is an untrusted duplicate annotation: actual applications,
    /// quantifiers and choice steps check it. The ergonomic typedef facade also
    /// infers the source from the checked predicate and rejects open predicates.
    pub fn totalized_nonemptiness(
        &mut self,
        predicate: &Value,
        source: &Value,
    ) -> Result<TotalizedNonemptiness, E> {
        let mut result = syntax(predicate, source);
        let gamma = all(&[]);
        let x = variable("x", source);
        let px = application(predicate, &x, &bool_type());
        let q = application(predicate, &result.witness, &bool_type());
        let n = forall(&x, &not(&px));

        // Under the exact hypothetical P x, choice supplies P(epsilon P).
        let assumed = self.identity(&all(&[gamma.clone(), px.clone()]))?;
        let px_proof = self.project(&assumed, 1)?;
        let q_proof = self.choose(&px_proof, &x, &px, &x)?;
        let conditional = self.implication_intro(&gamma, &px, &q, &q_proof)?;
        let universally_conditional = self.forall_intro(&conditional, &x)?;

        // Under not q, contraposition gives forall x. not(P x).
        let not_q = not(&q);
        let assumption = self.identity(&all(&[gamma.clone(), not_q.clone()]))?;
        let not_q_proof = self.project(&assumption, 1)?;
        let universal = self.weaken(&universally_conditional, &not_q)?;
        let conditional = self.forall_elim(&universal, &x)?;
        let p_atom = variable("$totalized_p", &bool_type());
        let q_atom = variable("$totalized_q", &bool_type());
        let contraposition = self.boolean_tautology(
            &imp(&imp(&p_atom, &q_atom), &imp(&not(&q_atom), &not(&p_atom))),
            &[(p_atom, px.clone()), (q_atom, q.clone())],
        )?;
        let contraposition = self.weaken(&contraposition, &not_q)?;
        let not_q_implies_not_px = self.implication_elim(&contraposition, &conditional)?;
        let not_px = self.implication_elim(&not_q_implies_not_px, &not_q_proof)?;
        let n_under_not_q = self.forall_intro(&not_px, &x)?;
        let not_q_implies_n = self.implication_intro(&gamma, &not_q, &n, &n_under_not_q)?;

        // The compound quantified N is specialized into a theorem on Bool
        // atoms, never evaluated or treated as a Boolean case variable.
        let q_atom = variable("$totalized_q", &bool_type());
        let n_atom = variable("$totalized_n", &bool_type());
        let consequence = self.boolean_tautology(
            &imp(
                &imp(&not(&q_atom), &n_atom),
                &or(&q_atom, &not(&not(&n_atom))),
            ),
            &[(q_atom, q), (n_atom, n)],
        )?;
        let totalized_body = self.implication_elim(&consequence, &not_q_implies_n)?;

        // Reverse exactly one beta equation to retain the App(P,t) shape the
        // existing HOL type-definition rule requires.
        let application = application(&result.totalized_predicate, &result.witness, &bool_type());
        let beta = self.beta(&application, None)?;
        let reversed_beta = self.symmetry(&beta)?;
        result.proof = self.equality_mp(&reversed_beta, &totalized_body)?;
        Ok(result)
    }
}
