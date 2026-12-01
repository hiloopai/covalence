(module
  (func $pop (export "pop") (param $x i32) (result i32)
    (local $c i32)
    (block $done
      (loop $l
        (br_if $done (i32.eqz (local.get $x)))
        (local.set $x (i32.and (local.get $x) (i32.sub (local.get $x) (i32.const 1))))
        (local.set $c (i32.add (local.get $c) (i32.const 1)))
        (br $l)))
    (local.get $c))
  (func $popref (export "popref") (param $x i32) (result i32)
    (i32.popcnt (local.get $x))))
