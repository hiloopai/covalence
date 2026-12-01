import Silmaril.Wasm.Binaryen.Exe.Main

/-! Entry point of `lake exe binaryen-lean` (driver: `Silmaril/Wasm/Binaryen/Exe/Main.lean`;
design and trust story: `docs/BinaryenLeanExe.md`). -/

def main (args : List String) : IO UInt32 :=
  Silmaril.Wasm.Binaryen.Exe.run args
