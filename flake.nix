{
  description = "syncplay-rs: a Syncplay client that tells you why something can't be played";

  inputs.nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      version = (lib.importTOML ./Cargo.toml).package.version;
      # Only what the build needs, so README/CI edits don't trigger rebuilds.
      src = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./src
        ];
      };
      mkPackage = pkgs: pkgs.callPackage ./nix/package.nix { inherit src version; };
    in
    {
      packages = forAllSystems (pkgs: rec {
        syncplay-rs = mkPackage pkgs;
        default = syncplay-rs;
      });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          meta.description = "Run syncplay-rs";
        };
      });

      overlays.default = final: _prev: { syncplay-rs = mkPackage final; };

      nixosModules.default = import ./nix/module.nix self "system";
      darwinModules.default = import ./nix/module.nix self "system";
      homeModules.default = import ./nix/module.nix self "home";

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.default ];
          packages = with pkgs; [
            rustfmt
            clippy
            rust-analyzer
            git
          ];
          LD_LIBRARY_PATH =
            lib.makeLibraryPath
              self.packages.${pkgs.stdenv.hostPlatform.system}.default.runtimeLibs;
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);

      checks = forAllSystems (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });
    };
}
