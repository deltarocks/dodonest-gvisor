{
  lib,
  buildGo127Module,
  sbx-run,
  sbx-egress,
}:
buildGo127Module (finalAttrs: {
  pname = "sbx-gvisor";
  version = lib.pipe ./go.mod [
    lib.readFile
    (lib.splitString "\n")
    (lib.findFirst (lib.hasPrefix "\tgvisor.dev/gvisor v") (
      throw "gvisor.dev/gvisor missing in go.mod"
    ))
    (lib.removePrefix "\tgvisor.dev/gvisor v")
  ];

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./go.mod
      ./go.sum
      ./main.go
      ./blobfs
      ./connect
      ./fdtable
      ./sentry
      ./storefs
      ./vsock
      ./sidecars
    ];
  };

  vendorHash = "sha256-irQFXgKiJ9kI96FC33XaMoguQfWoF+uAPPFPQtb/vWo=";

  subPackages = [
    "."
    "sentry"
  ];
  env.CGO_ENABLED = 0;
  ldflags = [
    "-s"
    "-w"
    "-X=gvisor.dev/gvisor/runsc/version.version=sbx-v${finalAttrs.version}"
  ];
  hardeningDisable = [ "all" ];
  doCheck = false;

  postConfigure = ''
    chmod -R u+w vendor/gvisor.dev/gvisor/runsc/container vendor/gvisor.dev/gvisor/runsc/boot vendor/gvisor.dev/gvisor/runsc/fsgofer vendor/gvisor.dev/gvisor/runsc/cmd vendor/gvisor.dev/gvisor/pkg/sentry/control vendor/gvisor.dev/gvisor/pkg/sentry/kernel vendor/gvisor.dev/gvisor/pkg/sentry/fsimpl/gofer vendor/gvisor.dev/gvisor/pkg/abi/linux vendor/gvisor.dev/gvisor/pkg/sentry/syscalls/linux vendor/gvisor.dev/gvisor/pkg/lisafs
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/readonly-container-mount.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/ramfs.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/storefs.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/portforward.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/exec-die-with-client.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/gofer-owner.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/systemd.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/volatile-root.patch}
    patch -p1 -d vendor/gvisor.dev/gvisor < ${./patches/reparent-to-init.patch}
  '';

  postBuild = ''
    sidecarFlags=(
      -Os -fno-pie -ffreestanding -fno-sanitize=all -fno-stack-protector
      -fno-asynchronous-unwind-tables -fno-unwind-tables
      -static -nostdlib -nostartfiles
      -Wl,--build-id=none -Wl,--gc-sections -Wl,-s -Wl,-n
    )
    for s in procumounter prewarmer fdparking; do
      $CC "''${sidecarFlags[@]}" -o "sidecars/$s" "sidecars/$s.c"
    done
  '';

  postInstall = ''
    libexec=$out/libexec/sbx-gvisor
    mkdir -p $libexec/gvisor-bin
    mv $out/bin/sbx-gvisor $libexec/sbx-runsc
    mv $out/bin/sentry $libexec/gvisor-bin/gvisor_sentry
    install -m755 sidecars/procumounter $libexec/gvisor-bin/gvisor-proc-umounter
    install -m755 sidecars/prewarmer $libexec/gvisor-bin/gvisor-sentry-prewarmer
    install -m755 sidecars/fdparking $libexec/gvisor-bin/runsc-fd-parking
    ln -s ../libexec/sbx-gvisor/sbx-runsc $out/bin/sbx-runsc
    ln -s ${lib.getExe sbx-run} $out/bin/sbx-run
    ln -s ${lib.getExe sbx-egress} $out/bin/sbx-egress
  '';

  meta = {
    homepage = "https://gvisor.dev";
    license = lib.licenses.asl20;
    mainProgram = "sbx-runsc";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
})
