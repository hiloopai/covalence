//! Thin untrusted writers for existing checked HOL inference certificates.
//!
//! Boolean specialization proves a template on actual Boolean variables before
//! universally generalizing and specializing it. A quantified proposition or
//! application is never passed to the Boolean case rule as a variable.

use crate::{Hol, link};
use serde_json::{Value, json};

impl<E> Hol<'_, E> {
    /// Introduce a universal quantifier; the checker enforces freshness in the
    /// exact premise context.
    pub fn forall_intro(&mut self, premise: &str, var: &Value) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#forallIntro","premise":link(premise),"var":var}))
    }

    /// Typed, capture-avoiding universal specialization.
    pub fn forall_elim(&mut self, premise: &str, argument: &Value) -> Result<String, E> {
        self.submit(
            &json!({"$type":"vc.cov.proof#forallElim","premise":link(premise),"arg":argument}),
        )
    }

    /// Add one ordered assumption, yielding `all[old_context, assumption]`.
    pub fn weaken(&mut self, premise: &str, assumption: &Value) -> Result<String, E> {
        self.submit(
            &json!({"$type":"vc.cov.proof#weaken","premise":link(premise),"assumption":assumption}),
        )
    }

    /// Checked choice from an actual proof of the given witness instance.
    pub fn choose(
        &mut self,
        premise: &str,
        var: &Value,
        body: &Value,
        witness: &Value,
    ) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#choose","premise":link(premise),"var":var,"body":body,"witness":witness}))
    }

    /// Reflexivity under an optional exact context.
    pub fn reflexivity(&mut self, term: &Value, context: Option<&Value>) -> Result<String, E> {
        let mut certificate = json!({"$type":"vc.cov.proof#eqRefl","term":term});
        if let Some(context) = context {
            certificate["lhs"] = context.clone();
        }
        self.submit(&certificate)
    }

    /// Reverse checked equality endpoints.
    pub fn symmetry(&mut self, premise: &str) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#eqSymm","premise":link(premise)}))
    }

    /// Compose equalities with exactly matching middle term and context.
    pub fn transitivity(&mut self, left: &str, right: &str) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#eqTrans","left":link(left),"right":link(right)}))
    }

    /// Checked Boolean equality modus ponens in a common context.
    pub fn equality_mp(&mut self, equation: &str, premise: &str) -> Result<String, E> {
        self.submit(
            &json!({"$type":"vc.cov.proof#eqMp","equation":link(equation),"premise":link(premise)}),
        )
    }

    /// Congruence of typed function application.
    pub fn application_congruence(&mut self, function: &str, argument: &str) -> Result<String, E> {
        self.submit(&json!({"$type":"vc.cov.proof#appCong","function":link(function),"argument":link(argument)}))
    }

    /// One checked beta step, preserving the optional exact context.
    pub fn beta(&mut self, term: &Value, context: Option<&Value>) -> Result<String, E> {
        let mut certificate = json!({"$type":"vc.cov.proof#beta","term":term});
        if let Some(context) = context {
            certificate["lhs"] = context.clone();
        }
        self.submit(&certificate)
    }

    /// Derive a Boolean template at arbitrary Boolean terms. Each binding is
    /// `(template_atom, argument)`, in quantification/specialization order.
    ///
    /// Only the actual template atoms are split by `propositional`. Both
    /// universal introduction and specialization emit ordinary checked steps;
    /// wrong variable kinds/types, capture errors and false templates fail in
    /// the callback. The template and binding list are not an oracle.
    pub fn boolean_tautology(
        &mut self,
        template: &Value,
        bindings: &[(Value, Value)],
    ) -> Result<String, E> {
        let atoms = bindings
            .iter()
            .map(|(atom, _)| atom.clone())
            .collect::<Vec<_>>();
        let mut proof = self.propositional(template, &atoms)?;
        for (atom, _) in bindings.iter().rev() {
            proof = self.forall_intro(&proof, atom)?;
        }
        for (_, argument) in bindings {
            proof = self.forall_elim(&proof, argument)?;
        }
        Ok(proof)
    }
}
