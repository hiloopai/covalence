;; SIMD through scalar boundaries, and spectest imports.
(module
  (import "spectest" "print_i32" (func $print (param i32)))
  (import "spectest" "global_i32" (global $g666 i32))
  (func (export "dot") (param i32 i32) (result i32)
    (local $v v128)
    (local.set $v (i32x4.dot_i16x8_s (i16x8.splat (local.get 0)) (i16x8.splat (local.get 1))))
    (i32x4.extract_lane 3 (local.get $v)))
  (func (export "shuffle") (result i64)
    (i64x2.extract_lane 1
      (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
        (v128.const i32x4 1 2 3 4) (v128.const i64x2 0x0102030405060708 0x1112131415161718))))
  (func (export "fmin") (param f32 f32) (result f32)
    (f32x4.extract_lane 0 (f32x4.min (f32x4.splat (local.get 0)) (f32x4.splat (local.get 1)))))
  (func (export "g666") (result i32)
    (call $print (global.get $g666))
    (global.get $g666)))
