{
  lib,
  rustPlatform,
}:
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "sbx-cachefs";
  version = (lib.importTOML ./Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./build.rs
      ./schema
      ./src
      ./tests/mount.rs
      ../sbx-cache/Cargo.toml
      ../sbx-cache/build.rs
      ../sbx-cache/schema
      ../sbx-cache/src
    ];
  };
  cargoRoot = "sbx-cachefs";
  buildAndTestSubdir = "sbx-cachefs";
  cargoLock.lockFile = ./Cargo.lock;
  meta.mainProgram = "sbx-cachefs";
})
