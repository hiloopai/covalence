//! Bounded, untrusted planning of positive Nat polynomials through checked laws.
//!
//! Normal forms are right-associated sums of right-associated products. Factors
//! place numeric coefficients before variables in declaration identity order;
//! summands use decreasing degree then variable identities. Duplicate monomials
//! remain separate. Only the kernel creates
//! receipts, and failed execution restores the entire visible proof history.
//!
//! Literal powers up to eight unfold through checked numeral reductions. Ground
//! coefficient arithmetic is checked the same way. Planning permits at most 16
//! summands, degree eight, 128 input nodes, depth 96 and 4096 work units. A tactic
//! adds at most 192 checked steps, with a visible history cap of 224 steps. The
//! algebra driver balances composed equalities to keep fresh replay shallow.

use serde_json::{Value, json};

use crate::{Algebra, Nat, Result, at_path, invalid, key, literal_value};

pub const MAX_STEPS: usize = 192;
const MAX_TOTAL_STEPS: usize = 224; // Bound visible history and composition work.
const MAX_SUMMANDS: usize = 16;
const MAX_FACTORS: usize = 8;
const MAX_NODES: usize = 128;
const MAX_DEPTH: usize = 96; // Room for wrappers in DRISL's depth limit of 126.
const MAX_WORK: usize = 4096;

fn check_depth(value: &Value) -> Result<()> {
    let mut pending = vec![(value, 0)];
    while let Some((current, depth)) = pending.pop() {
        if depth > MAX_DEPTH {
            return Err(invalid("polynomial term is too deeply nested"));
        }
        match current {
            Value::Object(fields) => {
                pending.extend(fields.values().map(|child| (child, depth + 1)));
            }
            Value::Array(children) => {
                pending.extend(children.iter().map(|child| (child, depth + 1)));
            }
            _ => {}
        }
    }
    Ok(())
}

fn substitute(value: &Value, parameters: &[String], arguments: &[Value]) -> Result<Value> {
    if value["$type"] == "vc.cov.tm#var" {
        let index = value["name"]
            .as_str()
            .and_then(|name| parameters.iter().position(|parameter| parameter == name))
            .ok_or_else(|| invalid("law has an unknown named parameter"))?;
        return Ok(arguments[index].clone());
    }
    match value {
        Value::Object(fields) => Ok(Value::Object(
            fields
                .iter()
                .map(|(name, child)| Ok((name.clone(), substitute(child, parameters, arguments)?)))
                .collect::<Result<_>>()?,
        )),
        Value::Array(children) => Ok(Value::Array(
            children
                .iter()
                .map(|child| substitute(child, parameters, arguments))
                .collect::<Result<_>>()?,
        )),
        _ => Ok(value.clone()),
    }
}

fn replace(term: &mut Value, path: &[usize], replacement: Value) {
    if let Some((direction, rest)) = path.split_first() {
        let child = if *direction == 0 {
            &mut term["fn"]["arg"]
        } else {
            &mut term["arg"]
        };
        replace(child, rest, replacement);
    } else {
        *term = replacement;
    }
}

fn literal(value: &Value) -> Option<Nat> {
    literal_value(value)
}

enum Action {
    Law {
        name: String,
        direction: &'static str,
    },
    Reduce,
}

struct Planned {
    path: Vec<usize>,
    action: Action,
    term: Value,
}

struct Planner<'a> {
    app: &'a Algebra,
    term: Value,
    max_steps: usize,
    steps: Vec<Planned>,
    work: usize,
    zero: String,
    one: String,
}

impl<'a> Planner<'a> {
    fn new(app: &'a Algebra, term: Value, max_steps: usize) -> Self {
        Self {
            app,
            term,
            max_steps,
            steps: Vec::new(),
            work: 0,
            zero: key(&app.terms.zero),
            one: key(&app.terms.one),
        }
    }

    fn tick(&mut self) -> Result<()> {
        self.work += 1;
        if self.work > MAX_WORK {
            return Err(invalid("polynomial normalization work limit exceeded"));
        }
        Ok(())
    }

    fn selected(&mut self, path: &[usize]) -> Result<Value> {
        self.tick()?;
        Ok(at_path(&self.app.terms, &self.term, path)?.0.clone())
    }

    fn parts(&self, term: &Value) -> Option<(String, Value, Value)> {
        self.app
            .terms
            .binary(term)
            .map(|(operator, left, right)| (operator.into(), left.clone(), right.clone()))
    }

    // Conservative expansion counts, never a mathematical evaluation.
    fn estimate(&mut self, term: &Value) -> Result<(usize, usize, usize)> {
        self.tick()?;
        let Some((operator, left, right)) = self.parts(term) else {
            if let Some(number) = literal(term) {
                return Ok((usize::from(!number.is_zero()), 0, 1));
            }
            if term["$type"] != "vc.cov.tm#const"
                || key(&term["ty"]) != key(&json!({"$type": "vc.cov.ty#nat"}))
            {
                return Err(invalid(
                    "polynomials contain only Nat constants, + and multiplication",
                ));
            }
            let identity = key(term);
            return Ok(if identity == self.zero {
                (0, 0, 1)
            } else {
                (1, usize::from(identity != self.one), 1)
            });
        };
        let (ls, lf, ln) = self.estimate(&left)?;
        let (rs, rf, rn) = self.estimate(&right)?;
        let (summands, factors) = match operator.as_str() {
            "add" => (ls + rs, lf.max(rf)),
            "mul" => (ls * rs, lf + rf),
            "pow" => {
                let exponent = literal(&right)
                    .and_then(|number| u32::try_from(&number).ok())
                    .filter(|number| *number <= MAX_FACTORS as u32)
                    .ok_or_else(|| {
                        invalid("polynomial powers need a literal exponent between 0 and 8")
                    })?;
                (
                    ls.checked_pow(exponent)
                        .ok_or_else(|| invalid("polynomial expansion limit exceeded"))?,
                    lf * exponent as usize,
                )
            }
            _ => return Err(invalid("unsupported polynomial operator")),
        };
        let nodes = ln + rn + 1;
        if summands > MAX_SUMMANDS || factors > MAX_FACTORS || nodes > MAX_NODES {
            return Err(invalid("polynomial expansion limit exceeded"));
        }
        Ok((summands, factors, nodes))
    }

    fn rewrite(&mut self, path: &[usize], law: &str, direction: &'static str) -> Result<()> {
        self.tick()?;
        if self.steps.len() >= self.max_steps {
            return Err(invalid("polynomial normalization rewrite limit exceeded"));
        }
        let index = self
            .app
            .law_names
            .iter()
            .position(|name| name == law)
            .ok_or_else(|| invalid("unknown equation law"))?;
        let equation = self.app.law_equations[index].clone();
        let forward = direction == "forward";
        let arguments = crate::match_pattern(
            &equation["args"][usize::from(!forward)],
            &self.selected(path)?,
            &self.app.law_parameters[index],
        )?;
        let replacement = substitute(
            &equation["args"][usize::from(forward)],
            &self.app.law_parameters[index],
            &arguments,
        )?;
        replace(&mut self.term, path, replacement);
        check_depth(&self.term)?;
        self.steps.push(Planned {
            path: path.to_vec(),
            action: Action::Law {
                name: law.into(),
                direction,
            },
            term: self.term.clone(),
        });
        Ok(())
    }

    // Compute only a proposed result; reduce_at checks it independently in the kernel.
    fn reduce(&mut self, path: &[usize]) -> Result<()> {
        self.tick()?;
        if self.steps.len() >= self.max_steps {
            return Err(invalid("polynomial normalization rewrite limit exceeded"));
        }
        let selected = self.selected(path)?;
        let (operator, left, right) = self
            .parts(&selected)
            .ok_or_else(|| invalid("selected term is not a numeral reduction"))?;
        let replacement = if let (Some(left), Some(right)) = (literal(&left), literal(&right)) {
            let result = match operator.as_str() {
                "add" => &left + &right,
                "mul" => &left * &right,
                "pow" => {
                    let exponent = u32::try_from(&right).map_err(|_| {
                        invalid("proposed numeral exponent exceeds the tactic limit")
                    })?;
                    if left.bits().saturating_mul(u64::from(exponent)) > 1_048_576 {
                        return Err(invalid("proposed numeral result exceeds the tactic limit"));
                    }
                    left.pow(exponent)
                }
                _ => return Err(invalid("unsupported numeral operator")),
            };
            covalence_math_nat::literal(&result)
        } else if operator == "pow" {
            let exponent = literal(&right)
                .ok_or_else(|| invalid("polynomial powers need a literal exponent"))?;
            if exponent.is_zero() {
                crate::numeral(1)
            } else if exponent == Nat::from(1u8) {
                left
            } else {
                self.app.terms.mul(
                    &left,
                    &self.app.terms.pow(
                        &left,
                        &covalence_math_nat::literal(
                            &exponent
                                .checked_sub(&Nat::from(1u8))
                                .expect("positive exponent"),
                        ),
                    ),
                )
            }
        } else {
            return Err(invalid("selected term is not a ground numeral reduction"));
        };
        replace(&mut self.term, path, replacement);
        check_depth(&self.term)?;
        self.steps.push(Planned {
            path: path.to_vec(),
            action: Action::Reduce,
            term: self.term.clone(),
        });
        Ok(())
    }

    fn fold_numerals(&mut self, path: &[usize]) -> Result<()> {
        let term = self.selected(path)?;
        if self.parts(&term).is_none() {
            return Ok(());
        }
        let mut child = path.to_vec();
        child.push(0);
        self.fold_numerals(&child)?;
        *child.last_mut().unwrap() = 1;
        self.fold_numerals(&child)?;
        let term = self.selected(path)?;
        let (operator, left, right) = self
            .parts(&term)
            .expect("numeric folding preserves the parent");
        if literal(&left).is_some() && literal(&right).is_some() {
            self.reduce(path)?;
        } else if operator == "mul"
            && literal(&left).is_some()
            && self
                .parts(&right)
                .is_some_and(|parts| parts.0 == "mul" && literal(&parts.1).is_some())
        {
            self.rewrite(path, "mul_assoc", "backward")?;
            let mut coefficient = path.to_vec();
            coefficient.push(0);
            self.reduce(&coefficient)?;
            self.fold_numerals(path)?;
        }
        Ok(())
    }

    fn associate(&mut self, path: &[usize], operator: &str) -> Result<()> {
        let term = self.selected(path)?;
        let Some((kind, mut left, _)) = self.parts(&term) else {
            return Ok(());
        };
        if kind != operator {
            return Ok(());
        }
        while self.parts(&left).is_some_and(|parts| parts.0 == operator) {
            self.rewrite(path, &format!("{operator}_assoc"), "forward")?;
            let term = self.selected(path)?;
            left = self
                .parts(&term)
                .expect("association preserves an operator")
                .1;
        }
        let mut right_path = path.to_vec();
        right_path.push(1);
        self.associate(&right_path, operator)
    }

    fn flatten(&mut self, term: &Value, operator: &str) -> Result<Vec<Value>> {
        self.tick()?;
        if let Some((kind, left, right)) = self.parts(term)
            && kind == operator
        {
            let mut values = self.flatten(&left, operator)?;
            values.extend(self.flatten(&right, operator)?);
            return Ok(values);
        }
        Ok(vec![term.clone()])
    }

    fn monomial_key(&mut self, term: &Value) -> Result<(std::cmp::Reverse<usize>, Vec<String>)> {
        let factors = if key(term) == self.one {
            Vec::new()
        } else {
            self.flatten(term, "mul")?
        };
        let mut ordering: Vec<_> = factors
            .iter()
            .filter(|factor| literal(factor).is_none())
            .map(key)
            .collect();
        let degree = ordering.len();
        ordering.extend(
            factors
                .iter()
                .filter(|factor| literal(factor).is_some())
                .map(key),
        );
        Ok((std::cmp::Reverse(degree), ordering))
    }

    fn sort(&mut self, path: &[usize], operator: &str) -> Result<()> {
        let term = self.selected(path)?;
        let values = self.flatten(&term, operator)?;
        let mut ordering = values
            .iter()
            .map(|value| {
                if operator == "mul" {
                    Ok((
                        std::cmp::Reverse(0),
                        vec![format!(
                            "{}:{}",
                            usize::from(literal(value).is_none()),
                            key(value)
                        )],
                    ))
                } else {
                    self.monomial_key(value)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        for end in (1..values.len()).rev() {
            let mut changed = false;
            for index in 0..end {
                self.tick()?;
                if ordering[index] <= ordering[index + 1] {
                    continue;
                }
                let mut here = path.to_vec();
                here.extend(std::iter::repeat_n(1, index));
                let term = self.selected(&here)?;
                let (_, _, right) = self
                    .parts(&term)
                    .expect("adjacent factors form an operator");
                if self.parts(&right).is_some_and(|parts| parts.0 == operator) {
                    self.rewrite(&here, &format!("{operator}_assoc"), "backward")?;
                    let mut left_path = here.clone();
                    left_path.push(0);
                    self.rewrite(&left_path, &format!("{operator}_comm"), "forward")?;
                    self.rewrite(&here, &format!("{operator}_assoc"), "forward")?;
                } else {
                    self.rewrite(&here, &format!("{operator}_comm"), "forward")?;
                }
                ordering.swap(index, index + 1);
                changed = true;
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }

    fn normalize(&mut self, path: &[usize]) -> Result<()> {
        let term = self.selected(path)?;
        let Some((operator, _, _)) = self.parts(&term) else {
            return Ok(());
        };
        let mut child_path = path.to_vec();
        child_path.push(0);
        self.normalize(&child_path)?;
        *child_path.last_mut().unwrap() = 1;
        self.normalize(&child_path)?;
        let term = self.selected(path)?;
        let (_, left, right) = self
            .parts(&term)
            .expect("child normalization preserves its parent");
        let (lhs, rhs) = (key(&left), key(&right));
        if operator == "pow" || (literal(&left).is_some() && literal(&right).is_some()) {
            self.reduce(path)?;
            return self.normalize(path);
        }
        if operator == "add" {
            if lhs == self.zero || rhs == self.zero {
                self.rewrite(
                    path,
                    if lhs == self.zero {
                        "zero_add"
                    } else {
                        "add_zero"
                    },
                    "forward",
                )?;
                return Ok(());
            }
        } else {
            if lhs == self.zero || rhs == self.zero {
                self.rewrite(
                    path,
                    if lhs == self.zero {
                        "zero_mul"
                    } else {
                        "mul_zero"
                    },
                    "forward",
                )?;
                return Ok(());
            }
            if lhs == self.one || rhs == self.one {
                self.rewrite(
                    path,
                    if lhs == self.one {
                        "one_mul"
                    } else {
                        "mul_one"
                    },
                    "forward",
                )?;
                return Ok(());
            }
            // Move an entire product before flattening it, so a coefficient
            // crosses a monomial with one checked commutation rather than one
            // swap per factor.
            if literal(&right).is_some() {
                self.rewrite(path, "mul_comm", "forward")?;
                return self.normalize(path);
            }
            let distribution = if self.parts(&left).is_some_and(|parts| parts.0 == "add") {
                Some("distrib_right")
            } else if self.parts(&right).is_some_and(|parts| parts.0 == "add") {
                Some("distrib_left")
            } else {
                None
            };
            if let Some(law) = distribution {
                self.rewrite(path, law, "forward")?;
                return self.normalize(path);
            }
        }
        self.associate(path, &operator)?;
        self.sort(path, &operator)?;
        self.fold_numerals(path)
    }
}

/// Normalize a selected subterm through primitive checked law rewrites.
pub fn simplify(app: &mut Algebra, proof: Option<&str>, path: &[usize]) -> Result<Value> {
    simplify_with_limit(app, proof, path, MAX_STEPS)
}

pub fn simplify_with_limit(
    app: &mut Algebra,
    proof: Option<&str>,
    path: &[usize],
    max_steps: usize,
) -> Result<Value> {
    if max_steps > MAX_STEPS {
        return Err(invalid("rewrite limit must be between 0 and 192"));
    }
    let proof = proof.unwrap_or(&app.current).to_owned();
    let state = app
        .states
        .get(&proof)
        .ok_or_else(|| invalid("unknown proof state"))?;
    check_depth(&state.term)?;
    let expected = state.receipt["judgment"].clone();
    let plan = {
        let selected = at_path(&app.terms, &state.term, path)?.0.clone();
        let available = MAX_TOTAL_STEPS.saturating_sub(state.steps.len());
        let mut planner = Planner::new(app, state.term.clone(), max_steps.min(available));
        planner.estimate(&selected)?;
        planner.normalize(path)?;
        planner.steps
    };

    let original_states = app.states.clone();
    let original_current = app.current.clone();
    app.current = proof;
    let checked = (|| {
        for step in &plan {
            let proof = app.current.clone();
            let snapshot = match &step.action {
                Action::Law { name, direction } => {
                    app.rewrite_law(&proof, &step.path, name, direction)?
                }
                Action::Reduce => app.reduce_at(&proof, &step.path)?,
            };
            let judgment = &snapshot["receipt"]["judgment"];
            if judgment["lhs"] != expected["lhs"]
                || judgment["rhs"]["args"][0] != expected["rhs"]["args"][0]
                || key(app.term(None)?) != key(&step.term)
            {
                return Err(invalid(
                    "checked rewrite disagrees with the normalization plan",
                ));
            }
        }
        let mut snapshot = app.snapshot(None)?;
        snapshot["tactic"] = json!({"name":"positive-polynomial", "path":path, "steps":plan.len()});
        Ok(snapshot)
    })();
    if checked.is_err() {
        app.states = original_states;
        app.current = original_current;
    }
    checked
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{State, numeral};

    fn seed(app: &mut Algebra, term: Value, goal: Value) {
        let checked = app
            .session
            .infer(&json!({
                "$type":"vc.cov.proof#eqRefl", "term":term, "lhs":app.context
            }))
            .unwrap();
        app.start = term.clone();
        app.goal = goal;
        app.initial = checked["proof"].as_str().unwrap().into();
        app.current = app.initial.clone();
        app.states = BTreeMap::from([(
            app.initial.clone(),
            State {
                term,
                receipt: checked,
                history: Vec::new(),
                steps: Vec::new(),
            },
        )]);
    }

    fn assert_history(app: &mut Algebra, result: &Value) {
        for entry in result["history"].as_array().unwrap() {
            assert_eq!(entry["receipt"]["judgment"]["lhs"], app.context);
            assert_eq!(entry["receipt"]["judgment"]["rhs"]["args"][0], app.start);
            assert_eq!(
                app.session
                    .replay(entry["receipt"]["proof"].as_str().unwrap())
                    .unwrap(),
                entry["receipt"]
            );
        }
        assert_eq!(app.replay_fresh(None).unwrap(), result["receipt"]);
    }

    #[test]
    fn square_replays_every_checked_step_and_exports_an_executable_component() {
        let mut app = Algebra::new("polynomial").unwrap();
        let original = app.snapshot(None).unwrap();
        let result = simplify(&mut app, None, &[]).unwrap();
        assert_eq!(result["tactic"]["steps"], 5);
        assert_eq!(result["history"].as_array().unwrap().len(), 6);
        assert_eq!(result["goal_reached"], true);
        assert_history(&mut app, &result);
        assert_eq!(
            app.snapshot(Some(&app.initial)).unwrap()["receipt"],
            original["receipt"]
        );
        let exported = app.export(None).unwrap();
        assert_eq!(exported["receipt"], result["receipt"]);
        assert_eq!(
            app.run_component(exported["component_cid"].as_str().unwrap())
                .unwrap()["receipt"],
            result["receipt"]
        );
        let again = simplify(&mut app, None, &[]).unwrap();
        assert_eq!(again["receipt"], result["receipt"]);
        assert_eq!(again["tactic"]["steps"], 0);
    }

    #[test]
    fn generic_factor_and_summand_order_uses_identity_and_keeps_duplicates() {
        let mut app = Algebra::new("basic").unwrap();
        let mut variables = ["p", "q", "r"].map(|name| app.symbol(name, Some("same")).unwrap());
        variables.sort_by_key(key);
        let [a, b, c] = variables;
        let product = app.mul(&app.mul(&c, &b), &a);
        let term = app.add(
            &app.add(&app.one, &product),
            &app.add(&b, &app.add(&a, &app.zero)),
        );
        let expected = app.add(
            &app.mul(&a, &app.mul(&b, &c)),
            &app.add(&a, &app.add(&b, &app.one)),
        );
        seed(&mut app, term, expected.clone());
        let result = simplify(&mut app, None, &[]).unwrap();
        assert_eq!(key(app.term(None).unwrap()), key(&expected));
        assert!(
            result["trace"]
                .as_array()
                .unwrap()
                .iter()
                .any(|step| step["law"] == "mul_comm")
        );
        assert!(
            result["trace"]
                .as_array()
                .unwrap()
                .iter()
                .any(|step| step["law"] == "add_comm")
        );
        assert_history(&mut app, &result);

        let duplicate = app.add(&b, &app.add(&a, &b));
        let expected = app.add(&a, &app.add(&b, &b));
        seed(&mut app, duplicate, expected.clone());
        let result = simplify(&mut app, None, &[]).unwrap();
        assert_eq!(key(app.term(None).unwrap()), key(&expected));
        assert_history(&mut app, &result);
    }

    #[test]
    fn powers_and_coefficients_reduce_only_through_kernel_checked_steps() {
        let mut app = Algebra::new("basic").unwrap();
        let x = app.symbol("coefficient-x", None).unwrap();
        let term = app.add(
            &app.mul(
                &app.mul(&numeral(3), &x),
                &app.mul(&numeral(2), &app.pow(&x, &numeral(2))),
            ),
            &app.add(&numeral(1), &numeral(2)),
        );
        let expected = app.add(
            &app.mul(&numeral(6), &app.mul(&x, &app.mul(&x, &x))),
            &numeral(3),
        );
        seed(&mut app, term, expected.clone());
        let result = simplify(&mut app, None, &[]).unwrap();
        assert_eq!(key(app.term(None).unwrap()), key(&expected));
        assert!(
            result["trace"]
                .as_array()
                .unwrap()
                .iter()
                .any(|step| step["kind"] == "reduce")
        );
        assert!(
            app.session
                .trace
                .iter()
                .any(|step| step["step"]["$type"] == "vc.cov.proof#natReduce")
        );
        assert_history(&mut app, &result);
    }

    #[test]
    fn a_selected_subterm_preserves_the_outer_term_and_complete_seed_judgment() {
        let mut app = Algebra::new("basic").unwrap();
        let mut variables = [
            app.symbol("selected-a", None).unwrap(),
            app.symbol("selected-b", None).unwrap(),
        ];
        variables.sort_by_key(key);
        let [a, b] = variables;
        let outside = app.symbol("outside", None).unwrap();
        let selected = app.add(
            &app.mul(&app.zero, &b),
            &app.mul(&app.one, &app.mul(&b, &a)),
        );
        let term = app.add(&outside, &selected);
        let expected = app.add(&outside, &app.mul(&a, &b));
        seed(&mut app, term, expected.clone());
        let result = simplify(&mut app, None, &[1]).unwrap();
        assert_eq!(key(app.term(None).unwrap()), key(&expected));
        assert_eq!(result["tactic"]["path"], json!([1]));
        assert!(
            result["trace"]
                .as_array()
                .unwrap()
                .iter()
                .all(|step| step["path"][0] == 1)
        );
        assert_history(&mut app, &result);
    }

    #[test]
    fn bounds_and_an_incorrect_untrusted_plan_do_not_publish_partial_history() {
        let mut app = Algebra::new("polynomial").unwrap();
        let before = app.snapshot(None).unwrap();
        let trace_length = app.session.trace.len();
        assert!(simplify_with_limit(&mut app, None, &[], 1).is_err());
        assert!(simplify(&mut app, None, &[2]).is_err());
        assert!(simplify_with_limit(&mut app, None, &[], MAX_STEPS + 1).is_err());
        assert_eq!(app.session.trace.len(), trace_length);
        assert_eq!(app.snapshot(None).unwrap()["receipt"], before["receipt"]);

        // The law's checked quantified certificate remains unchanged. Only the
        // userspace planning recipe is wrong, after the first valid rewrite.
        let index = app
            .law_names
            .iter()
            .position(|name| name == "distrib_left")
            .unwrap();
        app.law_equations[index]["args"][1] = numeral(0);
        assert!(simplify(&mut app, None, &[]).is_err());
        assert!(app.session.trace.len() > trace_length);
        let after = app.snapshot(None).unwrap();
        assert_eq!(after["receipt"], before["receipt"]);
        assert_eq!(after["history"], before["history"]);
        assert_eq!(after["trace"], before["trace"]);
        assert_eq!(app.replay_fresh(None).unwrap(), before["receipt"]);

        let mut app = Algebra::new("basic").unwrap();
        let x = app.symbol("bounded-x", None).unwrap();
        let term = app.pow(&app.add(&x, &app.one), &numeral(5));
        seed(&mut app, term.clone(), term);
        let trace_length = app.session.trace.len();
        assert!(simplify(&mut app, None, &[]).is_err());
        assert_eq!(app.session.trace.len(), trace_length);
    }

    #[test]
    fn the_larger_fixture_expands_to_twelve_replayable_monomials_and_exports() {
        let mut app = Algebra::new("polynomial-large").unwrap();
        let result = simplify(&mut app, None, &[]).unwrap();
        let mut planner = Planner::new(&app, app.term(None).unwrap().clone(), 0);
        let monomials = planner.flatten(app.term(None).unwrap(), "add").unwrap();
        assert_eq!(monomials.len(), 12);
        assert!(result["tactic"]["steps"].as_u64().unwrap() <= MAX_STEPS as u64);
        assert_history(&mut app, &result);
        let exported = app.export(None).unwrap();
        assert_eq!(exported["receipt"], result["receipt"]);
        assert_eq!(
            app.run_component(exported["component_cid"].as_str().unwrap())
                .unwrap()["receipt"],
            result["receipt"]
        );
        let again = simplify(&mut app, None, &[]).unwrap();
        assert_eq!(again["tactic"]["steps"], 0);
    }
}
