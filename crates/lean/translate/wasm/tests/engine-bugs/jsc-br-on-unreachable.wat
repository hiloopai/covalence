;; JavaScriptCore (macOS 26.5.1) rejects this valid module:
;;   CompileError: WebAssembly.Module doesn't parse at byte 10: br / br_if's
;;   target 1 exceeds control stack size 1
;; br_on_null / br_on_cast with a label depth >= 1 inside unreachable
;; (stack-polymorphic) code. Valid per wasm-tools, Lean `validate?`, V8,
;; Wasmtime and SpiderMonkey. Depth 0, reachable code, and br_if/br_table are
;; accepted. Found by fuzz-diff.mjs --browsers (full profile).
(module
  (func (export "f")
    (unreachable)
    (block (block (br_on_null 1 (ref.null func)) (drop))))
  (func (export "g")
    (unreachable)
    (block (result anyref)
      (block (br_on_cast 1 anyref anyref (ref.null any)) (drop))
      (ref.null any))
    (drop)))
