(module
  (func $step (param $n i32) (result i32)
    (if (result i32) (i32.and (local.get $n) (i32.const 1))
      (then (i32.add (i32.mul (local.get $n) (i32.const 3)) (i32.const 1)))
      (else (i32.shr_u (local.get $n) (i32.const 1)))))
  (func $steps (export "steps") (param $n i32) (result i32)
    (local $c i32)
    (block $done
      (loop $l
        (br_if $done (i32.le_u (local.get $n) (i32.const 1)))
        (local.set $n (call $step (local.get $n)))
        (local.set $c (i32.add (local.get $c) (i32.const 1)))
        (br_if $done (i32.ge_u (local.get $c) (i32.const 1000)))
        (br $l)))
    (local.get $c)))
