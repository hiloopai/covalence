(module
  (func $max (export "max") (param $a i32) (param $b i32) (result i32)
    (select (local.get $a) (local.get $b) (i32.gt_s (local.get $a) (local.get $b))))
  (func $rot (export "rot") (param $x i64) (param $k i64) (result i64)
    (i64.rotl (i64.xor (local.get $x) (i64.const 0x5555)) (local.get $k)))
  (func $clz (export "clz") (param $x i32) (result i32)
    (i32.add (i32.clz (local.get $x)) (i32.ctz (local.get $x)))))
