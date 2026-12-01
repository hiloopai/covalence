//! Explicit checked universal proofs; no law is granted by name.

use crate::{
    add, cat, cons, flatten, foldl, foldr, lambda, len, list, list_type, map, operator, singleton,
    singleton_body, succ, zero,
};
use covalence_math_hol::{
    NamedProof, all, equal, forall, function_type, nat_type, type_variable, variable,
};
use covalence_math_nat::application;
use serde_json::{Value, json};

fn link(cid: &str) -> Value {
    json!({"$link":cid})
}
fn equation(left: &Value, right: &Value) -> Value {
    equal(&[left.clone(), right.clone()])
}
fn quantified(vars: &[Value], body: Value) -> Value {
    vars.iter().rev().fold(body, |body, var| forall(var, &body))
}

fn syntax_type(term: &Value) -> Value {
    match term["$type"].as_str().expect("fixed typed proof syntax") {
        "vc.cov.tm#var" | "vc.cov.tm#app" | "vc.cov.tm#const" => term["ty"].clone(),
        "vc.cov.tm#natLit" | "vc.cov.tm#succ" => nat_type(),
        "vc.cov.tm#list" => list_type(&term["element"]),
        "vc.cov.tm#cons" => syntax_type(&term["tail"]),
        "vc.cov.tm#all" | "vc.cov.tm#eq" | "vc.cov.tm#forall" => covalence_math_hol::bool_type(),
        _ => unreachable!("all fixed proof endpoints are typed explicitly"),
    }
}

struct Symbols {
    a: Value,
    b: Value,
    n: Value,
    m: Value,
    k: Value,
    xs: Value,
    ys: Value,
    zs: Value,
    xss: Value,
    yss: Value,
    xsss: Value,
    fr: Value,
    fl: Value,
    z: Value,
}

impl Symbols {
    fn new() -> Self {
        let a = type_variable("A");
        let b = type_variable("B");
        Self {
            n: variable("n", &nat_type()),
            m: variable("m", &nat_type()),
            k: variable("k", &nat_type()),
            xs: variable("xs", &list_type(&a)),
            ys: variable("ys", &list_type(&a)),
            zs: variable("zs", &list_type(&a)),
            xss: variable("xss", &list_type(&list_type(&a))),
            yss: variable("yss", &list_type(&list_type(&a))),
            xsss: variable("xsss", &list_type(&list_type(&list_type(&a)))),
            fr: variable("f", &function_type(&a, &function_type(&b, &b))),
            fl: variable("f", &function_type(&b, &function_type(&a, &b))),
            z: variable("z", &b),
            a,
            b,
        }
    }

    fn statements(&self) -> Vec<(String, Value)> {
        let Self {
            a,
            b,
            n,
            m,
            k,
            xs,
            ys,
            zs,
            xss,
            yss,
            xsss,
            fr,
            fl,
            z,
        } = self;
        let nil = list(a, &[]);
        let singleton_fn = singleton_body(a);
        let flatten_fn = operator("flatten", a, None);
        let mut out = vec![];
        let mut push = |name: &str, vars: &[Value], left: Value, right: Value| {
            out.push((name.to_owned(), quantified(vars, equation(&left, &right))));
        };
        push(
            "nat_add_zero_right",
            std::slice::from_ref(n),
            add(n, &zero()),
            n.clone(),
        );
        push(
            "nat_add_succ_right",
            &[n.clone(), m.clone()],
            add(n, &succ(m)),
            succ(&add(n, m)),
        );
        push(
            "nat_add_zero_left",
            std::slice::from_ref(n),
            add(&zero(), n),
            n.clone(),
        );
        push(
            "nat_add_succ_left",
            &[n.clone(), m.clone()],
            add(&succ(n), m),
            succ(&add(n, m)),
        );
        push(
            "nat_add_assoc",
            &[n.clone(), m.clone(), k.clone()],
            add(&add(n, m), k),
            add(n, &add(m, k)),
        );
        push(
            "nat_add_comm",
            &[n.clone(), m.clone()],
            add(n, m),
            add(m, n),
        );
        push(
            "cat_left_identity",
            std::slice::from_ref(xs),
            cat(a, &nil, xs),
            xs.clone(),
        );
        push(
            "cat_right_identity",
            std::slice::from_ref(xs),
            cat(a, xs, &nil),
            xs.clone(),
        );
        push(
            "cat_assoc",
            &[xs.clone(), ys.clone(), zs.clone()],
            cat(a, &cat(a, xs, ys), zs),
            cat(a, xs, &cat(a, ys, zs)),
        );
        push("len_nil", &[], len(a, &nil), zero());
        push(
            "len_cat",
            &[xs.clone(), ys.clone()],
            len(a, &cat(a, xs, ys)),
            add(&len(a, xs), &len(a, ys)),
        );
        push(
            "flatten_singleton",
            std::slice::from_ref(xs),
            flatten(a, &singleton(&list_type(a), xs)),
            xs.clone(),
        );
        push(
            "flatten_map_singleton",
            std::slice::from_ref(xs),
            flatten(a, &map(a, &list_type(a), &singleton_fn, xs)),
            xs.clone(),
        );
        push(
            "flatten_cat",
            &[xss.clone(), yss.clone()],
            flatten(a, &cat(&list_type(a), xss, yss)),
            cat(a, &flatten(a, xss), &flatten(a, yss)),
        );
        push(
            "flatten_assoc",
            std::slice::from_ref(xsss),
            flatten(
                a,
                &map(&list_type(&list_type(a)), &list_type(a), &flatten_fn, xsss),
            ),
            flatten(a, &flatten(&list_type(a), xsss)),
        );
        push(
            "foldr_cat",
            &[fr.clone(), z.clone(), xs.clone(), ys.clone()],
            foldr(a, b, fr, z, &cat(a, xs, ys)),
            foldr(a, b, fr, &foldr(a, b, fr, z, ys), xs),
        );
        push(
            "foldl_cat",
            &[fl.clone(), xs.clone(), ys.clone(), z.clone()],
            foldl(a, b, fl, z, &cat(a, xs, ys)),
            foldl(a, b, fl, &foldl(a, b, fl, z, xs), ys),
        );
        push(
            "flatten_foldr",
            std::slice::from_ref(xss),
            flatten(a, xss),
            foldr(
                &list_type(a),
                &list_type(a),
                &operator("cat", a, None),
                &nil,
                xss,
            ),
        );
        out
    }
}

/// Exact universally quantified statements, in exported result order.
pub fn expected_theorems() -> Vec<(String, Value)> {
    Symbols::new().statements()
}

#[derive(Clone)]
struct EqProof {
    cid: String,
    left: Value,
    right: Value,
    context: Value,
}
struct Script<'a, E> {
    infer: &'a mut dyn FnMut(&str) -> Result<String, E>,
}

impl<E> Script<'_, E> {
    fn submit(&mut self, proof: Value) -> Result<String, E> {
        (self.infer)(&proof.to_string())
    }
    fn reduction(&mut self, term: &Value, context: &Value) -> Result<String, E> {
        // A stable variable has no reduction. The identity redex makes one
        // legitimate beta step available without ignoring callback failures.
        let ty = syntax_type(term);
        let var = variable("__list_reduce", &ty);
        let redex = application(&lambda(&var, &var), term, ty);
        let beta = self.submit(json!({"$type":"vc.cov.proof#beta","term":redex,"lhs":context}))?;
        let backwards =
            self.submit(json!({"$type":"vc.cov.proof#eqSymm","premise":link(&beta)}))?;
        let reduced =
            self.submit(json!({"$type":"vc.cov.proof#termReduce","term":redex,"lhs":context}))?;
        self.submit(
            json!({"$type":"vc.cov.proof#eqTrans","left":link(&backwards),"right":link(&reduced)}),
        )
    }
    fn sym(&mut self, proof: EqProof) -> Result<EqProof, E> {
        let cid = self.submit(json!({"$type":"vc.cov.proof#eqSymm","premise":link(&proof.cid)}))?;
        Ok(EqProof {
            cid,
            left: proof.right,
            right: proof.left,
            context: proof.context,
        })
    }
    fn trans(&mut self, left: EqProof, right: EqProof) -> Result<EqProof, E> {
        let cid = self.submit(
            json!({"$type":"vc.cov.proof#eqTrans","left":link(&left.cid),"right":link(&right.cid)}),
        )?;
        Ok(EqProof {
            cid,
            left: left.left,
            right: right.right,
            context: left.context,
        })
    }
    // Transitivity accepts the bridge only if both checked normal forms agree.
    fn defeq(&mut self, left: &Value, right: &Value, context: &Value) -> Result<EqProof, E> {
        let lhs = self.reduction(left, context)?;
        let rhs = self.reduction(right, context)?;
        let backwards = self.submit(json!({"$type":"vc.cov.proof#eqSymm","premise":link(&rhs)}))?;
        let cid = self.submit(
            json!({"$type":"vc.cov.proof#eqTrans","left":link(&lhs),"right":link(&backwards)}),
        )?;
        Ok(EqProof {
            cid,
            left: left.clone(),
            right: right.clone(),
            context: context.clone(),
        })
    }
    fn bridge(&mut self, left: &Value, proof: EqProof, right: &Value) -> Result<EqProof, E> {
        let before = self.defeq(left, &proof.left, &proof.context)?;
        let after = self.defeq(&proof.right, right, &proof.context)?;
        let middle = self.trans(before, proof)?;
        self.trans(middle, after)
    }
    // Ordinary application congruence through a checked lambda with a fresh
    // binder, followed by checked beta/reduction bridges at both endpoints.
    fn lift(
        &mut self,
        proof: EqProof,
        domain: &Value,
        codomain: &Value,
        body: impl Fn(&Value) -> Value,
    ) -> Result<EqProof, E> {
        let var = variable("__list_congruence", domain);
        let function = lambda(&var, &body(&var));
        let reflexive = self
            .submit(json!({"$type":"vc.cov.proof#eqRefl","term":function,"lhs":proof.context}))?;
        let cid = self.submit(json!({"$type":"vc.cov.proof#appCong","function":link(&reflexive),"argument":link(&proof.cid)}))?;
        let lifted = EqProof {
            cid,
            left: application(&function, &proof.left, codomain.clone()),
            right: application(&function, &proof.right, codomain.clone()),
            context: proof.context.clone(),
        };
        self.bridge(&body(&proof.left), lifted, &body(&proof.right))
    }
    fn assume(&mut self, left: &Value, right: &Value) -> Result<EqProof, E> {
        let context = all(&[all(&[]), equation(left, right)]);
        let id = self.submit(json!({"$type":"vc.cov.proof#id","term":context}))?;
        let cid =
            self.submit(json!({"$type":"vc.cov.proof#allElim","premise":link(&id),"index":1}))?;
        Ok(EqProof {
            cid,
            left: left.clone(),
            right: right.clone(),
            context,
        })
    }
    fn forall(&mut self, mut premise: String, variables: &[Value]) -> Result<String, E> {
        for var in variables.iter().rev() {
            premise = self.submit(
                json!({"$type":"vc.cov.proof#forallIntro","premise":link(&premise),"var":var}),
            )?;
        }
        Ok(premise)
    }
    fn instance(
        &mut self,
        theorem: &str,
        args: &[Value],
        left: Value,
        right: Value,
        context: &Value,
    ) -> Result<EqProof, E> {
        let mut cid = theorem.to_owned();
        for arg in args {
            cid = self.submit(
                json!({"$type":"vc.cov.proof#forallElim","premise":link(&cid),"arg":arg}),
            )?;
        }
        if context != &all(&[]) {
            cid = self.submit(json!({"$type":"vc.cov.proof#weaken","premise":link(&cid),"assumption":context["args"][1]}))?;
        }
        Ok(EqProof {
            cid,
            left,
            right,
            context: context.clone(),
        })
    }
    fn list_induction(
        &mut self,
        var: &Value,
        element: &Value,
        property: impl Fn(&Value) -> (Value, Value),
        step: impl FnOnce(&mut Self, EqProof, &Value, &Value) -> Result<EqProof, E>,
    ) -> Result<String, E> {
        self.list_induction_base(var, element, property, None, step)
    }
    fn list_induction_base(
        &mut self,
        var: &Value,
        element: &Value,
        property: impl Fn(&Value) -> (Value, Value),
        base: Option<String>,
        step: impl FnOnce(&mut Self, EqProof, &Value, &Value) -> Result<EqProof, E>,
    ) -> Result<String, E> {
        let head = variable("__list_head", element);
        let tail = variable("__list_tail", &list_type(element));
        let (left, right) = property(&list(element, &[]));
        let base = match base {
            Some(cid) => cid,
            None => self.defeq(&left, &right, &all(&[]))?.cid,
        };
        let (left, right) = property(&tail);
        let ih = self.assume(&left, &right)?;
        let proved_step = step(self, ih, &head, &tail)?;
        let (left, right) = property(&cons(&head, &tail));
        let proved_step = self.bridge(&left, proved_step, &right)?;
        let (left, right) = property(var);
        self.submit(json!({"$type":"vc.cov.proof#listInd","var":var,"head":head,"tail":tail,"predicate":equation(&left,&right),"base":link(&base),"step":link(&proved_step.cid)}))
    }
    fn nat_induction(
        &mut self,
        var: &Value,
        property: impl Fn(&Value) -> (Value, Value),
        step: impl FnOnce(&mut Self, EqProof, &Value) -> Result<EqProof, E>,
    ) -> Result<String, E> {
        let index = variable("__nat_index", &nat_type());
        let (left, right) = property(&zero());
        let base = self.defeq(&left, &right, &all(&[]))?;
        let (left, right) = property(&index);
        let ih = self.assume(&left, &right)?;
        let proved_step = step(self, ih, &index)?;
        let (left, right) = property(&succ(&index));
        let proved_step = self.bridge(&left, proved_step, &right)?;
        let (left, right) = property(var);
        self.submit(json!({"$type":"vc.cov.proof#natInd","var":var,"index":index,"predicate":equation(&left,&right),"base":link(&base.cid),"step":link(&proved_step.cid)}))
    }
}

/// Produce universally quantified list laws through ordinary checked callbacks.
pub fn run_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut s = Script { infer: &mut infer };
    let v = Symbols::new();
    let Symbols {
        a,
        b,
        n,
        m,
        k,
        xs,
        ys,
        zs,
        xss,
        yss,
        xsss,
        fr,
        fl,
        z,
    } = &v;
    let empty = all(&[]);
    let nil = list(a, &[]);
    let mut results = vec![];
    let mut save = |name: &str, proof: String| {
        results.push(NamedProof {
            name: name.to_owned(),
            proof: proof.clone(),
        });
        proof
    };

    let p = s.defeq(&add(n, &zero()), n, &empty)?;
    save(
        "nat_add_zero_right",
        s.forall(p.cid, std::slice::from_ref(n))?,
    );
    let p = s.defeq(&add(n, &succ(m)), &succ(&add(n, m)), &empty)?;
    save(
        "nat_add_succ_right",
        s.forall(p.cid, &[n.clone(), m.clone()])?,
    );
    let p = s.nat_induction(
        n,
        |n| (add(&zero(), n), n.clone()),
        |s, ih, _| s.lift(ih, &nat_type(), &nat_type(), succ),
    )?;
    let zero_left = save("nat_add_zero_left", s.forall(p, std::slice::from_ref(n))?);
    let p = s.nat_induction(
        m,
        |m| (add(&succ(n), m), succ(&add(n, m))),
        |s, ih, _| s.lift(ih, &nat_type(), &nat_type(), succ),
    )?;
    let succ_left = save("nat_add_succ_left", s.forall(p, &[n.clone(), m.clone()])?);
    let p = s.nat_induction(
        k,
        |k| (add(&add(n, m), k), add(n, &add(m, k))),
        |s, ih, _| s.lift(ih, &nat_type(), &nat_type(), succ),
    )?;
    save(
        "nat_add_assoc",
        s.forall(p, &[n.clone(), m.clone(), k.clone()])?,
    );

    let index = variable("__nat_index", &nat_type());
    let base = s.instance(
        &zero_left,
        std::slice::from_ref(n),
        add(&zero(), n),
        n.clone(),
        &empty,
    )?;
    let base = s.sym(base)?;
    let base = s.bridge(&add(n, &zero()), base, &add(&zero(), n))?;
    let ih = s.assume(&add(n, &index), &add(&index, n))?;
    let step = s.lift(ih.clone(), &nat_type(), &nat_type(), succ)?;
    let lemma = s.instance(
        &succ_left,
        &[index.clone(), n.clone()],
        add(&succ(&index), n),
        succ(&add(&index, n)),
        &ih.context,
    )?;
    let lemma = s.sym(lemma)?;
    let step = s.trans(step, lemma)?;
    let step = s.bridge(&add(n, &succ(&index)), step, &add(&succ(&index), n))?;
    let p = s.submit(json!({"$type":"vc.cov.proof#natInd","var":m,"index":index,"predicate":equation(&add(n,m),&add(m,n)),"base":link(&base.cid),"step":link(&step.cid)}))?;
    save("nat_add_comm", s.forall(p, &[n.clone(), m.clone()])?);

    let p = s.defeq(&cat(a, &nil, xs), xs, &empty)?;
    save(
        "cat_left_identity",
        s.forall(p.cid, std::slice::from_ref(xs))?,
    );
    let p = s.list_induction(
        xs,
        a,
        |xs| (cat(a, xs, &nil), xs.clone()),
        |s, ih, h, _| s.lift(ih, &list_type(a), &list_type(a), |t| cons(h, t)),
    )?;
    let cat_right = save("cat_right_identity", s.forall(p, std::slice::from_ref(xs))?);
    let p = s.list_induction(
        xs,
        a,
        |xs| (cat(a, &cat(a, xs, ys), zs), cat(a, xs, &cat(a, ys, zs))),
        |s, ih, h, _| s.lift(ih, &list_type(a), &list_type(a), |t| cons(h, t)),
    )?;
    let cat_assoc = save(
        "cat_assoc",
        s.forall(p, &[xs.clone(), ys.clone(), zs.clone()])?,
    );
    let p = s.defeq(&len(a, &nil), &zero(), &empty)?;
    save("len_nil", p.cid);
    let len_base = s.instance(
        &zero_left,
        &[len(a, ys)],
        add(&zero(), &len(a, ys)),
        len(a, ys),
        &empty,
    )?;
    let len_base = s.sym(len_base)?;
    let len_base = s.bridge(
        &len(a, &cat(a, &nil, ys)),
        len_base,
        &add(&len(a, &nil), &len(a, ys)),
    )?;
    let p = s.list_induction_base(
        xs,
        a,
        |xs| (len(a, &cat(a, xs, ys)), add(&len(a, xs), &len(a, ys))),
        Some(len_base.cid),
        |s, ih, _, t| {
            let lifted = s.lift(ih.clone(), &nat_type(), &nat_type(), succ)?;
            let lemma = s.instance(
                &succ_left,
                &[len(a, t), len(a, ys)],
                add(&succ(&len(a, t)), &len(a, ys)),
                succ(&add(&len(a, t), &len(a, ys))),
                &ih.context,
            )?;
            let lemma = s.sym(lemma)?;
            s.trans(lifted, lemma)
        },
    )?;
    save("len_cat", s.forall(p, &[xs.clone(), ys.clone()])?);

    let p = s.instance(
        &cat_right,
        std::slice::from_ref(xs),
        cat(a, xs, &nil),
        xs.clone(),
        &empty,
    )?;
    let p = s.bridge(&flatten(a, &singleton(&list_type(a), xs)), p, xs)?;
    save(
        "flatten_singleton",
        s.forall(p.cid, std::slice::from_ref(xs))?,
    );
    let singleton_fn = singleton_body(a);
    let p = s.list_induction(
        xs,
        a,
        |xs| {
            (
                flatten(a, &map(a, &list_type(a), &singleton_fn, xs)),
                xs.clone(),
            )
        },
        |s, ih, h, _| s.lift(ih, &list_type(a), &list_type(a), |t| cons(h, t)),
    )?;
    save(
        "flatten_map_singleton",
        s.forall(p, std::slice::from_ref(xs))?,
    );
    let p = s.list_induction(
        xss,
        &list_type(a),
        |xss| {
            (
                flatten(a, &cat(&list_type(a), xss, yss)),
                cat(a, &flatten(a, xss), &flatten(a, yss)),
            )
        },
        |s, ih, h, t| {
            let lifted = s.lift(ih.clone(), &list_type(a), &list_type(a), |rest| {
                cat(a, h, rest)
            })?;
            let lemma = s.instance(
                &cat_assoc,
                &[h.clone(), flatten(a, t), flatten(a, yss)],
                cat(a, &cat(a, h, &flatten(a, t)), &flatten(a, yss)),
                cat(a, h, &cat(a, &flatten(a, t), &flatten(a, yss))),
                &ih.context,
            )?;
            let lemma = s.sym(lemma)?;
            s.trans(lifted, lemma)
        },
    )?;
    let flatten_cat = save("flatten_cat", s.forall(p, &[xss.clone(), yss.clone()])?);
    let flatten_fn = operator("flatten", a, None);
    let p = s.list_induction(
        xsss,
        &list_type(&list_type(a)),
        |xsss| {
            (
                flatten(
                    a,
                    &map(&list_type(&list_type(a)), &list_type(a), &flatten_fn, xsss),
                ),
                flatten(a, &flatten(&list_type(a), xsss)),
            )
        },
        |s, ih, h, t| {
            let lifted = s.lift(ih.clone(), &list_type(a), &list_type(a), |rest| {
                cat(a, &flatten(a, h), rest)
            })?;
            let tail = flatten(&list_type(a), t);
            let lemma = s.instance(
                &flatten_cat,
                &[h.clone(), tail.clone()],
                flatten(a, &cat(&list_type(a), h, &tail)),
                cat(a, &flatten(a, h), &flatten(a, &tail)),
                &ih.context,
            )?;
            let lemma = s.sym(lemma)?;
            s.trans(lifted, lemma)
        },
    )?;
    save("flatten_assoc", s.forall(p, std::slice::from_ref(xsss))?);
    let p = s.list_induction(
        xs,
        a,
        |xs| {
            (
                foldr(a, b, fr, z, &cat(a, xs, ys)),
                foldr(a, b, fr, &foldr(a, b, fr, z, ys), xs),
            )
        },
        |s, ih, h, _| {
            let partial = application(fr, h, function_type(b, b));
            s.lift(ih, b, b, |rest| application(&partial, rest, b.clone()))
        },
    )?;
    save(
        "foldr_cat",
        s.forall(p, &[fr.clone(), z.clone(), xs.clone(), ys.clone()])?,
    );

    // The changing foldl accumulator must be quantified inside its predicate.
    let head = variable("__list_head", a);
    let tail = variable("__list_tail", &list_type(a));
    let foldl_property = |xs: &Value| {
        forall(
            z,
            &equation(
                &foldl(a, b, fl, z, &cat(a, xs, ys)),
                &foldl(a, b, fl, &foldl(a, b, fl, z, xs), ys),
            ),
        )
    };
    let base = s.defeq(
        &foldl(a, b, fl, z, &cat(a, &nil, ys)),
        &foldl(a, b, fl, &foldl(a, b, fl, z, &nil), ys),
        &empty,
    )?;
    let base = s.forall(base.cid, std::slice::from_ref(z))?;
    let context = all(&[empty.clone(), foldl_property(&tail)]);
    let assumed = s.submit(json!({"$type":"vc.cov.proof#id","term":context}))?;
    let ih =
        s.submit(json!({"$type":"vc.cov.proof#allElim","premise":link(&assumed),"index":1}))?;
    let partial = application(fl, z, function_type(a, b));
    let next = application(&partial, &head, b.clone());
    let cid =
        s.submit(json!({"$type":"vc.cov.proof#forallElim","premise":link(&ih),"arg":next}))?;
    let ih = EqProof {
        cid,
        left: foldl(a, b, fl, &next, &cat(a, &tail, ys)),
        right: foldl(a, b, fl, &foldl(a, b, fl, &next, &tail), ys),
        context,
    };
    let step = s.bridge(
        &foldl(a, b, fl, z, &cat(a, &cons(&head, &tail), ys)),
        ih,
        &foldl(a, b, fl, &foldl(a, b, fl, z, &cons(&head, &tail)), ys),
    )?;
    let step = s.forall(step.cid, std::slice::from_ref(z))?;
    let p = s.submit(json!({"$type":"vc.cov.proof#listInd","var":xs,"head":head,"tail":tail,"predicate":foldl_property(xs),"base":link(&base),"step":link(&step)}))?;
    save(
        "foldl_cat",
        s.forall(p, &[fl.clone(), xs.clone(), ys.clone()])?,
    );
    let cat_fn = operator("cat", a, None);
    let p = s.list_induction(
        xss,
        &list_type(a),
        |xss| {
            (
                flatten(a, xss),
                foldr(&list_type(a), &list_type(a), &cat_fn, &nil, xss),
            )
        },
        |s, ih, h, _| s.lift(ih, &list_type(a), &list_type(a), |rest| cat(a, h, rest)),
    )?;
    save("flatten_foldr", s.forall(p, std::slice::from_ref(xss))?);
    Ok(results)
}
