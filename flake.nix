{
  description = "Nocturne: local Rust daemon and OLED bedside UI for Eight Sleep Pod 4";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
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
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
          }
        );
    in
    {
      devShells = forAllSystems (
        { pkgs, ... }:
        let
          rustDev = pkgs.rust-bin.stable.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
              "clippy"
              "rustfmt"
            ];
            targets = [ "aarch64-unknown-linux-musl" ];
          };
        in
        {
          default = pkgs.mkShell {
            packages = [
              rustDev
              pkgs.pkg-config
            ];
            RUST_LOG = "nocturne=debug";
          };
        }
      );

      packages = forAllSystems (
        { pkgs, system }:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          rustBin = pkgs.rust-bin.stable.latest.minimal.override {
            targets = [ "aarch64-unknown-linux-musl" ];
          };
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustBin;
            rustc = rustBin;
          };
          commonAttrs = {
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
          };
        in
        {
          default = rustPlatform.buildRustPackage commonAttrs;
          pod4 = rustPlatform.buildRustPackage (
            commonAttrs
            // {
              CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "rust-lld";
              CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C linker-flavor=ld.lld -C link-self-contained=yes -C target-feature=+crt-static";
              doCheck = false;
              buildPhase = ''
                runHook preBuild
                cargo build --release --offline --target aarch64-unknown-linux-musl -j $NIX_BUILD_CORES
                runHook postBuild
              '';
              installPhase = ''
                runHook preInstall
                install -Dm755 target/aarch64-unknown-linux-musl/release/nocturne $out/bin/nocturne
                runHook postInstall
              '';
            }
          );
        }
      );
    };
}
