{
  description = "Covalence development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
    in {
      devShells = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          python = pkgs.python313.withPackages (ps: [ ps.mypy ps.opentelemetry-sdk ps.pytest ps.pytest-benchmark ]);
        in {
          default = assert pkgs.rustc.version == toolchain; pkgs.mkShell {
            packages = with pkgs; [ cargo rustc rustfmt clippy rust-analyzer git fossil direnv python maturin lld nodejs osmium-tool pkg-config openssl rustup ];
            PYO3_PYTHON = "${python}/bin/python3";
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            shellHook = ''
              export PATH="$(git rev-parse --show-toplevel)/bin:$PATH"
            '';
          };
        });
    };
}
