;; v1 ABI: path bytes at 0, up to 4096; prefix bytes at 4096, up to 64.
;; Score = 2 * count(LF in prefix) + 1 if the basename starts with 'e'.
(module
  (memory (export "memory") 1 1)
  (func (export "score") (param $path i32) (param $prefix i32) (result i32)
    (local $i i32) (local $start i32) (local $score i32)
    (block $path_done
      (loop $path_loop
        (br_if $path_done (i32.ge_u (local.get $i) (local.get $path)))
        (if (i32.eq (i32.load8_u (local.get $i)) (i32.const 47))
          (then (local.set $start (i32.add (local.get $i) (i32.const 1)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $path_loop)))
    (if (i32.lt_u (local.get $start) (local.get $path))
      (then (local.set $score (i32.eq (i32.load8_u (local.get $start)) (i32.const 101)))))
    (local.set $i (i32.const 0))
    (block $prefix_done
      (loop $prefix_loop
        (br_if $prefix_done (i32.ge_u (local.get $i) (local.get $prefix)))
        (local.set $score
          (i32.add (local.get $score)
            (i32.shl (i32.eq (i32.load8_u offset=4096 (local.get $i)) (i32.const 10)) (i32.const 1))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $prefix_loop)))
    (local.get $score)))
