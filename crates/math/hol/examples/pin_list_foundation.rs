//! Offline identity generation. This does not submit or authenticate a proof.
//!
//! The raw body source is shared with the library; the generator builds later
//! descriptors/constants from freshly computed preceding addresses.

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value as Dasl;
use covalence_math_hol::{
    all, bool_type, equal, forall, function_type, imp, type_variable, variable,
};
use serde_json::{Value, json};

mod nat_foundation {
    pub use covalence_math_hol::nat_foundation::*;
}
mod typedef {
    pub use covalence_math_hol::typedef::{application, lambda};
}
#[path = "../src/list_foundation/representation.rs"]
mod representation;

fn emit(name: &str, rhs: &str, value: Value) -> Cid<Bdasl> {
    let canonical = covalence_math_hol::canonical_syntax(&value);
    let value = Dasl::from_json(&canonical.to_string()).unwrap();
    let cid = value.cid().unwrap();
    let digest = cid
        .digest()
        .iter()
        .map(|byte| format!("\\x{byte:02x}"))
        .collect::<String>();
    println!(
        "special_cid!({name}, {}_canonical_rhs,\n    b\"{digest}\", value = {rhs},\n);\n",
        name.to_lowercase()
    );
    cid
}
fn definition(body: Value) -> Value {
    json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":body})
}
fn symbol(cid: Cid<Bdasl>, element: &Value, ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid.to_string()},"tys":[element],"ty":ty})
}

fn main() {
    let element = type_variable("A");
    let source = representation::source_type(&element);
    let raw_empty_cid = emit(
        "RAW_EMPTY_DEF_CID",
        "definition(super::raw_empty_body(&super::generic_element()))",
        definition(representation::raw_empty_body(&element)),
    );
    let raw_cons_cid = emit(
        "RAW_CONS_DEF_CID",
        "definition(super::raw_cons_body(&super::generic_element()))",
        definition(representation::raw_cons_body(&element)),
    );
    let raw_empty = symbol(raw_empty_cid, &element, &source);
    let raw_cons = symbol(
        raw_cons_cid,
        &element,
        &representation::constructor_type(&element),
    );
    let predicate = representation::least_predicate(&element, &raw_empty, &raw_cons);
    let descriptor =
        json!({"$type":"vc.cov.def#typedef","name":"List","params":["A"],"predicate":predicate});
    let list_cid = emit("LIST_TYPE_CID", "syntax(super::descriptor())", descriptor);
    let list_type = json!({"$type":"vc.cov.ty#app","op":{"$link":list_cid.to_string()},"arity":1,"args":[element]});
    let abs_declaration = json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{list_cid}:abs"),"params":["A"],"ty":function_type(&source,&list_type)});
    let rep_declaration = json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{list_cid}:rep"),"params":["A"],"ty":function_type(&list_type,&source)});
    let abs_cid = emit(
        "LIST_ABS_CID",
        "syntax(super::abs_declaration())",
        abs_declaration,
    );
    let rep_cid = emit(
        "LIST_REP_CID",
        "syntax(super::rep_declaration())",
        rep_declaration,
    );
    let abstraction = symbol(abs_cid, &element, &function_type(&source, &list_type));
    let representation = symbol(rep_cid, &element, &function_type(&list_type, &source));
    let empty_body = typedef::application(&abstraction, &raw_empty, &list_type);
    let head = variable("x", &element);
    let tail = variable("xs", &list_type);
    let represented = typedef::application(&representation, &tail, &source);
    let prepend = representation::construct(&element, &raw_cons, &head, &represented);
    let cons_body = typedef::lambda(
        &head,
        &typedef::lambda(
            &tail,
            &typedef::application(&abstraction, &prepend, &list_type),
        ),
    );
    let empty_cid = emit(
        "EMPTY_DEF_CID",
        "definition(super::empty_body(&super::generic_element()))",
        definition(empty_body),
    );
    let cons_cid = emit(
        "CONS_DEF_CID",
        "definition(super::cons_body(&super::generic_element()))",
        definition(cons_body),
    );
    emit(
        "LIST_A_CID",
        "syntax(super::list_type(&super::generic_element()))",
        list_type.clone(),
    );
    emit(
        "REP_A_CID",
        "syntax(super::source_type(&super::generic_element()))",
        source.clone(),
    );
    emit(
        "RAW_EMPTY_TM_CID",
        "syntax(super::raw_empty(&super::generic_element()))",
        raw_empty,
    );
    emit(
        "RAW_CONS_TM_CID",
        "syntax(super::raw_cons(&super::generic_element()))",
        raw_cons,
    );
    emit(
        "EMPTY_TM_CID",
        "syntax(super::empty(&super::generic_element()))",
        symbol(empty_cid, &element, &list_type),
    );
    emit(
        "CONS_TM_CID",
        "syntax(super::constructor(&super::generic_element()))",
        symbol(
            cons_cid,
            &element,
            &function_type(&element, &function_type(&list_type, &list_type)),
        ),
    );
}
