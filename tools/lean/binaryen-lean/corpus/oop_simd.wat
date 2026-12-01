;; features: all
(module
  ;; Out of profile: v128. Sum of the four lanes of (x,x+1,x+2,x+3) * splat(y).
  (func $dot (export "dot") (param $x i32) (param $y i32) (result i32)
    (local $v v128)
    (local.set $v
      (i32x4.mul
        (i32x4.add (i32x4.splat (local.get $x)) (v128.const i32x4 0 1 2 3))
        (i32x4.splat (local.get $y))))
    (i32.add
      (i32.add (i32x4.extract_lane 0 (local.get $v)) (i32x4.extract_lane 1 (local.get $v)))
      (i32.add (i32x4.extract_lane 2 (local.get $v)) (i32x4.extract_lane 3 (local.get $v))))))
