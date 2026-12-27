{
  description = "Nocturne: local Rust daemon and OLED bedside UI for Eight Sleep Pod 4";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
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
          mlPython = pkgs.python3.withPackages (
            ps: with ps; [
              numpy
              scipy
              torch
            ]
          );
        in
        {
          default = pkgs.mkShell {
            packages = [
              rustDev
              pkgs.pkg-config
            ];
            RUST_LOG = "nocturne=debug";
          };
          ml = pkgs.mkShell {
            packages = [
              mlPython
            ];
          };
        }
      );

      checks = forAllSystems (
        { pkgs, ... }:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          rustClippy = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "clippy" ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain rustClippy;
          uiFilter = path: _type: builtins.match ".*/ui(/.*)?$" path != null;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type: (uiFilter path type) || (craneLib.filterCargoSources path type);
          };
          common = {
            inherit src;
            strictDeps = true;
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
          };
          cargoArtifacts = craneLib.buildDepsOnly common;
        in
        {
          clippy = craneLib.cargoClippy (
            common
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );
        }
      );

      packages = forAllSystems (
        { pkgs, ... }:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          rustBin = pkgs.rust-bin.stable.latest.minimal.override {
            targets = [ "aarch64-unknown-linux-musl" ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain rustBin;
          mlPython = pkgs.python3.withPackages (
            ps: with ps; [
              numpy
              scipy
              torch
            ]
          );

          # Keep Cargo/Rust files plus embedded `ui/` assets (`include_str!`) while
          # allowing `buildDepsOnly` to stay completely cached across src/ui edits.
          uiFilter = path: _type: builtins.match ".*/ui(/.*)?$" path != null;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type: (uiFilter path type) || (craneLib.filterCargoSources path type);
          };

          nativeCommon = {
            inherit src;
            strictDeps = true;
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
          };
          nativeArtifacts = craneLib.buildDepsOnly nativeCommon;

          pod4Common = nativeCommon // {
            CARGO_BUILD_TARGET = "aarch64-unknown-linux-musl";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "rust-lld";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C linker-flavor=ld.lld -C link-self-contained=yes -C target-feature=+crt-static";
            doCheck = false;
          };
          pod4Artifacts = craneLib.buildDepsOnly pod4Common;
        in
        {
          default = craneLib.buildPackage (
            nativeCommon
            // {
              cargoArtifacts = nativeArtifacts;
            }
          );
          pod4 = craneLib.buildPackage (
            pod4Common
            // {
              cargoArtifacts = pod4Artifacts;
            }
          );
          brain = pkgs.writeShellApplication {
            name = "nocturne-brain";
            runtimeInputs = [ mlPython ];
            text = ''
              exec python3 ${./companion}/nocturne_brain.py "$@"
            '';
          };
          stager = pkgs.writeShellApplication {
            name = "nocturne-train-stager";
            runtimeInputs = [ mlPython ];
            text = ''
              exec python3 ${./companion}/train_stager.py "$@"
            '';
          };
        }
      );
    };
}
