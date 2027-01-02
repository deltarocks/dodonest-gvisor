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
      flake.overlays.default = final: prev: {
        sbx-run = final.pkgsStatic.callPackage ./sbx-run/package.nix { };
        sbx-acp-hook = final.pkgsStatic.callPackage ./sbx-acp-hook/package.nix { };
        sbx-trace = final.pkgsStatic.callPackage ./sbx-trace/package.nix { };
        sbx-keep = final.pkgsStatic.callPackage ./sbx-keep/package.nix { };
        sbx-egress = final.callPackage ./sbx-egress/package.nix { };
        sbx-gvisor = final.callPackage ./package.nix { };
        iron-proxy = final.callPackage ./iron-proxy.nix { };
        passt = final.callPackage ./passt.nix { inherit (prev) passt; };
      };
      perSystem =
        {
          config,
          pkgs,
          lib,
          system,
          ...
        }:
        {
          packages =
            let
              sbx-run = pkgs.pkgsStatic.callPackage ./sbx-run/package.nix { };
              sbx-egress = pkgs.callPackage ./sbx-egress/package.nix { };
              sbx-gvisor = pkgs.callPackage ./package.nix { inherit sbx-run sbx-egress; };
            in
            {
              inherit sbx-gvisor sbx-run sbx-egress;
              sbx-acp-hook = pkgs.pkgsStatic.callPackage ./sbx-acp-hook/package.nix { };
              sbx-trace = pkgs.pkgsStatic.callPackage ./sbx-trace/package.nix { };
              sbx-keep = pkgs.pkgsStatic.callPackage ./sbx-keep/package.nix { };
              sbx-guestfs = pkgs.callPackage ./sbx-guestfs/package.nix { };
              sbx-share = pkgs.callPackage ./sbx-share/package.nix { };
              sbx-cachefs = pkgs.pkgsStatic.callPackage ./sbx-cachefs/package.nix { };
              iron-proxy = pkgs.callPackage ./iron-proxy.nix { };
              passt = pkgs.callPackage ./passt.nix { };
              default = sbx-gvisor;
            }
            // lib.optionalAttrs (system == "x86_64-linux") {
              sbx-win-vm = pkgs.callPackage ./vm/windows/package.nix { inherit sbx-run; };
              sbx-guestfs-windows = pkgs.pkgsCross.mingwW64.callPackage ./sbx-guestfs/package.nix { };
            };
          checks = {
            sbx-cache = pkgs.callPackage ./sbx-cache/package.nix { };
          }
          // lib.optionalAttrs (system == "x86_64-linux") {
            sbx-cachefs-kill = pkgs.callPackage ./sbx-cachefs/tests/kill.nix { inherit (config.packages) sbx-cachefs; };
            sbx-win-vm-copy = pkgs.runCommand "sbx-win-vm-copy" { nativeBuildInputs = [ pkgs.util-linux pkgs.qemu_kvm ]; } ''
              ${pkgs.bash}/bin/bash ${./vm/windows/tests/copy.sh} ${config.packages.sbx-win-vm}/bin/sbx-win-vm
              touch $out
            '';
            sbx-share-notify = pkgs.runCommand "sbx-share-notify" { nativeBuildInputs = [ pkgs.samba pkgs.socat pkgs.coreutils ]; } ''
              ${pkgs.bash}/bin/bash ${./sbx-share/tests/notify.sh} ${config.packages.sbx-share}/bin/sbx-share
              touch $out
            '';
            sbx-win-vm-time-sync = pkgs.runCommand "sbx-win-vm-time-sync" { nativeBuildInputs = [ pkgs.socat ]; } ''
              ${pkgs.bash}/bin/bash ${./vm/windows/tests/time-sync.sh} ${config.packages.sbx-win-vm}/bin/sbx-win-vm
              touch $out
            '';
          };
          shelly.shells.default = {
            inputsFrom = [ config.packages.default ];
          };
        };
    };
}
