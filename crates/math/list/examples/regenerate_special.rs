//! Explicit offline regeneration; production uses checked-in digest bytes.

use covalence_math_hol::function_type;
use covalence_math_list::{
    cons_body, empty_body, generic_types, list_descriptor, list_type, map_body, operator, scheme,
    singleton_body,
};
use covalence_math_nat::special::{Cid, value};
use serde_json::json;
use std::fmt::Write as _;

fn emit(
    output: &mut String,
    name: &str,
    rhs: &str,
    canonical: covalence_math_nat::special::Value,
) -> Cid {
    let cid = canonical.cid().unwrap();
    let digest = cid
        .digest()
        .iter()
        .map(|byte| format!("\\x{byte:02x}"))
        .collect::<String>();
    writeln!(
        output,
        "special_cid!(pub {name}, {}_matches_rhs,\n    b\"{digest}\", value = {rhs},\n);\n",
        name.to_lowercase()
    )
    .unwrap();
    cid
}

fn main() {
    let mut output = String::new();
    emit(
        &mut output,
        "LIST_OP_CID",
        "value(crate::list_descriptor())",
        value(list_descriptor()),
    );
    let (a, b) = generic_types();
    emit(
        &mut output,
        "LIST_A_CID",
        "value(crate::list_type(&crate::generic_types().0))",
        value(list_type(&a)),
    );
    for (op, accumulator) in [
        ("len", None),
        ("at", None),
        ("cat", None),
        ("foldl", Some(&b)),
        ("foldr", Some(&b)),
        ("flatten", None),
    ] {
        let rhs = if accumulator.is_some() {
            format!(
                "value(crate::operator(\"{op}\", &crate::generic_types().0, Some(&crate::generic_types().1)))"
            )
        } else {
            format!("value(crate::operator(\"{op}\", &crate::generic_types().0, None))")
        };
        emit(
            &mut output,
            &format!("{}_TM_CID", op.to_uppercase()),
            &rhs,
            value(operator(op, &a, accumulator)),
        );
    }
    let singleton = emit(
        &mut output,
        "SINGLETON_DEF_CID",
        "value(crate::scheme(&[\"A\"],crate::singleton_body(&crate::generic_types().0)))",
        value(scheme(&["A"], singleton_body(&a))),
    );
    let empty = emit(
        &mut output,
        "EMPTY_DEF_CID",
        "value(crate::scheme(&[\"A\"],crate::empty_body(&crate::generic_types().0)))",
        value(scheme(&["A"], empty_body(&a))),
    );
    let cons = emit(
        &mut output,
        "CONS_DEF_CID",
        "value(crate::scheme(&[\"A\"],crate::cons_body(&crate::generic_types().0)))",
        value(scheme(&["A"], cons_body(&a))),
    );
    emit(
        &mut output,
        "EMPTY_A_LITERAL_CID",
        "value(crate::list(&crate::generic_types().0,&[]))",
        value(empty_body(&a)),
    );
    emit(
        &mut output,
        "EMPTY_TM_CID",
        "value(crate::empty_symbol(&crate::generic_types().0))",
        value(
            json!({"$type":"vc.cov.tm#const","def":{"$link":empty.to_string()},"tys":[a],"ty":list_type(&a)}),
        ),
    );
    emit(
        &mut output,
        "CONS_TM_CID",
        "value(crate::cons_symbol(&crate::generic_types().0))",
        value(
            json!({"$type":"vc.cov.tm#const","def":{"$link":cons.to_string()},"tys":[a],"ty":function_type(&a,&function_type(&list_type(&a),&list_type(&a)))}),
        ),
    );
    let map = emit(
        &mut output,
        "MAP_DEF_CID",
        "value(crate::scheme(&[\"A\",\"B\"],crate::map_body(&crate::generic_types().0,&crate::generic_types().1)))",
        value(scheme(&["A", "B"], map_body(&a, &b))),
    );
    emit(
        &mut output,
        "SINGLETON_TM_CID",
        "value(crate::singleton_symbol(&crate::generic_types().0))",
        value(
            json!({"$type":"vc.cov.tm#const","def":{"$link":singleton.to_string()},"tys":[a],"ty":function_type(&a,&list_type(&a))}),
        ),
    );
    emit(
        &mut output,
        "MAP_TM_CID",
        "value(crate::map_symbol(&crate::generic_types().0,&crate::generic_types().1))",
        value(
            json!({"$type":"vc.cov.tm#const","def":{"$link":map.to_string()},"tys":[a,b],"ty":function_type(&function_type(&a,&b),&function_type(&list_type(&a),&list_type(&b)))}),
        ),
    );
    println!("{}", output.trim_end());
}
