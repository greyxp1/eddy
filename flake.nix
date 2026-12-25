{
  description = "A private Discord music bot";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = {
    self,
    nixpkgs,
  }: let
    system = "x86_64-linux";
    pkgs = nixpkgs.legacyPackages.${system};
  in {
    packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
      pname = "jukebox";
      version = "0.1.0";
      src = self;
      cargoLock.lockFile = ./Cargo.lock;
      nativeBuildInputs = [pkgs.cmake pkgs.pkg-config];
      buildInputs = [pkgs.libopus];
      meta.mainProgram = "jukebox";
    };

    devShells.${system}.default = pkgs.mkShell {
      inputsFrom = [self.packages.${system}.default];
      packages = [pkgs.clippy pkgs.rustfmt];
    };
  };
}
