{
  buildGoModule,
  fetchFromGitHub,
}:
buildGoModule (finalAttrs: {
  pname = "iron-proxy";
  version = "0.53.0";
  src = fetchFromGitHub {
    owner = "paradigmxyz";
    repo = "iron-proxy";
    tag = "v${finalAttrs.version}";
    hash = "sha256-ABUzMznlG7nUMYuTKPweQwg0b1okz8p4bAzm9TOcOTg=";
  };
  vendorHash = "sha256-dNMIHyuflyQ+Pan1RrB+biqjQzPu4axtz7rQLkiAlyU=";
  subPackages = [ "cmd/iron-proxy" ];
  ldflags = [
    "-s"
    "-w"
  ];
  doCheck = false;
  meta.mainProgram = "iron-proxy";
})
