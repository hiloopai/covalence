(module
  (func $divides (param $d i32) (param $n i32) (result i32)
    (i32.eqz (i32.rem_u (local.get $n) (local.get $d))))
  (func $isprime (export "isprime") (param $n i32) (result i32)
    (local $d i32)
    (if (i32.lt_u (local.get $n) (i32.const 2)) (then (return (i32.const 0))))
    (local.set $d (i32.const 2))
    (block $done
      (loop $l
        (br_if $done (i32.gt_u (i32.mul (local.get $d) (local.get $d)) (local.get $n)))
        (if (call $divides (local.get $d) (local.get $n)) (then (return (i32.const 0))))
        (local.set $d (i32.add (local.get $d) (i32.const 1)))
        (br $l)))
    (i32.const 1)))
