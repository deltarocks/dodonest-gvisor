{
  lib,
  buildGo127Module,
}:
buildGo127Module {
  pname = "sbx-egress";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.fileFilter (
      file: file.hasExt "go" || file.name == "go.mod" || file.name == "go.sum"
    ) ./.;
  };
  vendorHash = "sha256-WkD4t1x9g4r2+zYupuSpOK/AJuvaWtDEjnKHimBC+Hw=";
  env.CGO_ENABLED = 0;
  ldflags = [
    "-s"
    "-w"
  ];
  doCheck = false;
  meta = {
    mainProgram = "sbx-egress";
    platforms = lib.platforms.linux;
  };
}
