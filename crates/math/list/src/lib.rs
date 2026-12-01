//! Untrusted compact list syntax and certificate-writing procedures.
//!
//! The primitive datatype is explicit: these builders do not claim a
//! conservative subtype derivation. Every returned proof CID must be replayed
//! by the checked host. Empty, cons, singleton and map have ordinary definitions.

use covalence_math_hol::{function_type, type_variable, variable};
use covalence_math_nat::{InstallError, Nat, application, literal};
use serde_json::{Value, json};

pub mod constructors;
pub mod proofs;
pub mod special;

pub use constructors::{cons_body, cons_symbol, empty_body, empty_symbol};
pub use proofs::{expected_theorems, run_library};

/// The primitive unary constructor descriptor, separate from any application.
pub fn list_descriptor() -> Value {
    json!({"$type":"vc.cov.typeOp#list","arity":1})
}

/// Ordered application of the unary List constructor.
pub fn list_type(element: &Value) -> Value {
    json!({"$type":"vc.cov.ty#app","op":{"$link":special::LIST_OP_CID.to_string()},"arity":1,"args":[element]})
}

/// A compact homogeneous DASL list; the element type is explicit even if empty.
pub fn list(element: &Value, items: &[Value]) -> Value {
    json!({"$type":"vc.cov.tm#list","element":element,"items":items})
}

/// The datatype constructor, used for symbolic lists and induction statements.
pub fn cons(head: &Value, tail: &Value) -> Value {
    json!({"$type":"vc.cov.tm#cons","head":head,"tail":tail})
}

/// Primitive operation syntax. The checker fixes its arity and full type.
pub fn operator(op: &str, element: &Value, accumulator: Option<&Value>) -> Value {
    json!({"$type":"vc.cov.tm#listOp","op":op,"element":element,"accumulator":accumulator})
}

/// `len : List A -> Nat`.
pub fn len(element: &Value, xs: &Value) -> Value {
    application(
        &operator("len", element, None),
        xs,
        covalence_math_hol::nat_type(),
    )
}

/// Zero-based indexing. Out-of-bounds evaluation fails; it grants no theorem.
pub fn at(element: &Value, xs: &Value, index: &Value) -> Value {
    let head = application(
        &operator("at", element, None),
        xs,
        function_type(&covalence_math_hol::nat_type(), element),
    );
    application(&head, index, element.clone())
}

/// Ordered concatenation of homogeneous lists.
pub fn cat(element: &Value, xs: &Value, ys: &Value) -> Value {
    let ty = list_type(element);
    application(
        &application(&operator("cat", element, None), xs, function_type(&ty, &ty)),
        ys,
        ty,
    )
}

/// `flatten : List (List A) -> List A`.
pub fn flatten(element: &Value, xss: &Value) -> Value {
    application(&operator("flatten", element, None), xss, list_type(element))
}

/// A left fold with independent element and accumulator types.
pub fn foldl(
    element: &Value,
    accumulator: &Value,
    step: &Value,
    initial: &Value,
    xs: &Value,
) -> Value {
    fold("foldl", element, accumulator, step, initial, xs)
}

/// A right fold with independent element and accumulator types.
pub fn foldr(
    element: &Value,
    accumulator: &Value,
    step: &Value,
    initial: &Value,
    xs: &Value,
) -> Value {
    fold("foldr", element, accumulator, step, initial, xs)
}

fn fold(
    op: &str,
    element: &Value,
    accumulator: &Value,
    step: &Value,
    initial: &Value,
    xs: &Value,
) -> Value {
    let list = list_type(element);
    let applied = application(
        &operator(op, element, Some(accumulator)),
        step,
        function_type(accumulator, &function_type(&list, accumulator)),
    );
    let started = application(&applied, initial, function_type(&list, accumulator));
    application(&started, xs, accumulator.clone())
}

/// Ordinary lambda syntax, checked at the receiving boundary.
pub fn lambda(var: &Value, body: &Value) -> Value {
    json!({"$type":"vc.cov.tm#lambda","var":var,"body":body})
}

/// Singleton's closed polymorphic body with readable binder spellings.
pub fn singleton_body(element: &Value) -> Value {
    let x = variable("x", element);
    lambda(&x, &cons(&x, &list(element, &[])))
}

/// Singleton is a userspace lambda, not an additional trusted operation.
pub fn singleton(element: &Value, item: &Value) -> Value {
    application(&singleton_body(element), item, list_type(element))
}

/// Map's closed body, defined using foldr and cons.
pub fn map_body(domain: &Value, codomain: &Value) -> Value {
    let f = variable("f", &function_type(domain, codomain));
    let xs = variable("xs", &list_type(domain));
    let x = variable("x", domain);
    let ys = variable("ys", &list_type(codomain));
    let item = application(&f, &x, codomain.clone());
    let step = lambda(&x, &lambda(&ys, &cons(&item, &ys)));
    let body = foldr(
        domain,
        &list_type(codomain),
        &step,
        &list(codomain, &[]),
        &xs,
    );
    lambda(&f, &lambda(&xs, &body))
}

/// Userspace map can change the element type.
pub fn map(domain: &Value, codomain: &Value, f: &Value, xs: &Value) -> Value {
    let applied = application(
        &map_body(domain, codomain),
        f,
        function_type(&list_type(domain), &list_type(codomain)),
    );
    application(&applied, xs, list_type(codomain))
}

/// Closed scheme declaration with explicit, ordered type parameter binders.
/// The checking callback validates every hidden type variable uniformly.
pub fn scheme(parameters: &[&str], body: Value) -> Value {
    json!({"$type":"vc.cov.def#schemeTerm","params":parameters,"body":body})
}

/// Explicitly instantiated singleton constant, retaining the scheme CID.
pub fn singleton_symbol(element: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":special::SINGLETON_DEF_CID.to_string()},"tys":[element],"ty":function_type(element,&list_type(element))})
}

/// Explicitly instantiated map constant with independent domain/codomain.
pub fn map_symbol(domain: &Value, codomain: &Value) -> Value {
    let ty = function_type(
        &function_type(domain, codomain),
        &function_type(&list_type(domain), &list_type(codomain)),
    );
    json!({"$type":"vc.cov.tm#const","def":{"$link":special::MAP_DEF_CID.to_string()},"tys":[domain,codomain],"ty":ty})
}

/// Installed userspace schemes, authenticated against precomputed identities.
/// This marker grants no theorem or instance authority: each use is checked.
pub struct ListDefinitions(());

impl ListDefinitions {
    /// Install empty, cons, singleton and map through the checked callback.
    ///
    /// # Errors
    /// Propagates rejection and rejects a callback returning a different CID.
    pub fn install<E>(
        mut define: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<Self, InstallError<E>> {
        let (a, b) = generic_types();
        for (declaration, expected) in [
            (scheme(&["A"], empty_body(&a)), special::EMPTY_DEF_CID),
            (scheme(&["A"], cons_body(&a)), special::CONS_DEF_CID),
            (
                scheme(&["A"], singleton_body(&a)),
                special::SINGLETON_DEF_CID,
            ),
            (scheme(&["A", "B"], map_body(&a, &b)), special::MAP_DEF_CID),
        ] {
            let actual = define(&declaration.to_string()).map_err(InstallError::Source)?;
            if actual.parse::<special::Cid>().ok() != Some(expected) {
                return Err(InstallError::Identity { expected, actual });
            }
        }
        Ok(Self(()))
    }

    /// Build empty through its explicitly instantiated checked scheme.
    pub fn empty(&self, element: &Value) -> Value {
        empty_symbol(element)
    }

    /// Build cons through its explicitly instantiated checked scheme.
    pub fn cons(&self, element: &Value, head: &Value, tail: &Value) -> Value {
        let list = list_type(element);
        let applied = application(&cons_symbol(element), head, function_type(&list, &list));
        application(&applied, tail, list)
    }

    /// Build singleton through its explicitly instantiated checked scheme.
    pub fn singleton(&self, element: &Value, item: &Value) -> Value {
        application(&singleton_symbol(element), item, list_type(element))
    }

    /// Build map through its explicitly instantiated checked scheme.
    pub fn map(&self, domain: &Value, codomain: &Value, f: &Value, xs: &Value) -> Value {
        let applied = application(
            &map_symbol(domain, codomain),
            f,
            function_type(&list_type(domain), &list_type(codomain)),
        );
        application(&applied, xs, list_type(codomain))
    }
}

/// Builtin natural zero as canonical magnitude bytes.
pub fn zero() -> Value {
    literal(&Nat::ZERO)
}

/// Natural successor syntax.
pub fn succ(value: &Value) -> Value {
    json!({"$type":"vc.cov.tm#succ","arg":value})
}

/// The ordinary primitive-Nat addition lambda.
pub fn add(lhs: &Value, rhs: &Value) -> Value {
    let first = application(
        &covalence_math_nat::bodies::add(),
        lhs,
        function_type(
            &covalence_math_hol::nat_type(),
            &covalence_math_hol::nat_type(),
        ),
    );
    application(&first, rhs, covalence_math_hol::nat_type())
}

/// Canonical generic type variables used in precomputed operation declarations.
pub fn generic_types() -> (Value, Value) {
    (type_variable("A"), type_variable("B"))
}
