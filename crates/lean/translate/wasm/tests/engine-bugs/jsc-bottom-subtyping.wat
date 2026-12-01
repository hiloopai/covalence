;; JavaScriptCore (macOS 26.5.1) rejects these valid functions: the operand
;; check of any.convert_extern and i31.get_s/u does not accept the bottom
;; types (noextern <: extern, none <: i31):
;;   any.convert_extern reference to type (ref null noextern) expected Externref
;;   i31.get_s ref to type (ref null none) expected I31ref
;; Valid per wasm-tools, Lean `validate?`, V8, Wasmtime and SpiderMonkey.
;; (struct.get / array.len / extern.convert_any on a bottom type are accepted.)
;; Found by fuzz-diff.mjs --browsers (full profile).
(module
  (func (export "convert") (param (ref null noextern)) (result anyref)
    (any.convert_extern (local.get 0)))
  (func (export "i31") (param (ref null none)) (result i32)
    (i31.get_s (local.get 0))))
