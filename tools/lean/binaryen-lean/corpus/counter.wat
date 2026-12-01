(module
  ;; Stateful: calls within one instance (session lines in calls.txt) must see the
  ;; global updated by earlier calls; `peek` must not be folded to the initial value.
  (global $n (mut i32) (i32.const 0))
  (global $step i32 (i32.const 3))
  (func $inc (export "inc") (result i32)
    (global.set $n (i32.add (global.get $n) (global.get $step)))
    (global.get $n))
  (func $reset (export "reset")
    (global.set $n (i32.const 0)))
  (func $peek (export "peek") (result i32)
    (global.get $n)))
