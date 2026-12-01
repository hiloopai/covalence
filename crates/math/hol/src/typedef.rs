//! Ordinary polymorphic HOL type definitions through checked nonemptiness.
//!
//! The writer supplies only a nominal name and a proof CID. The checked rule
//! infers the closed predicate, witness and sorted type parameters. Descriptor
//! and declaration addresses are syntax identities, never theorem authority.

use crate::{
    Hol, NamedProof, all, bool_type, equal, forall, function_type, type_variable, variable,
};
use serde_json::{Value, json};

/// Both law certificate addresses returned by one userspace declaration call.
/// The caller must authenticate and replay each proof before using its law.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedefProofs {
    /// `|- forall x:T. abs (rep x) = x`.
    pub abs_rep: String,
    /// `|- forall y:S. P y = (rep (abs y) = y)`.
    pub rep_abs: String,
}

impl<E> Hol<'_, E> {
    /// Request an ordinary HOL type definition from a checked `|- P t` proof.
    ///
    /// `P` must be term-closed. The witness may contain free term variables and
    /// additional type variables; those do not enter the nominal descriptor.
    /// The kernel checks both certificates independently, including the entire
    /// nonemptiness proof dependency. A false callback cannot grant a law.
    pub fn new_basic_type_definition(
        &mut self,
        name: &str,
        nonempty: &str,
    ) -> Result<TypedefProofs, E> {
        let abs_rep = self.submit(&json!({"$type":"vc.cov.proof#typedefAbsRep",
            "name":name,"premise":{"$link":nonempty}}))?;
        let rep_abs = self.submit(&json!({"$type":"vc.cov.proof#typedefRepAbs",
            "name":name,"premise":{"$link":nonempty}}))?;
        Ok(TypedefProofs { abs_rep, rep_abs })
    }
}

/// A small fixed descriptor and a witness used only to prove its nonemptiness.
/// The parameter list is explanatory fixture data; the rule infers it from P.
#[derive(Clone, Debug)]
pub struct TypedefExample {
    /// Explicit nominal identity, distinct from display-only metadata.
    pub name: &'static str,
    /// Stable result prefix used by the multiple-proof example library.
    pub prefix: &'static str,
    /// Sorted predicate parameters, excluding witness-only variables.
    pub parameters: &'static [&'static str],
    /// Term-closed predicate of representation type to Bool.
    pub predicate: Value,
    /// Inhabitant expression, allowed to contain free term variables.
    pub witness: Value,
    /// Exposed representation type (checked against the predicate by the TCB).
    pub source: Value,
    descriptor_cid: String,
    abs_cid: String,
    rep_cid: String,
}

impl TypedefExample {
    /// Canonical definition bytes. Neither the witness nor its proof is stored.
    pub fn descriptor(&self) -> Value {
        json!({"$type":"vc.cov.def#typedef","name":self.name,
            "params":self.parameters,"predicate":crate::canonical_syntax(&self.predicate)})
    }

    /// Precomputed definition address; production performs no hash discovery.
    pub fn descriptor_cid(&self) -> &str {
        &self.descriptor_cid
    }

    /// Application of the nominal constructor to ordered checked arguments.
    /// Wrong argument counts/types remain kernel errors, not fixture authority.
    pub fn type_application(&self, arguments: &[Value]) -> Value {
        json!({"$type":"vc.cov.ty#app","op":{"$link":self.descriptor_cid.to_string()},
            "arity":self.parameters.len(),"args":arguments})
    }

    /// The generic constructor application appearing in the two laws.
    pub fn generic_type(&self) -> Value {
        self.type_application(
            &self
                .parameters
                .iter()
                .map(|p| type_variable(p))
                .collect::<Vec<_>>(),
        )
    }

    /// Canonical uniformly polymorphic abstraction declaration.
    pub fn abs_declaration(&self) -> Value {
        self.declaration("abs", &self.source, &self.generic_type())
    }

    /// Canonical uniformly polymorphic representation declaration.
    pub fn rep_declaration(&self) -> Value {
        self.declaration("rep", &self.generic_type(), &self.source)
    }

    fn declaration(&self, role: &str, domain: &Value, codomain: &Value) -> Value {
        json!({"$type":"vc.cov.def#schemeDecl",
            "name":format!("typedef:{}:{role}",self.descriptor_cid),
            "params":self.parameters,"ty":function_type(domain,codomain)})
    }

    /// Exact generic statements, including the guarded representation law.
    pub fn laws(&self) -> [Value; 2] {
        let arguments = self
            .parameters
            .iter()
            .map(|p| type_variable(p))
            .collect::<Vec<_>>();
        let ty = self.generic_type();
        let abs = constant(&self.abs_cid, &arguments, &function_type(&self.source, &ty));
        let rep = constant(&self.rep_cid, &arguments, &function_type(&ty, &self.source));
        let x = variable("x", &ty);
        let y = variable("y", &self.source);
        [
            forall(
                &x,
                &equal(&[
                    application(&abs, &application(&rep, &x, &self.source), &ty),
                    x.clone(),
                ]),
            ),
            forall(
                &y,
                &equal(&[
                    application(&self.predicate, &y, &bool_type()),
                    equal(&[
                        application(&rep, &application(&abs, &y, &ty), &self.source),
                        y.clone(),
                    ]),
                ]),
            ),
        ]
    }
}

/// Fixed fixtures used natively and by `hol.wasm`'s `typedefs` mode.
pub fn examples() -> Vec<TypedefExample> {
    let a = type_variable("A");
    let b = type_variable("B");
    let c = type_variable("C");
    let d = type_variable("D");
    let function = function_type(&a, &b);
    let r = variable("r", &a);
    let rf = variable("r", &function);
    let z = variable("z", &c);
    let f = variable("f", &function);
    let e = variable("e", &d);
    vec![
        TypedefExample {
            name: "Copy",
            prefix: "copy",
            parameters: &["A"],
            predicate: lambda(&r, &all(&[])),
            witness: variable("w", &a),
            source: a,
            descriptor_cid: special::COPY_DEF_CID.to_string(),
            abs_cid: special::COPY_ABS_CID.to_string(),
            rep_cid: special::COPY_REP_CID.to_string(),
        },
        TypedefExample {
            name: "FunctionCopy",
            prefix: "function_copy",
            parameters: &["A", "B"],
            predicate: lambda(&rf, &all(&[])),
            witness: f.clone(),
            source: function.clone(),
            descriptor_cid: special::FUNCTION_COPY_DEF_CID.to_string(),
            abs_cid: special::FUNCTION_COPY_ABS_CID.to_string(),
            rep_cid: special::FUNCTION_COPY_REP_CID.to_string(),
        },
        TypedefExample {
            name: "HiddenPredicateCopy",
            prefix: "hidden_copy",
            parameters: &["A", "B", "C"],
            predicate: lambda(&rf, &forall(&z, &equal(&[z.clone(), z.clone()]))),
            witness: application(&lambda(&e, &f), &e, &function),
            source: function,
            descriptor_cid: special::HIDDEN_COPY_DEF_CID.to_string(),
            abs_cid: special::HIDDEN_COPY_ABS_CID.to_string(),
            rep_cid: special::HIDDEN_COPY_REP_CID.to_string(),
        },
    ]
}

/// Exact assumption-free RHS terms returned in the example library's order.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let examples = examples();
    let mut result = Vec::new();
    for example in &examples {
        append_laws(&mut result, example.prefix, example.laws());
    }
    for (prefix, index, types) in instantiations(&examples) {
        append_laws(
            &mut result,
            prefix,
            examples[index]
                .laws()
                .map(|law| instantiate_syntax(&law, &types)),
        );
    }
    result
        .into_iter()
        .map(|(name, term)| (name, crate::canonical_syntax(&term)))
        .collect()
}

/// Produce sixteen full laws through ordinary replayable certificates.
/// The assumption-free witness proofs use truth/reflexivity, quantification,
/// beta and equality modus ponens. No result is asserted from fixture data.
pub fn run_typedef_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let examples = examples();
    let mut base = Vec::new();
    let mut results = Vec::new();
    for example in &examples {
        let body = if example.prefix == "hidden_copy" {
            let z = variable("z", &type_variable("C"));
            let reflexivity = hol.submit(&json!({"$type":"vc.cov.proof#eqRefl","term":z}))?;
            hol.submit(&json!({"$type":"vc.cov.proof#forallIntro","var":z,"premise":{"$link":reflexivity}}))?
        } else {
            hol.propositional(&all(&[]), &[])?
        };
        let instance = application(&example.predicate, &example.witness, &bool_type());
        let beta = hol.submit(&json!({"$type":"vc.cov.proof#beta","term":instance}))?;
        let reversed =
            hol.submit(&json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":beta}}))?;
        let nonempty = hol.submit(&json!({"$type":"vc.cov.proof#eqMp","equation":{"$link":reversed},"premise":{"$link":body}}))?;
        let laws = hol.new_basic_type_definition(example.name, &nonempty)?;
        append_proofs(&mut results, example.prefix, &laws);
        base.push(laws);
    }
    for (prefix, index, types) in instantiations(&examples) {
        let laws = if prefix == "hidden_copy_staged" {
            let initial =
                json!({"A":type_variable("E"),"B":type_variable("F"),"C":type_variable("G")});
            let stage = instantiate_proofs(&mut hol, &base[index], &initial)?;
            instantiate_proofs(
                &mut hol,
                &stage,
                &json!({"E":crate::nat_type(),"F":crate::nat_type(),"G":crate::nat_type()}),
            )?
        } else {
            instantiate_proofs(&mut hol, &base[index], &types)?
        };
        append_proofs(&mut results, prefix, &laws);
    }
    Ok(results)
}

fn instantiate_proofs<E>(
    hol: &mut Hol<'_, E>,
    laws: &TypedefProofs,
    types: &Value,
) -> Result<TypedefProofs, E> {
    Ok(TypedefProofs {
        abs_rep: hol.submit(&json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":laws.abs_rep},"types":types}))?,
        rep_abs: hol.submit(&json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":laws.rep_abs},"types":types}))?,
    })
}

fn instantiations(examples: &[TypedefExample]) -> Vec<(&'static str, usize, Value)> {
    let nat = crate::nat_type();
    vec![
        ("copy_bool", 0, json!({"A":bool_type()})),
        ("function_copy_merged", 1, json!({"A":nat,"B":nat})),
        ("hidden_copy_merged", 2, json!({"A":nat,"B":nat,"C":nat})),
        (
            "hidden_copy_nested",
            2,
            json!({
            "A":examples[0].type_application(std::slice::from_ref(&nat)),
            "B":examples[1].type_application(&[bool_type(),nat.clone()]),
            "C":examples[0].type_application(&[bool_type()])}),
        ),
        ("hidden_copy_staged", 2, json!({"A":nat,"B":nat,"C":nat})),
    ]
}

fn append_laws(out: &mut Vec<(String, Value)>, prefix: &str, laws: [Value; 2]) {
    for (suffix, law) in ["abs_rep", "rep_abs"].into_iter().zip(laws) {
        out.push((format!("{prefix}_{suffix}"), law));
    }
}
fn append_proofs(out: &mut Vec<NamedProof>, prefix: &str, laws: &TypedefProofs) {
    for (suffix, proof) in [("abs_rep", &laws.abs_rep), ("rep_abs", &laws.rep_abs)] {
        out.push(NamedProof {
            name: format!("{prefix}_{suffix}"),
            proof: proof.clone(),
        });
    }
}

/// Typed application syntax; the callback checks the duplicated result type.
pub fn application(function: &Value, argument: &Value, result_type: &Value) -> Value {
    json!({"$type":"vc.cov.tm#app","fn":function,"arg":argument,"ty":result_type})
}
/// Ordinary lambda syntax, carrying its typed binder.
pub fn lambda(var: &Value, body: &Value) -> Value {
    json!({"$type":"vc.cov.tm#lambda","var":var,"body":body})
}
fn constant(cid: &str, arguments: &[Value], ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid},"tys":arguments,"ty":ty})
}

// Expected-fixture substitution is used only for the above fixed statements:
// their binder names are distinct at every merged type. The checked theorem
// instantiation, including capture handling, is always done by the kernel.
fn instantiate_syntax(value: &Value, types: &Value) -> Value {
    if value["$type"] == "vc.cov.ty#var"
        && let Some(replacement) = value["name"].as_str().and_then(|name| types.get(name))
    {
        return replacement.clone();
    }
    match value {
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|v| instantiate_syntax(v, types))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), instantiate_syntax(v, types)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// Precomputed descriptor and polymorphic declaration addresses.
/// Each fixed string is checked against its canonical DASL RHS in a hash test.
pub mod special;
