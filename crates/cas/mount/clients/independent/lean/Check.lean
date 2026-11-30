import MountConsistency

def main : IO Unit := do
  let got := foldBytes [67, 65, 83]
  unless got == 52164 do throw (IO.userError "unexpected folded bytes")
  IO.println got
