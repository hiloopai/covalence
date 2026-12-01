;; features: all
(module
  (tag $e (param i32))
  (func $thrower (param $x i32) (result i32)
    (if (i32.lt_s (local.get $x) (i32.const 0)) (then (throw $e (local.get $x))))
    (i32.mul (local.get $x) (i32.const 2)))
  (func $f (export "f") (param $x i32) (result i32)
    (block $h (result i32)
      (try_table (catch $e $h)
        (return (call $thrower (local.get $x))))
      (unreachable))
    (i32.const 1000)
    (i32.add)))
