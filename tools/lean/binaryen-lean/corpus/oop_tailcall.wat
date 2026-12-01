;; features: all
(module
  ;; Out of profile: return_call. Accumulator factorial and mutual even/odd in
  ;; constant stack space (deep recursion must not exhaust the stack).
  (func $fact_acc (param $n i64) (param $acc i64) (result i64)
    (if (result i64) (i64.le_u (local.get $n) (i64.const 1))
      (then (local.get $acc))
      (else (return_call $fact_acc (i64.sub (local.get $n) (i64.const 1))
                                   (i64.mul (local.get $n) (local.get $acc))))))
  (func $fact (export "fact") (param $n i64) (result i64)
    (return_call $fact_acc (local.get $n) (i64.const 1)))
  (func $even (export "even") (param $n i32) (result i32)
    (if (result i32) (i32.eqz (local.get $n)) (then (i32.const 1))
      (else (return_call $odd (i32.sub (local.get $n) (i32.const 1))))))
  (func $odd (param $n i32) (result i32)
    (if (result i32) (i32.eqz (local.get $n)) (then (i32.const 0))
      (else (return_call $even (i32.sub (local.get $n) (i32.const 1)))))))
