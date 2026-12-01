#!/usr/bin/env python3
"""Build the reusable Rust-to-JS generator once, never once per proof."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[2]
VERSION = "0.2.130"
TOOLCHAIN = "1.98.1"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", type=Path, default=ROOT / "target/glu/methane/generator-js")
    args = parser.parse_args()
    rustup = shutil.which("rustup")
    if not rustup:
        raise SystemExit("Install rustup and the pinned wasm32-unknown-unknown target; see README.md")
    cargo = subprocess.check_output([rustup, "which", "--toolchain", TOOLCHAIN, "cargo"], text=True).strip()
    rustc = subprocess.check_output([rustup, "which", "--toolchain", TOOLCHAIN, "rustc"], text=True).strip()
    env = os.environ.copy()
    env["RUSTC"] = rustc
    if sys.platform == "darwin":
        # Host build scripts use the Apple linker alongside Rustup's compiler.
        env["CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"] = "/usr/bin/cc"
        env["CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER"] = "/usr/bin/cc"
    host_env = env.copy()
    if sys.platform == "darwin":
        # Only WASM builds need rust-lld's LLVM path. The native CLI's C
        # dependencies must load Nix clang's own LLVM instead.
        env["DYLD_LIBRARY_PATH"] = os.pathsep.join(filter(None, [str(Path(rustc).parent.parent / "lib"), env.get("DYLD_LIBRARY_PATH")]))
    tools = ROOT / "target/glu/tools"
    bindgen = tools / "bin/wasm-bindgen"
    if not bindgen.exists() or subprocess.check_output([bindgen, "--version"], text=True).strip() != f"wasm-bindgen {VERSION}":
        subprocess.run([cargo, "install", "wasm-bindgen-cli", "--version", VERSION, "--locked", "--root", tools], env=host_env, check=True, cwd=ROOT)
    target = ROOT / "target/glu/methane/generator"
    subprocess.run([cargo, "build", "--locked", "--release", "--target", "wasm32-unknown-unknown", "--target-dir", target,
                    "-p", "covalence-proof-wasm"], env=env, check=True, cwd=ROOT)
    output = args.out_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    subprocess.run([bindgen, target / "wasm32-unknown-unknown/release/covalence_proof_wasm.wasm",
                    "--target", "web", "--out-dir", output, "--out-name", "proofgen"], check=True, cwd=ROOT)
    # Type checking uses bindgen's .d.ts, rather than its generated JS internals.
    javascript = output / "proofgen.js"
    javascript.write_text("// @ts-nocheck\n" + javascript.read_text())
    print(output)


if __name__ == "__main__":
    main()
