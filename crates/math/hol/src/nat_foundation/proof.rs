//! Local certificate bookkeeping. Every operation still goes through `Hol`;
//! these records help the writer preserve the checker's exact nested contexts.

use crate::{Hol, all, bool_type, equal, forall, imp, not, variable};
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct Proof {
    pub cid: String,
    pub term: Value,
    pub assumptions: Vec<Value>,
}

pub(crate) fn context(assumptions: &[Value]) -> Value {
    assumptions
        .iter()
        .fold(all(&[]), |base, p| all(&[base, p.clone()]))
}

pub(crate) fn substitute(term: &Value, var: &Value, arg: &Value) -> Value {
    if !free_variables(term).contains(var) {
        return term.clone();
    }
    if term == var {
        return arg.clone();
    }
    match term {
        Value::Array(xs) => Value::Array(xs.iter().map(|x| substitute(x, var, arg)).collect()),
        Value::Object(fields) => {
            if is_binder(term) {
                let bound = &term["var"];
                if bound == var {
                    return term.clone();
                }
                let mut result = fields.clone();
                let (bound, body) = if free_variables(arg).contains(bound) {
                    let mut names = std::collections::BTreeSet::new();
                    collect_names(&term["body"], &mut names);
                    collect_names(arg, &mut names);
                    names.insert(var["name"].as_str().unwrap().to_owned());
                    let mut name = bound["name"].as_str().unwrap().to_owned();
                    while names.contains(&name) {
                        name.push('\'');
                    }
                    let renamed = variable(&name, &bound["ty"]);
                    let body = substitute(&term["body"], bound, &renamed);
                    (renamed, body)
                } else {
                    (bound.clone(), term["body"].clone())
                };
                result.insert("var".into(), bound);
                result.insert("body".into(), substitute(&body, var, arg));
                return Value::Object(result);
            }
            Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            if k == "var" {
                                v.clone()
                            } else {
                                substitute(v, var, arg)
                            },
                        )
                    })
                    .collect(),
            )
        }
        _ => term.clone(),
    }
}

fn is_binder(term: &Value) -> bool {
    matches!(
        term["$type"].as_str(),
        Some("vc.cov.tm#lambda" | "vc.cov.tm#forall" | "vc.cov.tm#select")
    )
}

fn free_variables(term: &Value) -> Vec<Value> {
    fn collect(term: &Value, bound: &mut Vec<Value>, free: &mut Vec<Value>) {
        if term["$type"] == "vc.cov.tm#var" {
            if !bound.contains(term) && !free.contains(term) {
                free.push(term.clone());
            }
        } else if is_binder(term) {
            bound.push(term["var"].clone());
            collect(&term["body"], bound, free);
            bound.pop();
        } else {
            match term {
                Value::Array(values) => values.iter().for_each(|value| collect(value, bound, free)),
                Value::Object(fields) => fields
                    .values()
                    .for_each(|value| collect(value, bound, free)),
                _ => {}
            }
        }
    }
    let mut free = Vec::new();
    collect(term, &mut Vec::new(), &mut free);
    free
}

fn collect_names(term: &Value, names: &mut std::collections::BTreeSet<String>) {
    if term["$type"] == "vc.cov.tm#var" {
        names.insert(term["name"].as_str().unwrap().to_owned());
    }
    match term {
        Value::Array(values) => values.iter().for_each(|value| collect_names(value, names)),
        Value::Object(fields) => fields
            .values()
            .for_each(|value| collect_names(value, names)),
        _ => {}
    }
}

pub(crate) fn type_of(term: &Value) -> Value {
    match term["$type"].as_str().unwrap_or("") {
        "vc.cov.tm#lambda" => crate::function_type(&term["var"]["ty"], &type_of(&term["body"])),
        "vc.cov.tm#select" => term["var"]["ty"].clone(),
        "vc.cov.tm#all" | "vc.cov.tm#eq" | "vc.cov.tm#forall" | "vc.cov.tm#boolLit" => bool_type(),
        _ => term["ty"].clone(),
    }
}

pub(crate) struct Writer<'a, 'b, E> {
    pub hol: &'a mut Hol<'b, E>,
}
impl<E> Writer<'_, '_, E> {
    pub fn wrap(&self, cid: String, term: Value, assumptions: &[Value]) -> Proof {
        Proof {
            cid,
            term,
            assumptions: assumptions.to_vec(),
        }
    }
    pub fn assumption(&mut self, assumptions: &[Value], index: usize) -> Result<Proof, E> {
        let mut cid = self.hol.identity(&context(assumptions))?;
        for _ in index + 1..assumptions.len() {
            cid = self.hol.project(&cid, 0)?;
        }
        cid = self.hol.project(&cid, 1)?;
        Ok(self.wrap(cid, assumptions[index].clone(), assumptions))
    }
    pub fn lift(&mut self, proof: &Proof, assumptions: &[Value]) -> Result<Proof, E> {
        assert!(assumptions.starts_with(&proof.assumptions));
        let mut cid = proof.cid.clone();
        for p in &assumptions[proof.assumptions.len()..] {
            cid = self.hol.weaken(&cid, p)?;
        }
        Ok(self.wrap(cid, proof.term.clone(), assumptions))
    }
    pub fn reflexivity(&mut self, term: &Value, assumptions: &[Value]) -> Result<Proof, E> {
        let cid = self.hol.reflexivity(term, Some(&context(assumptions)))?;
        Ok(self.wrap(cid, equal(&[term.clone(), term.clone()]), assumptions))
    }

    pub fn project(&mut self, proof: &Proof, index: usize) -> Result<Proof, E> {
        let cid = self.hol.project(&proof.cid, index)?;
        Ok(self.wrap(cid, proof.term["args"][index].clone(), &proof.assumptions))
    }
    pub fn conjoin(&mut self, proofs: &[Proof]) -> Result<Proof, E> {
        let assumptions = proofs
            .first()
            .map_or_else(Vec::new, |p| p.assumptions.clone());
        assert!(proofs.iter().all(|p| p.assumptions == assumptions));
        let cid = self
            .hol
            .conjoin(&proofs.iter().map(|p| p.cid.clone()).collect::<Vec<_>>())?;
        Ok(self.wrap(
            cid,
            all(&proofs.iter().map(|p| p.term.clone()).collect::<Vec<_>>()),
            &assumptions,
        ))
    }
    pub fn discharge(&mut self, proof: &Proof) -> Result<Proof, E> {
        let (p, base) = proof
            .assumptions
            .split_last()
            .expect("discharge requires assumption");
        let cid = self
            .hol
            .implication_intro(&context(base), p, &proof.term, &proof.cid)?;
        Ok(self.wrap(cid, imp(p, &proof.term), base))
    }
    pub fn mp(&mut self, conditional: &Proof, premise: &Proof) -> Result<Proof, E> {
        assert_eq!(conditional.assumptions, premise.assumptions);
        let cid = self.hol.implication_elim(&conditional.cid, &premise.cid)?;
        Ok(self.wrap(
            cid,
            conditional.term["args"][0]["args"][1].clone(),
            &premise.assumptions,
        ))
    }
    pub fn generalize(&mut self, proof: &Proof, var: &Value) -> Result<Proof, E> {
        let cid = self.hol.forall_intro(&proof.cid, var)?;
        Ok(self.wrap(cid, forall(var, &proof.term), &proof.assumptions))
    }
    pub fn specialize(&mut self, proof: &Proof, arg: &Value) -> Result<Proof, E> {
        let cid = self.hol.forall_elim(&proof.cid, arg)?;
        Ok(self.wrap(
            cid,
            substitute(&proof.term["body"], &proof.term["var"], arg),
            &proof.assumptions,
        ))
    }
    pub fn symmetry(&mut self, proof: &Proof) -> Result<Proof, E> {
        let cid = self.hol.symmetry(&proof.cid)?;
        Ok(self.wrap(
            cid,
            equal(&[proof.term["args"][1].clone(), proof.term["args"][0].clone()]),
            &proof.assumptions,
        ))
    }
    pub fn transitivity(&mut self, left: &Proof, right: &Proof) -> Result<Proof, E> {
        let cid = self.hol.transitivity(&left.cid, &right.cid)?;
        Ok(self.wrap(
            cid,
            equal(&[left.term["args"][0].clone(), right.term["args"][1].clone()]),
            &left.assumptions,
        ))
    }
    pub fn equality_mp(&mut self, equation: &Proof, premise: &Proof) -> Result<Proof, E> {
        let cid = self.hol.equality_mp(&equation.cid, &premise.cid)?;
        Ok(self.wrap(cid, equation.term["args"][1].clone(), &premise.assumptions))
    }
    pub fn congruence(&mut self, function: &Proof, arg: &Proof) -> Result<Proof, E> {
        let cid = self.hol.application_congruence(&function.cid, &arg.cid)?;
        let result = type_of(&function.term["args"][0])["cod"].clone();
        let app = |i| super::application(&function.term["args"][i], &arg.term["args"][i], &result);
        Ok(self.wrap(cid, equal(&[app(0), app(1)]), &function.assumptions))
    }
    pub fn beta(&mut self, term: &Value, assumptions: &[Value]) -> Result<Proof, E> {
        let cid = self.hol.beta(term, Some(&context(assumptions)))?;
        let result = substitute(&term["fn"]["body"], &term["fn"]["var"], &term["arg"]);
        Ok(self.wrap(cid, equal(&[term.clone(), result]), assumptions))
    }

    pub fn tautology(
        &mut self,
        template: &Value,
        bindings: &[(Value, Value)],
        assumptions: &[Value],
    ) -> Result<Proof, E> {
        let cid = self.hol.boolean_tautology(template, bindings)?;
        let mut term = bindings
            .iter()
            .rev()
            .fold(template.clone(), |body, (var, _)| forall(var, &body));
        for (_, arg) in bindings {
            term = substitute(&term["body"], &term["var"], arg);
        }
        let proof = self.wrap(cid, term, &[]);
        self.lift(&proof, assumptions)
    }
    /// Classical choice from the exact encoded existence statement, derived
    /// from witness choice and Bool cases. No quantified term is case-split.
    pub fn select_exists(
        &mut self,
        existence: &Proof,
        var: &Value,
        body: &Value,
    ) -> Result<Proof, E> {
        let selected = json!({"$type":"vc.cov.tm#select","var":var,"body":body});
        let q = substitute(body, var, &selected);
        let mut hypothetical = existence.assumptions.clone();
        hypothetical.push(body.clone());
        let witness = self.assumption(&hypothetical, hypothetical.len() - 1)?;
        let cid = self.hol.choose(&witness.cid, var, body, var)?;
        let chosen = self.wrap(cid, q.clone(), &hypothetical);
        let conditional = self.discharge(&chosen)?;
        let universal = self.generalize(&conditional, var)?;
        let mut negative = existence.assumptions.clone();
        negative.push(not(&q));
        let nq = self.assumption(&negative, negative.len() - 1)?;
        let universal = self.lift(&universal, &negative)?;
        let conditional = self.specialize(&universal, var)?;
        let a = variable("$choice_p", &bool_type());
        let b = variable("$choice_q", &bool_type());
        let contra = self.tautology(
            &imp(&imp(&a, &b), &imp(&not(&b), &not(&a))),
            &[(a, body.clone()), (b, q.clone())],
            &negative,
        )?;
        let contra = self.mp(&contra, &conditional)?;
        let nbody = self.mp(&contra, &nq)?;
        let all_negative = self.generalize(&nbody, var)?;
        let consequence = self.discharge(&all_negative)?;
        let a = variable("$choice_q", &bool_type());
        let b = variable("$choice_n", &bool_type());
        let finish = self.tautology(
            &imp(&imp(&not(&a), &b), &imp(&not(&b), &a)),
            &[(a, q), (b, forall(var, &not(body)))],
            &existence.assumptions,
        )?;
        let finish = self.mp(&finish, &consequence)?;
        self.mp(&finish, existence)
    }
}
