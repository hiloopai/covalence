def foldBytes (bytes : List Nat) : Nat :=
  bytes.foldl (fun acc byte => (257 * acc + byte) % 65521) 0

theorem fixture : foldBytes [67, 65, 83] = 52164 := by decide
