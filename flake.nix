{
  description = "gVisor";
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-26.05";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    shelly.url = "github:CertainLach/shelly";
  };
  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      imports = [ inputs.shelly.flakeModule ];
      flake.overlays.default = final: _prev: {
        sbx-gvisor = final.callPackage ./package.nix { };
      };
      perSystem =
        { config, pkgs, ... }:
        {
          packages =
            let
              sbx-gvisor = pkgs.callPackage ./package.nix { };
            in
            {
              inherit sbx-gvisor;
              default = sbx-gvisor;
            };
          shelly.shells.default = {
            inputsFrom = [ config.packages.default ];
          };
        };
    };
}
