{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };
  outputs = inputs@{
    self, nixpkgs, flake-parts, rust-overlay,
  }: let
    src = with nixpkgs.lib.fileset; toSource {
      root = ./.;
      fileset = unions [
        ./crates
        ./Cargo.toml
        ./Cargo.lock
      ];
    };
    cryonet = { rustPlatform }: rustPlatform.buildRustPackage {
      inherit src;
      name = "cryonet";
      RUSTC_BOOTSTRAP = "1";
      cargoLock.lockFile = ./Cargo.lock;
    };
  in flake-parts.lib.mkFlake { inherit inputs; } {
    systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
    perSystem = { self', pkgs, system, ... }: {
      _module.args.pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
        config.allowUnfree = true;
      };
      packages.default = pkgs.callPackage cryonet {};
      packages.static = pkgs.pkgsStatic.callPackage cryonet {};
      packages.apk = pkgs.runCommand "cryonet-apk" {
        nativeBuildInputs = [ pkgs.apk-tools pkgs.fakeroot ];
      } ''
        mkdir -p $out root/usr/bin
        cp ${self'.packages.static}/bin/* root/usr/bin/
        fakeroot sh -c 'chown -R 0:0 root; exec apk mkpkg "$@"' sh --files root \
          --info name:cryonet \
          --info version:0.1.0 \
          --info description:'Cryonet mesh networking daemon' \
          --output $out/cryonet.apk
      '';
      devShells.default = pkgs.mkShell {
        RUSTC_BOOTSTRAP = "1";
        inputsFrom = [ self'.packages.default ];
        nativeBuildInputs = with pkgs; [
          clippy rustfmt
        ];
      };
    };
  };
}
