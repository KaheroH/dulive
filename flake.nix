{
  description = "dulive – live disk-usage tree in the terminal";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" ];
        };
      in
      {
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = [ rustToolchain ];
        };

        packages = rec {
          dulive = pkgs.rustPlatform.buildRustPackage {
            pname = "dulive";
            version = "0.1.0";
            src = ./.;
            cargoLock = {
    lockFile = ./Cargo.lock;
    # Git dependencies need a fixed-output hash; bump one when Cargo.lock moves to a new commit.
    outputHashes = {
      "flowmap-0.1.0" = "sha256-Q1QzvToWi9Q9NpPMoG7jx/KFU0aMYLEL0WsSYzea5J0=";
      "palette-0.1.0" = "sha256-uO1kj/tAoDPqA3o95oNSUGsrIewidubhwvMMPlNp0Ng=";
    };
  };
            meta = with pkgs.lib; {
              description = "Live disk-usage tree that shows growth, moves and deletions as they happen";
              homepage = "https://github.com/KaheroH/dulive";
              license = licenses.mit;
              mainProgram = "dulive";
              platforms = platforms.linux;
            };
          };
          default = dulive;
        };
      }
    );
}
