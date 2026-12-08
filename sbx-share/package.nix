{
  lib,
  rustPlatform,
}:
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "sbx-share";
  version = (lib.importTOML ./Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ../vendor/smb-server
    ];
  };
  cargoRoot = "sbx-share";
  buildAndTestSubdir = "sbx-share";
  cargoLock.lockFile = ./Cargo.lock;
  meta.mainProgram = "sbx-share";
})
