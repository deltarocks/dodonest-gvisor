{
  lib,
  stdenvNoCC,
  makeWrapper,
  qemu_kvm,
  swtpm,
  passt,
  virtiofsd,
  xorriso,
  samba,
  socat,
  openssh,
  coreutils,
  gawk,
  gnugrep,
  util-linux,
  OVMF,
  virtio-win,
  uid_wrapper,
  sbx-run,
}:
let
  ovmf =
    (OVMF.override {
      secureBoot = true;
      msVarsTemplate = true;
      tpmSupport = true;
    }).fd;
in
stdenvNoCC.mkDerivation {
  pname = "sbx-win-vm";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./sbx-win-vm.sh
      ./autounattend.xml.in
      ./firstboot.ps1
      ./provision.ps1
    ];
  };
  nativeBuildInputs = [ makeWrapper ];
  installPhase = ''
    runHook preInstall
    install -Dm644 -t $out/share/sbx-win-vm autounattend.xml.in firstboot.ps1 provision.ps1
    install -Dm755 sbx-win-vm.sh $out/bin/sbx-win-vm
    wrapProgram $out/bin/sbx-win-vm \
      --prefix PATH : ${
        lib.makeBinPath [
          qemu_kvm
          swtpm
          passt
          virtiofsd
          xorriso
          samba
          socat
          openssh
          coreutils
          gawk
          gnugrep
          util-linux
          sbx-run
        ]
      } \
      --set SBX_WIN_VM_DATA $out/share/sbx-win-vm \
      --set SBX_WIN_VM_OVMF ${ovmf}/FV \
      --set SBX_WIN_VM_VIRTIO ${virtio-win} \
      --set SBX_WIN_VM_UID_WRAPPER ${uid_wrapper}/lib/libuid_wrapper.so
    runHook postInstall
  '';
  meta = {
    mainProgram = "sbx-win-vm";
    platforms = [ "x86_64-linux" ];
  };
}
