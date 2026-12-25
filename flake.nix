{
  description = "Nocturne: local Rust daemon and OLED bedside UI for Eight Sleep Pod 4";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f {
            inherit system;
            pkgs = import nixpkgs { inherit system; };
          }
        );
    in
    {
      devShells = forAllSystems (
        { pkgs, ... }:
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.pkg-config
            ];
            RUST_LOG = "nocturne=debug,tower_http=info";
          };
        }
      );

      packages = forAllSystems (
        { pkgs, system }:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          commonAttrs = {
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
          };
          crossPkgs = pkgs.pkgsCross.aarch64-multiplatform-musl;
        in
        {
          default = pkgs.rustPlatform.buildRustPackage commonAttrs;
          pod4 = crossPkgs.pkgsStatic.rustPlatform.buildRustPackage (
            commonAttrs
            // {
              doCheck = false;
            }
          );
        }
      );
    };
}
