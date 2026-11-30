(module
  (import "covalence_cas" "input_len" (func $len (result i32)))
  (import "covalence_cas" "input_read" (func $read (param i32 i32 i32) (result i32)))
  (import "covalence_cas" "emit_output" (func $emit (param i32 i32) (result i32)))
  (memory (export "memory") 1)

  (func $delimiter (param $c i32) (result i32)
    local.get $c i32.const 32 i32.eq
    local.get $c i32.const 9 i32.sub i32.const 4 i32.le_u i32.or
    local.get $c i32.const 40 i32.sub i32.const 1 i32.le_u i32.or)

  ;; Rule IDs 1, 2 and 3 stand for AX, REFL and MP.
  (func $rule (param $n i32) (result i32)
    local.get $n i32.const 4 i32.lt_u if i32.const 0 return end
    i32.const 16 i32.load8_u i32.const 40 i32.ne if i32.const 0 return end
    i32.const 17 i32.load16_u i32.const 0x5841 i32.eq
    i32.const 19 i32.load8_u call $delimiter i32.and
    if i32.const 1 return end
    local.get $n i32.const 6 i32.ge_u
    i32.const 17 i32.load i32.const 0x4c464552 i32.eq i32.and
    i32.const 21 i32.load8_u call $delimiter i32.and
    if i32.const 2 return end
    i32.const 17 i32.load16_u i32.const 0x504d i32.eq
    i32.const 19 i32.load8_u call $delimiter i32.and
    if i32.const 3 return end
    i32.const 0)

  ;; Fixed nine-byte verdict: rule ID (zero on rejection), token count and
  ;; maximum depth as little-endian u32s. Tokens exclude parentheses.
  (func (export "run") (local $n i32) (local $i i32) (local $c i32)
    (local $depth i32) (local $max i32) (local $tokens i32)
    (local $in_token i32) (local $rule_id i32)
    block $finish
      call $len local.tee $n i32.const 65000 i32.gt_u br_if $finish
      i32.const 0 i32.const 16 local.get $n call $read
      local.get $n i32.ne br_if $finish
      loop $next
        local.get $i local.get $n i32.ge_u if
          local.get $depth i32.eqz if local.get $n call $rule local.set $rule_id end
          br $finish
        end
        local.get $i i32.const 16 i32.add i32.load8_u local.set $c
        local.get $c i32.const 40 i32.eq if
          local.get $depth i32.const 1 i32.add local.tee $depth
          local.get $max i32.gt_u if local.get $depth local.set $max end
        end
        local.get $c i32.const 41 i32.eq if
          local.get $depth i32.eqz br_if $finish
          local.get $depth i32.const 1 i32.sub local.tee $depth i32.eqz if
            local.get $i i32.const 1 i32.add local.get $n i32.ne br_if $finish
          end
        end
        local.get $c call $delimiter if
          i32.const 0 local.set $in_token
        else
          local.get $in_token i32.eqz if
            local.get $tokens i32.const 1 i32.add local.set $tokens
            i32.const 1 local.set $in_token
          end
        end
        local.get $i i32.const 1 i32.add local.set $i
        br $next
      end
    end
    i32.const 0 local.get $rule_id i32.store8
    i32.const 1 local.get $tokens i32.store
    i32.const 5 local.get $max i32.store
    i32.const 0 i32.const 9 call $emit drop))
