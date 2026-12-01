#!/usr/bin/env python3
"""Build the disposable Rust proof component, retaining its generated source."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
TEMPLATE = ROOT / "proofs/methane"


def prepare_sdk(project):
    """Retain the small shared proof library as relocatable production sources."""
    sdk_crates = ("math/nat", "math/hol", "math/list", "math/bytes", "lib/num", "lib/term",
                  "lib/error", "lib/cid", "lib/dasl", "lib/data", "lib/serde", "lib/rand")
    for relative in sdk_crates:
        source = ROOT / "crates" / relative
        destination = project / "sdk" / relative
        shutil.copytree(source, destination, dirs_exist_ok=True,
                        ignore=shutil.ignore_patterns("tests", "target", "__pycache__"))
        manifest = destination / "Cargo.toml"
        # The copied SDK needs production dependencies, not kernel test harnesses.
        lines = manifest.read_text().splitlines(keepends=True)
        production = []
        skipping = False
        for line in lines:
            if line.startswith("["):
                skipping = line.strip().startswith("[dev-dependencies")
            if not skipping:
                production.append(line)
        manifest.write_text("".join(production))
        if relative == "lib/error":
            # Proof guests do not render terminal diagnostics. Keeping the
            # optional native renderer would expand this standalone lockfile.
            manifest.write_text(manifest.read_text().replace('fancy = ["miette/fancy"]\n', ""))

    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
    metadata = "\n[workspace.package]\n" + "\n".join(
        f"{key} = {json.dumps(value)}" for key, value in workspace["package"].items())
    metadata += "\n\n[workspace.dependencies]\n"
    for name in ("miette", "snafu"):
        metadata += f"{name} = {json.dumps(workspace['dependencies'][name])}\n"
    for name in ("covalence-lib-cid", "covalence-lib-data", "covalence-lib-error",
                 "covalence-lib-rand", "covalence-lib-serde"):
        dependency = workspace["dependencies"][name]
        path = Path(dependency["path"]).relative_to("crates")
        metadata += f'{name} = {{ path = "sdk/{path.as_posix()}", version = "{dependency["version"]}" }}\n'
    for group, entries in workspace["lints"].items():
        metadata += f"\n[workspace.lints.{group}]\n"
        metadata += "\n".join(f"{key} = {json.dumps(value)}" for key, value in entries.items()) + "\n"
    manifest = project / "Cargo.toml"
    manifest.write_text(manifest.read_text()
                        .replace('path = "../../crates/math/nat"', 'path = "sdk/math/nat"')
                        .replace('path = "../../crates/math/hol"', 'path = "sdk/math/hol"')
                        .replace('path = "../../crates/math/list"', 'path = "sdk/math/list"')
                        .replace('path = "../../crates/math/bytes"', 'path = "sdk/math/bytes"')
                        .replace("[workspace]\n", "[workspace]\n" + metadata))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", type=Path)
    parser.add_argument("--hol", action="store_true", help="Build the multi-theorem HOL guest")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    # Parse before copying/building; the kernel authenticates the data at run time.
    template = ROOT / "proofs/hol" if args.hol else TEMPLATE
    bundle_bytes = (args.bundle or template / "bundle.json").read_bytes()
    json.loads(bundle_bytes)
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    target = ROOT / "target/glu/methane/components"
    target.mkdir(parents=True, exist_ok=True)
    # Lock preparation too: sibling outputs share the retained source folder.
    with (target / "proof-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        project = output.parent / "source"
        project.mkdir(exist_ok=True)
        for name in ("Cargo.toml", "Cargo.lock", "src", "wit"):
            source = template / name
            if source.is_dir():
                shutil.copytree(source, project / name, dirs_exist_ok=True)
            elif source.exists():
                shutil.copy2(source, project / name)
        (project / "bundle.json").write_bytes(bundle_bytes)
        prepare_sdk(project)
        # Cargo's final cdylib filename is shared across manifests in a target dir.
        # Distinct bundles need distinct artifact names, even when Cargo says fresh.
        template_package = tomllib.loads((template / "Cargo.toml").read_text())["package"]["name"]
        package = template_package + "-" + hashlib.sha256(bundle_bytes).hexdigest()[:16]
        for name in ("Cargo.toml", "Cargo.lock"):
            manifest = project / name
            if manifest.exists():
                manifest.write_text(manifest.read_text().replace(
                    f'name = "{template_package}"', f'name = "{package}"'))
        toolchain = "1.98.1"
        rustup = shutil.which("rustup")
        env = os.environ.copy()
        if rustup:
            cargo = subprocess.check_output([rustup, "which", "--toolchain", toolchain, "cargo"], text=True).strip()
            env["RUSTC"] = subprocess.check_output([rustup, "which", "--toolchain", toolchain, "rustc"], text=True).strip()
            if sys.platform == "darwin":
                # rust-lld's distribution rpath can miss the toolchain's LLVM dylib.
                llvm_lib = str(Path(env["RUSTC"]).parent.parent / "lib")
                env["DYLD_LIBRARY_PATH"] = os.pathsep.join(filter(None, [llvm_lib, env.get("DYLD_LIBRARY_PATH")]))
                # Host build scripts must not load Rustup's LLVM through Nix clang.
                for host in ("AARCH64_APPLE_DARWIN", "X86_64_APPLE_DARWIN"):
                    env.setdefault(f"CARGO_TARGET_{host}_LINKER", "/usr/bin/cc")
        else:
            cargo = shutil.which("cargo") or "cargo"
        command = [cargo, "build", "--manifest-path", str(project / "Cargo.toml"),
                   "--target", "wasm32-wasip2", "--target-dir", str(target)]
        if (project / "Cargo.lock").exists():
            command.append("--locked")
        if args.release:
            command.append("--release")
        subprocess.run(command, check=True, env=env, cwd=ROOT)
        profile = "release" if args.release else "debug"
        artifact = target / "wasm32-wasip2" / profile / (package.replace("-", "_") + ".wasm")
        pending = output.with_name(output.name + ".pending")
        shutil.copy2(artifact, pending)
        pending.replace(output)
    print(output)


if __name__ == "__main__":
    main()
