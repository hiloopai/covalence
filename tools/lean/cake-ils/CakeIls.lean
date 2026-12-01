import Silmaril.CakeML.ILs.Main

/-! Entry point of `lake exe cake-ils` (driver: `Silmaril/CakeML/ILs/Main.lean`). -/

def main (args : List String) : IO UInt32 :=
  Silmaril.CakeML.ILs.Main.run args
