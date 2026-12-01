#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
//! Experimental, fail-closed scalar and owned-byte RefinedC annotation elaboration.
use covalence_lean_translate_assertion as pure;
use std::collections::HashSet;
type Result<T> = std::result::Result<T, String>;
#[derive(Debug, PartialEq)]
struct Attr {
    name: String,
    values: Vec<String>,
    offset: usize,
}
fn attrs(source: &str) -> Result<Vec<Attr>> {
    let mut i = 0;
    let mut out = vec![];
    let b = source.as_bytes();
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == b.len() {
            break;
        }
        let start = i;
        if !source[i..].starts_with("[[rc::") {
            return Err(format!("expected [[rc:: attribute at byte {i}"));
        }
        i += 6;
        let name_start = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        let name = source[name_start..i].to_owned();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if b.get(i) != Some(&b'(') {
            return Err(format!("attribute {name} at byte {start}: expected ("));
        }
        i += 1;
        let mut values = vec![];
        loop {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if b.get(i) != Some(&b'"') {
                return Err(format!(
                    "attribute {name} at byte {i}: expected quoted payload"
                ));
            }
            i += 1;
            let value_start = i;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' {
                    if b.get(i + 1) != Some(&b'\\') {
                        return Err(format!(
                            "attribute {name} at byte {i}: only escaped backslash is supported"
                        ));
                    }
                    i += 2;
                } else if b[i].is_ascii_control() {
                    return Err(format!(
                        "attribute {name} at byte {i}: control characters unsupported"
                    ));
                } else {
                    i += 1;
                }
            }
            if i == b.len() {
                return Err(format!("attribute {name}: unterminated string"));
            }
            values.push(source[value_start..i].replace("\\\\", "\\"));
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if b.get(i) == Some(&b',') {
                i += 1;
                continue;
            }
            if !source[i..].starts_with(")]]") {
                return Err(format!("attribute {name} at byte {i}: expected )]]"));
            }
            i += 3;
            break;
        }
        out.push(Attr {
            name,
            values,
            offset: start,
        });
    }
    if out.is_empty() {
        return Err("empty annotation block".into());
    }
    Ok(out)
}
fn identifier(s: &str) -> bool {
    s.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn kind(s: &str) -> Result<&str> {
    if ["i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64"].contains(&s) {
        Ok(s)
    } else {
        Err(format!(
            "unsupported integer type {s:?}; target-dependent types need an explicit model"
        ))
    }
}
fn bounds(k: &str, max: bool) -> Result<String> {
    kind(k)?;
    let width: u32 = k[1..].parse().unwrap();
    let n: i128 = if k.starts_with('i') {
        if max {
            (1i128 << (width - 1)) - 1
        } else {
            -(1i128 << (width - 1))
        }
    } else if max {
        (1i128 << width) - 1
    } else {
        0
    };
    Ok(format!("({n})"))
}
fn payload(s: &str) -> Result<&str> {
    let s = s.trim();
    if s.starts_with('{') {
        s.strip_prefix('{')
            .and_then(|x| x.strip_suffix('}'))
            .map(str::trim)
            .ok_or_else(|| "unbalanced expression braces".into())
    } else {
        Ok(s)
    }
}
// Only these explicitly enumerated Rocq integer tokens are translated. Everything
// else reaches the strict shared parser and fails rather than becoming host code.
fn normalize(s: &str) -> Result<String> {
    if s.contains(['!', '&', '|']) {
        return Err(
            "Boolean operators !, &&, || are outside the supported Rocq proposition subset".into(),
        );
    }
    let s = s
        .replace('≤', " <= ")
        .replace('≥', " >= ")
        .replace("/\\", " && ")
        .replace("\\/", " || ");
    let mut out = String::new();
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c.is_ascii_alphabetic() || c == '_' {
            let mut end = i + c.len_utf8();
            while let Some(&(j, d)) = chars.peek() {
                if d.is_ascii_alphanumeric() || d == '_' {
                    chars.next();
                    end = j + d.len_utf8();
                } else {
                    break;
                }
            }
            let word = &s[i..end];
            if word == "max_int" || word == "min_int" {
                while chars.peek().is_some_and(|(_, d)| d.is_ascii_whitespace()) {
                    chars.next();
                }
                let mut ty = String::new();
                while let Some(&(_, d)) = chars.peek() {
                    if d.is_ascii_alphanumeric() || d == '_' {
                        ty.push(d);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push_str(&bounds(&ty, word == "max_int")?);
            } else {
                out.push_str(match word {
                    "True" => "true",
                    "False" => "false",
                    _ => word,
                });
            }
        } else if c == '=' {
            // RefinedC payloads are Rocq propositions; C-style == is not Rocq =.
            if chars.peek().is_some_and(|(_, d)| *d == '=') {
                return Err("Rocq equality is =, not ==".into());
            }
            out.push_str("==");
        } else {
            out.push(c);
        }
    }
    // <= and >= must retain their single equals after the Rocq equality pass.
    Ok(out.replace("<==", "<=").replace(">==", ">="))
}
fn check_expr(e: &pure::Expr, declared: &HashSet<String>) -> Result<()> {
    match e {
        pure::Expr::Var(x) if !declared.contains(x) => {
            Err(format!("undeclared refinement parameter {x:?}"))
        }
        pure::Expr::Neg(e) => check_expr(e, declared),
        pure::Expr::Bin(_, a, b) => {
            check_expr(a, declared)?;
            check_expr(b, declared)
        }
        _ => Ok(()),
    }
}
fn check_formula(f: &pure::Formula, declared: &HashSet<String>) -> Result<()> {
    match f {
        pure::Formula::Bool(_) => Ok(()),
        pure::Formula::Cmp(_, a, b) => {
            check_expr(a, declared)?;
            check_expr(b, declared)
        }
        pure::Formula::Not(a) => check_formula(a, declared),
        pure::Formula::Bin(_, a, b) => {
            check_formula(a, declared)?;
            check_formula(b, declared)
        }
    }
}
fn term(s: &str, declared: &HashSet<String>) -> Result<pure::Expr> {
    if !s.trim().starts_with('{') && !identifier(s.trim()) {
        return Err("non-identifier refinement expressions require {...}".into());
    }
    let text = normalize(payload(s)?)?;
    let c = pure::parse(
        &format!("({text}) == 0"),
        pure::Syntax::Cn,
        pure::Mode::Assertion,
    )
    .map_err(|e| e.to_string())?;
    match &c.post[0] {
        pure::Formula::Cmp(op, a, _) if *op == pure::Comparison::Equal => {
            check_expr(a, declared)?;
            Ok(a.clone())
        }
        _ => Err("expected integer refinement expression".into()),
    }
}
fn proposition(s: &str, declared: &HashSet<String>) -> Result<pure::Formula> {
    if !s.trim().starts_with('{') && !["True", "False"].contains(&s.trim()) {
        return Err("pure comparison propositions require {...}".into());
    }
    let text = normalize(payload(s)?)?;
    let c =
        pure::parse(&text, pure::Syntax::Cn, pure::Mode::Assertion).map_err(|e| e.to_string())?;
    check_formula(&c.post[0], declared)?;
    Ok(c.post[0].clone())
}
fn refinement(s: &str, declared: &HashSet<String>) -> Result<String> {
    let parts: Vec<_> = s.split('@').map(str::trim).collect();
    let (value, ty) = match parts.as_slice() {
        [ty] => ("none".into(), *ty),
        [value, ty] => (
            format!("some {}", render_expr(&term(value, declared)?)?),
            *ty,
        ),
        _ => return Err("expected optional value @ int<T>".into()),
    };
    let ty = ty
        .strip_prefix("int<")
        .and_then(|s| s.strip_suffix('>'))
        .ok_or("only scalar int<T> refinements supported")?;
    let k = kind(ty.trim())?;
    Ok(format!("{{ kind := .{k}, value := {value} }}"))
}
fn render_expr(expr: &pure::Expr) -> Result<String> {
    covalence_lean_emit::Lean {
        inferred_constructors: true,
        ..Default::default()
    }
    .term(&pure::lower_expr(expr))
    .map_err(|e| e.to_string())
}
fn conjunction(fs: &[pure::Formula]) -> Result<String> {
    covalence_lean_emit::Lean {
        inferred_constructors: true,
        ..Default::default()
    }
    .term(&pure::lower_conjunction(fs))
    .map_err(|e| e.to_string())
}
fn owned_value(s: &str, declared: &HashSet<String>) -> Result<pure::Expr> {
    let parts: Vec<_> = s.split('@').map(str::trim).collect();
    match parts.as_slice() {
        [value, "int<u8>"] => term(value, declared),
        _ => Err("owned cells require a singleton VALUE @ int<u8>".into()),
    }
}
struct OwnedParameters {
    names: Vec<String>,
    locations: Vec<String>,
    declared: HashSet<String>,
}

fn owned_parameters(attrs: &[Attr]) -> Result<OwnedParameters> {
    let mut names = vec![];
    let mut locations = vec![];
    let mut all = HashSet::new();
    let mut declared = HashSet::new();
    let mut params_seen = false;
    for a in attrs.iter().filter(|a| a.name == "parameters") {
        if params_seen {
            return Err("duplicate parameters attribute".into());
        }
        params_seen = true;
        for p in &a.values {
            let (name, ty) = p
                .split_once(':')
                .ok_or("expected parameter name : Z or loc")?;
            let name = name.trim();
            if !identifier(name)
                || [
                    "True", "False", "true", "false", "max_int", "min_int", "requires", "ensures",
                    "own", "void",
                ]
                .contains(&name)
            {
                return Err("unsupported owned parameter name".into());
            }
            if !all.insert(name.to_owned()) {
                return Err("duplicate parameter".into());
            }
            match ty.trim() {
                "Z" => {
                    declared.insert(name.to_owned());
                    names.push(format!("{name:?}"));
                }
                "loc" => locations.push(name.to_owned()),
                _ => return Err("owned parameters support only Z and loc".into()),
            }
        }
    }
    Ok(OwnedParameters {
        names,
        locations,
        declared,
    })
}

fn translate_owned(attrs: &[Attr]) -> Result<String> {
    let OwnedParameters {
        names,
        locations,
        declared,
    } = owned_parameters(attrs)?;
    if locations.is_empty() {
        return Err("at least one location ghost is required".into());
    }
    let pointer = &locations[0];
    let mut inputs = None;
    let mut outputs = std::collections::HashMap::new();
    let mut returns = false;
    let mut pre = vec![];
    let mut post = vec![];
    for a in attrs {
        let result: Result<()> = (|| {
            match a.name.as_str() {
                "parameters" => {}
                "args" => {
                    if inputs.is_some() || a.values.len() != locations.len() {
                        return Err(
                            "exactly one owned pointer argument per location is required".into(),
                        );
                    }
                    let mut seen = HashSet::new();
                    let mut cells = vec![];
                    for value in &a.values {
                        let (location, ty) = value
                            .split_once('@')
                            .ok_or("expected p @ &own<VALUE @ int<u8>>")?;
                        let location = location.trim();
                        if !locations.iter().any(|p| p == location)
                            || !seen.insert(location.to_owned())
                        {
                            return Err(
                                "owned arguments must use distinct declared location ghosts".into(),
                            );
                        }
                        let inner = ty
                            .trim()
                            .strip_prefix("&own<")
                            .and_then(|s| s.strip_suffix('>'))
                            .ok_or("only &own<VALUE @ int<u8>> supported")?;
                        cells.push((location.to_owned(), owned_value(inner, &declared)?));
                    }
                    inputs = Some(cells);
                }
                "returns" => {
                    if returns || a.values.as_slice() != ["void"] {
                        return Err(
                            "owned mode supports only a single void return annotation".into()
                        );
                    }
                    returns = true;
                }
                "requires" => {
                    for v in &a.values {
                        pre.push(proposition(v, &declared)?);
                    }
                }
                "ensures" => {
                    for v in &a.values {
                        if let Some(cell) = v.strip_prefix("own ") {
                            let (location, value) = cell
                                .split_once(':')
                                .ok_or("expected own p : VALUE @ int<u8>")?;
                            let location = location.trim();
                            if !locations.iter().any(|p| p == location) {
                                return Err(
                                    "owned output must return a declared argument location".into(),
                                );
                            }
                            if outputs
                                .insert(location.to_owned(), owned_value(value.trim(), &declared)?)
                                .is_some()
                            {
                                return Err("duplicate owned output".into());
                            }
                        } else {
                            post.push(proposition(v, &declared)?);
                        }
                    }
                }
                other => return Err(format!("unsupported attribute rc::{other}")),
            }
            Ok(())
        })();
        result.map_err(|e| format!("attribute rc::{} at byte {}: {e}", a.name, a.offset))?;
    }
    let inputs = inputs.ok_or("missing owned pointer arguments")?;
    if outputs.len() != inputs.len() {
        return Err("missing owned output (ownership is never silently discarded)".into());
    }
    if locations.len() > 1 {
        let cells = inputs
            .iter()
            .map(|(location, input)| {
                Ok(format!(
                    "{{ pointer := {location:?}, input := {}, output := {} }}",
                    render_expr(input)?,
                    render_expr(&outputs[location])?
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let locs = locations
            .iter()
            .map(|p| format!("{p:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(format!(
            "import Silmaril.Compile.C.Sem.RefinedCOwnedBundleFrontend\n\nopen Silmaril.Cerberus.Assertion\nopen Silmaril.Compile.C.Sem\nopen RefinedCOwnedBundleFrontend\n\ndef translatedContract : Contract :=\n  {{ parameters := [{}]\n    locations := [{locs}]\n    cells := [{cells}]\n    requires := {}\n    ensures := {} }}\n\ndef translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)\n    (initial final : C1.Memory) : Prop :=\n  translatedContract.leanGoal before after locations args initial final\n\ntheorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)\n    (initial final : C1.Memory) :\n    translatedGoal before after locations args initial final ↔\n      translatedContract.obligation before after locations args initial final :=\n  Contract.leanGoal_correct translatedContract before after locations args initial final\n",
            names.join(", "),
            conjunction(&pre)?,
            conjunction(&post)?
        ));
    }
    let input = &inputs[0].1;
    let output = &outputs[pointer];
    Ok(format!(
        "import Silmaril.Compile.C.Sem.RefinedCOwnedFrontend\n\nopen Silmaril.Cerberus.Assertion\nopen Silmaril.Compile.C.Sem\nopen RefinedCOwnedFrontend\n\ndef translatedContract : Contract :=\n  {{ parameters := [{}]\n    locations := [{pointer:?}]\n    pointer := {pointer:?}\n    input := {}\n    output := {}\n    requires := {}\n    ensures := {} }}\n\ndef translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)\n    (initial final : C1.Memory) : Prop :=\n  translatedContract.leanGoal before after locations args initial final\n\ntheorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)\n    (initial final : C1.Memory) :\n    translatedGoal before after locations args initial final ↔\n      translatedContract.obligation before after locations args initial final :=\n  Contract.leanGoal_correct translatedContract before after locations args initial final\n",
        names.join(", "),
        render_expr(input)?,
        render_expr(output)?,
        conjunction(&pre)?,
        conjunction(&post)?
    ))
}
// Explicit wider-ownership route; legacy byte emission remains unchanged.
fn translate_owned_u64(attrs: &[Attr]) -> Result<String> {
    let OwnedParameters {
        names,
        locations,
        declared,
    } = owned_parameters(attrs)?;
    if locations.len() != 1 {
        return Err("u64 ownership requires exactly one location ghost".into());
    }
    let pointer = &locations[0];
    let cell_value = |s: &str| -> Result<pure::Expr> {
        let parts: Vec<_> = s.split('@').map(str::trim).collect();
        match parts.as_slice() {
            [value, "int<u64>"] => term(value, &declared),
            _ => Err("owned u64 cells require singleton VALUE @ int<u64>".into()),
        }
    };
    let mut args = None;
    let mut input = None;
    let mut output = None;
    let mut returns = None;
    let mut pre = vec![];
    let mut post = vec![];
    for a in attrs {
        let result: Result<()> = (|| {
            match a.name.as_str() {
                "parameters" => {}
                "args" => {
                    if args.is_some() {
                        return Err("duplicate args attribute".into());
                    }
                    let mut emitted = vec![];
                    let mut seen = HashSet::new();
                    let mut semantic_args = HashSet::new();
                    for value in &a.values {
                        if !seen.insert(value.trim()) {
                            return Err("duplicate argument annotation".into());
                        }
                        if value.contains("&own") {
                            let (location, ty) = value
                                .split_once('@')
                                .ok_or("expected p @ &own<VALUE @ int<u64>>")?;
                            if location.trim() != pointer || input.is_some() {
                                return Err("exactly one owned pointer at the declared location is required".into());
                            }
                            let inner = ty
                                .trim()
                                .strip_prefix("&own<")
                                .and_then(|s| s.strip_suffix('>'))
                                .ok_or("expected &own<VALUE @ int<u64>>")?;
                            input = Some(cell_value(inner)?);
                            emitted.push(format!(".pointer {pointer:?}"));
                        } else {
                            emitted.push(format!(".scalar {}", refinement(value, &declared)?));
                        }
                        if !semantic_args.insert(emitted.last().unwrap().clone()) {
                            return Err("duplicate argument annotation".into());
                        }
                    }
                    args = Some(emitted);
                }
                "returns" => {
                    if returns.is_some() || a.values.len() != 1 {
                        return Err("expected one return annotation".into());
                    }
                    returns = Some(if a.values[0] == "void" {
                        "none".into()
                    } else {
                        format!("some {}", refinement(&a.values[0], &declared)?)
                    });
                }
                "requires" => {
                    for value in &a.values {
                        pre.push(proposition(value, &declared)?);
                    }
                }
                "ensures" => {
                    for value in &a.values {
                        if let Some(cell) = value.strip_prefix("own ") {
                            let (location, value) = cell
                                .split_once(':')
                                .ok_or("expected own p : VALUE @ int<u64>")?;
                            if location.trim() != pointer || output.is_some() {
                                return Err("duplicate or retargeted owned output".into());
                            }
                            output = Some(cell_value(value.trim())?);
                        } else {
                            post.push(proposition(value, &declared)?);
                        }
                    }
                }
                other => return Err(format!("unsupported attribute rc::{other}")),
            }
            Ok(())
        })();
        result.map_err(|e| format!("attribute rc::{} at byte {}: {e}", a.name, a.offset))?;
    }
    let args = args.ok_or("missing arguments")?;
    let input = input.ok_or("missing owned u64 pointer argument")?;
    let output = output.ok_or("missing owned output (ownership is never silently discarded)")?;
    let returns = returns.unwrap_or_else(|| "none".into());
    Ok(format!(
        "import Silmaril.Compile.C.Sem.RefinedCOwnedUint64Frontend\n\nopen Silmaril.Cerberus.Assertion\nopen Silmaril.Compile.C.Sem\nopen RefinedCOwnedUint64Frontend\n\ndef translatedContract : Contract :=\n  {{ parameters := [{}]\n    locations := [{pointer:?}]\n    pointer := {pointer:?}\n    input := {}\n    output := {}\n    args := [{}]\n    returns := {returns}\n    requires := {}\n    ensures := {} }}\n\ndef translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)\n    (result : Int) (initial final : C1.Memory) : Prop :=\n  translatedContract.leanGoal before after locations args result initial final\n\ntheorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)\n    (result : Int) (initial final : C1.Memory) :\n    translatedGoal before after locations args result initial final ↔\n      translatedContract.obligation before after locations args result initial final :=\n  Contract.leanGoal_correct translatedContract before after locations args result initial final\n",
        names.join(", "),
        render_expr(&input)?,
        render_expr(&output)?,
        args.join(", "),
        conjunction(&pre)?,
        conjunction(&post)?
    ))
}

/// Translate the supported RefinedC annotation fragment using the Lean compatibility renderer.
///
/// Whole-file layout is still target-specific; shared integer assertions lower
/// through the assertion library and structured term renderer.
pub fn translate(source: &str) -> Result<String> {
    let attrs = attrs(source)?;
    let owned = attrs.iter().any(|a| {
        a.values.iter().any(|v| {
            v.contains("&own")
                || v.starts_with("own ")
                || (a.name == "parameters"
                    && v.split_once(':').is_some_and(|(_, ty)| ty.trim() == "loc"))
        })
    });
    if owned {
        let wide_owned = attrs.iter().any(|a| {
            a.values
                .iter()
                .any(|v| (v.contains("&own") || v.starts_with("own ")) && v.contains("int<u64>"))
        });
        if wide_owned {
            return translate_owned_u64(&attrs);
        }
        return translate_owned(&attrs);
    }
    let mut names = vec![];
    let mut declared = HashSet::new();
    let mut params_seen = false;
    for a in &attrs {
        if a.name == "parameters" {
            if params_seen {
                return Err(format!(
                    "duplicate parameters attribute at byte {}",
                    a.offset
                ));
            }
            params_seen = true;
            for p in &a.values {
                let (name, ty) = p.split_once(':').ok_or("expected parameter name : Z")?;
                let name = name.trim();
                if ty.trim() != "Z"
                    || !identifier(name)
                    || [
                        "True", "False", "true", "false", "max_int", "min_int", "requires",
                        "ensures",
                    ]
                    .contains(&name)
                {
                    return Err(format!(
                        "unsupported parameter {p:?}; expected ASCII name : Z"
                    ));
                }
                if !declared.insert(name.to_owned()) {
                    return Err(format!("duplicate parameter {name:?}"));
                }
                names.push(format!("{name:?}"));
            }
        }
    }
    let mut args = None;
    let mut ret = None;
    let mut pre = vec![];
    let mut post = vec![];
    for a in &attrs {
        let result: Result<()> = (|| {
            match a.name.as_str() {
                "parameters" => {}
                "args" => {
                    if args.is_some() {
                        return Err("duplicate args attribute".into());
                    }
                    args = Some(
                        a.values
                            .iter()
                            .map(|v| refinement(v, &declared))
                            .collect::<Result<Vec<_>>>()?,
                    );
                }
                "returns" => {
                    if ret.is_some() || a.values.len() != 1 {
                        return Err("returns requires exactly one value and cannot repeat".into());
                    }
                    ret = Some(refinement(&a.values[0], &declared)?);
                }
                "requires" => {
                    for v in &a.values {
                        pre.push(proposition(v, &declared)?);
                    }
                }
                "ensures" => {
                    for v in &a.values {
                        post.push(proposition(v, &declared)?);
                    }
                }
                other => return Err(format!("unsupported attribute rc::{other}")),
            }
            Ok(())
        })();
        result.map_err(|e| format!("attribute rc::{} at byte {}: {e}", a.name, a.offset))?;
    }
    let ret = ret.ok_or("missing rc::returns (no inferred or silently omitted return type)")?;
    let args = args.unwrap_or_default();
    Ok(format!(
        "import Silmaril.Cerberus.Assertion.RefinedC\n\nopen Silmaril.Cerberus.Assertion\nopen Pure RefinedC\n\ndef translatedContract : Contract :=\n  {{ parameters := [{}]\n    args := [{}]\n    returns := {ret}\n    requires := {}\n    ensures := {} }}\n\ndef translatedGoal (before after : Env) (args : List Int) (result : Int) : Prop :=\n  translatedContract.leanGoal before after args result\n\ntheorem translatedGoal_correct (before after : Env) (args : List Int) (result : Int) :\n    translatedGoal before after args result ↔\n      translatedContract.obligation before after args result :=\n  Contract.leanGoal_correct before after translatedContract args result\n",
        names.join(", "),
        args.join(", "),
        conjunction(&pre)?,
        conjunction(&post)?
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn official_tutorial_annotations() {
        for s in [
            include_str!("../fixtures/identity.attributes"),
            include_str!("../fixtures/add1.attributes"),
            include_str!("../fixtures/constant.attributes"),
        ] {
            assert!(translate(s).is_ok());
        }
    }
    #[test]
    fn overflow_requirement_is_retained() {
        let out = translate(include_str!("../fixtures/add1.attributes")).unwrap();
        assert!(out.contains("(.le (.add (.var \"n\") (.literal 1)) (.literal 2147483647))"));
        assert!(out.contains("value := some (.add (.var \"n\") (.literal 1))"));
    }
    #[test]
    fn all_fixed_width_bounds() {
        assert_eq!(bounds("i8", false).unwrap(), "(-128)");
        assert_eq!(bounds("i64", true).unwrap(), "(9223372036854775807)");
        assert_eq!(bounds("u64", true).unwrap(), "(18446744073709551615)");
        assert_eq!(bounds("u32", false).unwrap(), "(0)");
    }
    #[test]
    fn retains_multiple_requirements_and_pure_ensures() {
        let source = r#"[[rc::parameters("n : Z")]] [[rc::args("n @ int<i32>")]] [[rc::requires("{min_int i32 ≤ n}", "{n < max_int i32}")]] [[rc::returns("{n + 1} @ int<i32>")]] [[rc::ensures("{n = n}", "True")]]"#;
        let out = translate(source).unwrap();
        assert!(out.contains("requires := (.and"));
        assert!(out.contains("ensures := (.and (.eq"));
    }
    #[test]
    fn rocq_connectives_and_c_backslash_decoding() {
        let source = r#"[[rc::parameters("x : Z", "y : Z", "m : Z")]]
[[rc::args("x @ int<i32>", "y @ int<i32>")]]
[[rc::requires("{x <= m /\\ y <= m /\\ (m = x \\/ m = y)}")]]
[[rc::returns("m @ int<i32>")]]"#;
        let output = translate(source).unwrap();
        assert!(output.contains("(.and (.and (.le"));
        assert!(
            output
                .contains("(.or (.eq (.var \"m\") (.var \"x\")) (.eq (.var \"m\") (.var \"y\")))")
        );
        let grouped = r#"[[rc::parameters("n : Z")]] [[rc::returns("n @ int<i32>")]] [[rc::requires("{(n = 0 \\/ n = 1) /\\ n >= 0}")]]"#;
        assert!(translate(grouped).unwrap().contains("(.and (.or"));
        for payload in [
            r"{n = 0 || n = 1}",
            r"{n = 0 && n = 1}",
            r"{n = 0 \/}",
            r"{n = 0 /\\}",
            r"{\\forall n, n = n}",
        ] {
            let source = format!(
                r#"[[rc::parameters("n : Z")]] [[rc::returns("n @ int<i32>")]] [[rc::requires("{payload}")]]"#
            );
            assert!(translate(&source).is_err(), "accepted {source}");
        }
    }
    #[test]
    fn unrefined_integer_preserved_as_none() {
        let s = r#"[[rc::args("int<u8>")]] [[rc::returns("int<u8>")]]"#;
        assert_eq!(translate(s).unwrap().matches("value := none").count(), 2);
    }
    #[test]
    fn rejects_ownership_and_unknown_attributes() {
        for s in [
            r#"[[rc::returns("&own<int<i32>>")]]"#,
            r#"[[rc::returns("void")]]"#,
            r#"[[rc::returns("int<i32>")]] [[rc::trust_me("True")]]"#,
            r#"[[rc::parameters("p : loc")]] [[rc::returns("int<i32>")]]"#,
            r#"[[rc::returns("int<size_t>")]]"#,
            r#"[[rc::returns("int<i32>")]] [[rc::ensures("own p : int<i32>")]]"#,
        ] {
            assert!(translate(s).is_err(), "accepted {s}");
        }
    }
    #[test]
    fn rejects_missing_duplicate_and_undeclared_nodes() {
        for s in [
            "",
            r#"[[rc::args("int<i32>")]]"#,
            r#"[[rc::returns("n @ int<i32>")]]"#,
            r#"[[rc::parameters("n : Z", "n : Z")]] [[rc::returns("int<i32>")]]"#,
            r#"[[rc::returns("int<i32>")]] [[rc::returns("int<i32>")]]"#,
            r#"[[rc::args("int<i32>")]] [[rc::args("int<i32>")]] [[rc::returns("int<i32>")]]"#,
        ] {
            assert!(translate(s).is_err(), "accepted {s}");
        }
    }
    #[test]
    fn owned_byte_preserves_location_values_and_pure_clauses() {
        let source = include_str!("../fixtures/owned-byte.attributes");
        let output = translate(source).unwrap();
        assert!(output.contains("locations := [\"p\"]"));
        assert!(output.contains("input := (.var \"n\")"));
        assert!(output.contains("output := (.add (.var \"n\") (.literal 1))"));
        assert!(output.contains("requires := (.and (.lt"));
        assert!(output.contains("Contract.leanGoal_correct"));
        assert_eq!(
            translate(&format!("{source} [[rc::returns(\"void\")]]")).unwrap(),
            output
        );
        let extra = translate(&format!(
            "{source} [[rc::requires(\"{{n >= 0}}\")]] [[rc::ensures(\"{{n = n}}\")]]"
        ))
        .unwrap();
        assert!(extra.contains("(.le (.literal 0) (.var \"n\"))"));
        assert!(extra.contains("ensures := (.and (.eq"));
    }
    #[test]
    fn owned_byte_rejects_lossy_or_ambiguous_contracts() {
        let source = include_str!("../fixtures/owned-byte.attributes");
        for bad in [
            source.replace("int<u8>", "int<i8>"),
            source.replace("int<u8>", "int<u32>"),
            source.replace("n @ int<u8>", "int<u8>"),
            source.replace("n @ int<u8>", "uninit<u8>"),
            source.replace("n @ int<u8>", "&own<n @ int<u8>>"),
            source.replace("{n + 1}", "{p + 1}"),
            source.replace("{n < 255}", "{p < 255}"),
            source.replace("own p :", "own q :"),
            source.replace("p : loc", "p : Z"),
            source.replace("n : Z", "n : loc"),
            source.replace("[[rc::ensures(\"own p : {n + 1} @ int<u8>\")]]", ""),
            format!("{source} [[rc::ensures(\"own p : n @ int<u8>\")]]"),
            format!("{source} [[rc::returns(\"int<u8>\")]]"),
            format!("{source} [[rc::returns(\"void\")]] [[rc::returns(\"void\")]]"),
            format!("{source} [[rc::args(\"n @ int<u8>\")]]"),
            source.replace(
                "p @ &own<n @ int<u8>>",
                "p @ &own<n @ int<u8>>\", \"n @ int<u8>",
            ),
            format!("{source} [[rc::parameters(\"q : loc\")]]"),
            format!("{source} [[rc::unknown(\"True\")]]"),
        ] {
            assert!(translate(&bad).is_err(), "accepted {bad}");
        }
    }
    #[test]
    fn owned_bundle_preserves_position_and_all_pure_clauses() {
        let source = include_str!("../fixtures/owned-swap.attributes");
        let output = translate(source).unwrap();
        assert!(output.contains("RefinedCOwnedBundleFrontend"));
        assert!(output.contains("pointer := \"p\", input := (.var \"n\"), output := (.var \"m\")"));
        assert!(output.contains("pointer := \"q\", input := (.var \"m\"), output := (.var \"n\")"));
        assert!(output.contains(
            "(.and (.le (.literal 0) (.var \"n\")) (.and (.le (.var \"m\") (.literal 255)) .truth))"
        ));
        assert!(
            output
                .contains("ensures := (.and (.eq (.var \"n\") (.var \"n\")) (.and .truth .truth))")
        );
        // Outputs can be declared in any order; pointer arguments stay positional.
        let reordered = source
            .replace("own p : m", "own TEMP : m")
            .replace("own q : n", "own p : m")
            .replace("own TEMP : m", "own q : n");
        assert_eq!(translate(&reordered).unwrap(), output);
        let reversed = source
            .replace("p @ &own<n @ int<u8>>", "TEMP")
            .replace("q @ &own<m @ int<u8>>", "p @ &own<n @ int<u8>>")
            .replace("TEMP", "q @ &own<m @ int<u8>>");
        let reversed = translate(&reversed).unwrap();
        assert!(
            reversed.find("pointer := \"q\"").unwrap() < reversed.find("pointer := \"p\"").unwrap()
        );
        let three = source
            .replace("\"q : loc\"", "\"q : loc\", \"r : loc\"")
            .replace(
                "\"q @ &own<m @ int<u8>>\"",
                "\"q @ &own<m @ int<u8>>\", \"r @ &own<n @ int<u8>>\"",
            )
            .replace(
                "\"own q : n @ int<u8>\"",
                "\"own q : n @ int<u8>\", \"own r : n @ int<u8>\"",
            );
        assert!(translate(&three).unwrap().contains("pointer := \"r\""));
    }
    #[test]
    fn owned_bundle_rejects_aliasing_names_loss_and_mixed_modes() {
        let source = include_str!("../fixtures/owned-swap.attributes");
        for bad in [
            source.replace("q @ &own<m", "p @ &own<m"),
            source.replace("own q : n", "own p : n"),
            source.replace("own q : n", "own r : n"),
            source.replace("\"own q : n @ int<u8>\", ", ""),
            source.replace("q @ &own<m @ int<u8>>", "m @ int<u8>"),
            source.replace("q @ &own<m @ int<u8>>", "q @ &own<int<u8>>"),
            source.replace("m @ int<u8>", "m @ int<u16>"),
            source.replace("q : loc", "q : Z"),
            source.replace("q : loc", "p : loc"),
            format!("{source} [[rc::args(\"p @ &own<n @ int<u8>>\", \"q @ &own<m @ int<u8>>\")]]"),
            format!("{source} [[rc::ensures(\"own q : m @ int<u8>\")]]"),
        ] {
            assert!(translate(&bad).is_err(), "accepted {bad}");
        }
    }
    #[test]
    fn no_c_file_extraction_or_escaped_payloads() {
        for s in [
            r#"[[rc::returns("int<i32>")]] int f() {return 1;}"#,
            r#"/* comment */ [[rc::returns("int<i32>")]]"#,
            r#"[[rc::returns("int<i32>\n")]]"#,
            r#"[[rc::returns("int<i32>" "int<i32>")]]"#,
            r#"[[rc::returns("int<i32>")]], ignored"#,
        ] {
            assert!(translate(s).is_err(), "accepted {s}");
        }
    }
    #[test]
    fn rejects_arbitrary_rocq_and_lossy_arithmetic() {
        for payload in [
            "{f n}",
            "{n / 2}",
            "{n `mod` 2}",
            "{0x10}",
            "{010}",
            "{if True then 1 else 0}",
        ] {
            let source =
                format!(r#"[[rc::parameters("n : Z")]] [[rc::returns("{payload} @ int<i32>")]]"#);
            assert!(translate(&source).is_err(), "accepted {payload}");
        }
        assert!(normalize("n == n").is_err());
        for p in ["{n = n && n = n}", "{!True}", "n = n"] {
            let source = format!(
                r#"[[rc::parameters("n : Z")]] [[rc::requires("{p}")]] [[rc::returns("int<i32>")]]"#
            );
            assert!(translate(&source).is_err(), "accepted {p}");
        }
        assert!(translate(r#"[[rc::returns("1 @ int<i32>")]]"#).is_err());
    }
    #[test]
    fn diagnostics_name_attribute_and_position() {
        let err = translate(r#"[[rc::returns("int<i32>")]] [[rc::ensures("[P]")]]"#).unwrap_err();
        assert!(err.contains("rc::ensures at byte 28"), "{err}");
    }
    #[test]
    fn owned_u64_preserves_mixed_positions_returns_and_pure_clauses() {
        let source = include_str!("../fixtures/owned-u64-write.attributes");
        let output = translate(source).unwrap();
        assert_eq!(output, include_str!("../fixtures/owned-u64-write.lean"));
        assert!(output.contains(r#"args := [.pointer "p", .scalar"#));
        assert!(output.contains("returns := some { kind := .u64"));
        assert!(output.contains(r#"(.le (.literal 0) (.var "n"))"#));
        let reversed = source.replace(
            "p @ &own<n @ int<u64>>\", \"x @ int<u64>",
            "x @ int<u64>\", \"p @ &own<n @ int<u64>>",
        );
        assert!(translate(&reversed).unwrap().contains("args := [.scalar"));
        let void = source.replace(
            "x @ int<u64>\")]]\n[[rc::requires",
            "void\")]]\n[[rc::requires",
        );
        assert!(translate(&void).unwrap().contains("returns := none"));
        let extra = source.replace(
            "p @ &own<n @ int<u64>>\", \"x @ int<u64>",
            "int<i32>\", \"p @ &own<n @ int<u64>>\", \"x @ int<u64>",
        );
        assert!(
            translate(&extra)
                .unwrap()
                .contains("args := [.scalar { kind := .i32")
        );
    }

    #[test]
    fn owned_u64_rejects_loss_aliases_width_changes_and_unsupported_cells() {
        let source = include_str!("../fixtures/owned-u64-write.attributes");
        for invalid in [
            source.replace("own p : x @ int<u64>", "{x = x}"),
            source.replace("own p :", "own q :"),
            source.replace("own p : x @ int<u64>", "own p : x @ int<u8>"),
            source.replace("n @ int<u64>", "n @ int<i64>"),
            source.replace("n @ int<u64>", "n @ int<u16>"),
            source.replace("n @ int<u64>", "&own<n @ int<u64>>"),
            source.replace("n @ int<u64>", "int<u64>"),
            source.replace("\"p : loc\"", "\"p : loc\", \"q : loc\""),
            source.replace("\"n : Z\"", "\"n : Z\", \"n : Z\""),
            source.replace(
                "\"x @ int<u64>\")]]",
                "\"x @ int<u64>\", \"x  @ int<u64>\")]]",
            ),
            source.replace(
                "own p : x @ int<u64>",
                "own p : x @ int<u64>\", \"own p : x @ int<u64>",
            ),
            source.replace(
                "x @ int<u64>\")]]\n[[rc::requires",
                "int<void>\")]]\n[[rc::requires",
            ),
            source.replace("{0 <= n}", "{0 <= p}"),
        ] {
            assert!(translate(&invalid).is_err(), "accepted {invalid}");
        }
    }
    #[test]
    fn owned_u64_argument_rejection_is_independent_of_return_parsing() {
        let source = include_str!("../fixtures/owned-u64-write.attributes");
        for args in [
            r#"[[rc::args("p @ &own<n @ int<u64>>", "x @ int<u64>", "x  @ int<u64>")]]"#,
            r#"[[rc::args("p @ &own<n @ int<u64>>", "p @ &own<n @ int<u8>>")]]"#,
            r#"[[rc::args("x @ int<u64>")]]"#,
            r#"[[rc::args("p @ &own<n @ int<u64>>", "p @ int<u64>")]]"#,
        ] {
            let invalid = source.replace(
                r#"[[rc::args("p @ &own<n @ int<u64>>", "x @ int<u64>")]]"#,
                args,
            );
            let error = translate(&invalid).unwrap_err();
            assert!(
                error.contains("rc::args") || error.contains("missing owned"),
                "{error}"
            );
        }
        let omitted_void = source.replace(r#"[[rc::returns("x @ int<u64>")]]"#, "");
        assert!(
            translate(&omitted_void)
                .unwrap()
                .contains("returns := none")
        );
        assert_eq!(
            translate(include_str!("../fixtures/owned-u64-void.attributes")).unwrap(),
            include_str!("../fixtures/owned-u64-void.lean")
        );
    }
    #[test]
    fn byte_ghost_name_containing_u64_does_not_select_wider_ownership() {
        let source = include_str!("../fixtures/owned-byte.attributes")
            .replace("n : Z", "u64_count : Z")
            .replace("n @", "u64_count @")
            .replace("n +", "u64_count +")
            .replace("n <", "u64_count <")
            .replace("n =", "u64_count =");
        let output = translate(&source).unwrap();
        assert!(output.contains("import Silmaril.Compile.C.Sem.RefinedCOwnedFrontend"));
        assert!(!output.contains("RefinedCOwnedUint64Frontend"));
    }
}
