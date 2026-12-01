;; JavaScriptCore (macOS 26.5.1) crashes on one call of f1 (any i64):
;;   node tools/wasm-lean/run-jsc.mjs tools/wasm-lean/tests/engine-bugs/jsc-omg-fixssa-crash.wat f1 i64:0
;; The process dies with SIGKILL (EXC_BREAKPOINT, PAC_EXCEPTION) in the OMG
;; tier-up compiler thread: JSC::B3::fixSSA -> B3::Value::replaceWithIdentity
;; (assertion), called from Wasm::parseAndCompileOMG. f1 recurses without
;; bound, so the expected outcome is call-stack exhaustion: SpiderMonkey, V8
;; and Wasmtime report that, and so does jsc with --useOMGJIT=false or
;; --useBBQJIT=false. Found by fuzz-diff.mjs --browsers (case 238, scalar
;; profile), minimized with wasm-tools shrink.
(module
  (type (;0;) (func (param i64)))
  (memory (;0;) i64 1 15)
  (global (;0;) (mut i64) i64.const 0)
  (global (;1;) (mut i64) i64.const 0)
  (global (;2;) (mut i32) i32.const 0)
  (global (;3;) (mut i32) i32.const 0)
  (global (;4;) (mut i32) i32.const 0)
  (export "f1" (func 0))
  (func (;0;) (type 0) (param i64)
    (local i64 i64 i64 i64 i64 i64 f32 i64 i32 f32 i64 i64 i64 i64 i64 i64 f32 i64 f64 f64 f64 i64 f32)
    i32.const 0
    if ;; label = @1
      unreachable
    end
    global.get 4
    global.set 4
    i32.const 1
    if (result i32) ;; label = @1
      ref.null extern
      block ;; label = @2
        block ;; label = @3
          i32.const 0
          br_if 0 (;@3;)
          i32.const 1
          br_if 0 (;@3;)
          br 1 (;@2;)
        end
      end
      local.get 3
      block ;; label = @2
        block ;; label = @3
          i32.const 0
          br_if 0 (;@3;)
          i32.const 0
          br_if 0 (;@3;)
          br 1 (;@2;)
        end
        i64.const 0
        local.set 5
      end
      i32.const 1
      if (type 0) (param i64) ;; label = @2
        local.set 6
        block ;; label = @3
          block ;; label = @4
            i32.const 0
            br_if 0 (;@4;)
            i32.const 0
            br_if 0 (;@4;)
            br 1 (;@3;)
          end
        end
        f32.const 0x0p+0 (;=0;)
        i32.const 1
        block (result i64) ;; label = @3
          block (result f64) ;; label = @4
            block ;; label = @5
              block ;; label = @6
                i32.const 0
                br_if 0 (;@6;)
                i32.const 0
                br_if 0 (;@6;)
                br 1 (;@5;)
              end
            end
            local.get 9
            memory.size
            i64.extend16_s
            call 0
            f32.const 0x1.778888p+87 (;=226995970000000000000000000;)
            i32.const 0
            i32.const 0
            block ;; label = @5
              block ;; label = @6
                i32.const 0
                br_if 0 (;@6;)
                i32.const 1
                br_if 0 (;@6;)
                br 1 (;@5;)
              end
            end
            block ;; label = @5
              block ;; label = @6
                i32.const 0
                br_if 0 (;@6;)
                i32.const 0
                br_if 0 (;@6;)
                br 1 (;@5;)
              end
            end
            block ;; label = @5
              block ;; label = @6
                i32.const 1
                br_if 0 (;@6;)
                i32.const 0
                br_if 0 (;@6;)
                br 1 (;@5;)
              end
            end
            local.get 17
            block ;; label = @5
              block ;; label = @6
                i32.const 0
                br_if 0 (;@6;)
                i32.const 1
                br_if 0 (;@6;)
                br 1 (;@5;)
              end
            end
            i32.const 0
            if ;; label = @5
              f64.const 0x0p+0 (;=0;)
              local.set 20
            end
            i32.const 0
            if ;; label = @5
              f64.const -0x1p+31 (;=-2147483648;)
              local.set 20
            end
            i32.const 1
            if ;; label = @5
              f64.const 0x1.fffffffcp+30 (;=2147483647;)
              local.set 20
            end
            i32.const 1
            i32.const 0
            if ;; label = @5
              f64.const 0x0p+0 (;=0;)
              local.set 21
            end
            i32.const 0
            if ;; label = @5
              f64.const -0x1.fffffffffffffp+62 (;=-9223372036854775000;)
              local.set 21
            end
            i32.const 0
            if ;; label = @5
              f64.const 0x1.fffffffffffffp+62 (;=9223372036854775000;)
              local.set 21
            end
            i64.const 0
            local.set 22
            block ;; label = @5
              block ;; label = @6
                i32.const 1
                br_if 0 (;@6;)
                i32.const 0
                br_if 0 (;@6;)
                f32.const 0x1.b6ac3p+68 (;=505755100000000000000;)
                local.set 23
                br 1 (;@5;)
              end
              f32.const 0x1.dfa51ep-109 (;=0.0000000000000000000000000000000028867583;)
              local.set 23
            end
            global.get 2
            global.set 2
            global.get 3
            i32.xor
            global.set 3
            i32.reinterpret_f32
            global.get 2
            i32.xor
            global.set 2
            global.get 3
            i32.xor
            global.set 3
            global.get 3
            i32.xor
            global.set 3
            i32.reinterpret_f32
            global.get 2
            i32.xor
            global.set 2
            global.get 3
            i32.xor
            global.set 3
            f64.const 0x1.fff8p-1059 (;=0.00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000032377;)
          end
          i64.reinterpret_f64
          global.get 1
          i64.xor
          global.set 1
          i64.const 0
        end
        global.get 0
        i64.xor
        global.set 0
        global.get 3
        i32.xor
        global.set 3
        i32.reinterpret_f32
        global.get 2
        i32.xor
        global.set 2
      else
        global.get 0
        i64.xor
        global.set 0
      end
      drop
      i32.const 0
    else
      i32.const 1
    end
    global.get 3
    i32.xor
    global.set 3
  )
)
