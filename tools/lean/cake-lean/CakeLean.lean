import Silmaril.CakeML.Source.Main

/-! Entry point of `lake exe cake-lean` (driver: `Silmaril/CakeML/Source/Main.lean`). -/

def main (args : List String) : IO UInt32 :=
  Silmaril.CakeML.Source.Main.run args
