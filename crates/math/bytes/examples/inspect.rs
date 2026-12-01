//! Small native API demonstration using the same untrusted syntax as guests.

use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use covalence_math_bytes::{bytes_literal, len, prove_subtype, storage};
use covalence_math_nat::{StandardDefinitions, literal, nat_type, special::value};
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cas = Arc::new(MemoryCas::default());
    let mut kernel = KernelSession::new(cas);
    StandardDefinitions::install(|body| kernel.define_json(body).map(|cid| cid.to_string()))?;
    let subtype = prove_subtype(|step| kernel.submit_json(step).map(|r| r.proof.to_string()))?;
    let packed = bytes_literal(&[0, 255, 65, 66]);
    let receipt = kernel.submit_json(
        &json!({"$type":"vc.cov.proof#termReduce", "term":len(&packed)}).to_string(),
    )?;
    println!("byte nonemptiness proof: {}", subtype.nonempty);
    println!("packed term: {}", value(packed).to_json()?);
    println!("checked length sequent: {}", receipt.judgment.to_json()?);

    let element = value(nat_type());
    let mut blocks = BTreeMap::new();
    let (a, bytes) = storage::encode(&storage::leaf(
        element.clone(),
        vec![value(literal(&1_u8.into())), value(literal(&2_u8.into()))],
    ))?;
    blocks.insert(a, bytes);
    let (b, bytes) = storage::encode(&storage::leaf(
        element.clone(),
        vec![value(literal(&3_u8.into()))],
    ))?;
    blocks.insert(b, bytes);
    let (root, bytes) = storage::encode(&storage::node(element.clone(), &[a, b, a]))?;
    blocks.insert(root, bytes);
    let list = storage::Loader::default().load(
        root,
        &element,
        |cid| Ok(blocks.get(&cid).cloned()),
        |term| kernel.term(term).map(|_| ()).map_err(|e| e.to_string()),
    )?;
    println!("segment storage CID: {}", root.0);
    println!("interpreted list term CID: {}", list.cid()?);
    println!("interpreted order: {}", list.to_json()?);
    // Returning a decoded Value grants no truth: reduction requires replay.
    let json = json!({"$type":"vc.cov.proof#termReduce", "term":covalence_math_list::len(&nat_type(), &serde_json::from_str::<serde_json::Value>(&list.to_json()?)?)});
    let proof = kernel.submit(Value::from_json(&json.to_string())?)?;
    println!(
        "checked segment length sequent: {}",
        proof.judgment.to_json()?
    );
    Ok(())
}
