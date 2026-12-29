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
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          let
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
            uiPkg = pkgs.buildNpmPackage {
              pname = "nocturne-ui";
              version = cargoToml.package.version;
              src = pkgs.lib.cleanSourceWith {
                src = ./ui;
                filter =
                  path: _type:
                  builtins.match ".*/(node_modules|dist)(/.*)?$" path == null;
              };
              nodejs = pkgs.nodejs_22;
              npmDepsHash = "sha256-Omf04exN5MktfcgvFRTPNZpfdZoZeCGAWl6yiE5ipYw=";
              installPhase = ''
                runHook preInstall
                cp -r dist "$out"
                runHook postInstall
              '';
            };
          in
          f {
            inherit system pkgs uiPkg;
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
              pkgs.nodejs_22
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
        { pkgs, uiPkg, ... }:
        let
          rustClippy = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "clippy" ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain rustClippy;
          src = craneLib.cleanCargoSource ./.;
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
              NOCTURNE_UI_DIR = uiPkg;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );
          ui = uiPkg;
        }
      );

      packages = forAllSystems (
        { pkgs, uiPkg, ... }:
        let
          rustBin = pkgs.rust-bin.stable.latest.minimal.override {
            targets = [ "aarch64-unknown-linux-musl" ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain rustBin;
          brainPython = pkgs.python3.withPackages (
            ps: with ps; [
              numpy
              scipy
            ]
          );
          mlPython = pkgs.python3.withPackages (
            ps: with ps; [
              numpy
              scipy
              torch
            ]
          );

          # Pure Cargo sources only; UI bundle is built independently by `uiPkg`
          # and injected via `NOCTURNE_UI_DIR`, so UI edits never invalidate
          # `buildDepsOnly` and Rust edits never rebuild the Vite bundle.
          src = craneLib.cleanCargoSource ./.;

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
          stagerPkg = pkgs.writeShellApplication {
            name = "nocturne-train-stager";
            runtimeInputs = [ mlPython ];
            text = ''
              exec python3 ${./companion}/train_stager.py "$@"
            '';
          };
        in
        {
          default = craneLib.buildPackage (
            nativeCommon
            // {
              cargoArtifacts = nativeArtifacts;
              NOCTURNE_UI_DIR = uiPkg;
            }
          );
          pod4 = craneLib.buildPackage (
            pod4Common
            // {
              cargoArtifacts = pod4Artifacts;
              NOCTURNE_UI_DIR = uiPkg;
            }
          );
          ui = uiPkg;
          stager = stagerPkg;
          brain = pkgs.writeShellApplication {
            name = "nocturne-brain";
            runtimeInputs = [ brainPython ];
            text = ''
              exec python3 ${./companion}/nocturne_brain.py --trainer-bin ${stagerPkg}/bin/nocturne-train-stager "$@"
            '';
          };
          trim-alarm-track = pkgs.writeShellApplication {
            name = "trim-alarm-track";
            runtimeInputs = [
              brainPython
              pkgs.ffmpeg-headless
            ];
            text = ''
              exec python3 ${./scripts}/trim_alarm_track.py "$@"
            '';
          };
        }
      );
    };
}
