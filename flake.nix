{
  description = "Prns daemon: a high-performance Reticulum transport node";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    nixpkgs-darwin-legacy.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
  };

  outputs = { self, nixpkgs, nixpkgs-darwin-legacy }:
    let
      version = "0.3.8";

      assets = {
        "x86_64-linux" = {
          target = "x86_64-unknown-linux-gnu";
          file = "prnsd-0.3.8-x86_64-unknown-linux-gnu.tar.gz";
          sha256 = "sha256-ydEkUSPRB8bFAio6lhL2xn46PhGuT24qTdLH4mGNFjM=";
        };
        "aarch64-linux" = {
          target = "aarch64-unknown-linux-gnu";
          file = "prnsd-0.3.8-aarch64-unknown-linux-gnu.tar.gz";
          sha256 = "sha256-8046IIbcEV1CukPFODaF2lwnH8OTUC9hS+MyaJpc/SE=";
        };
        "x86_64-darwin" = {
          target = "x86_64-apple-darwin";
          file = "prnsd-0.3.8-x86_64-apple-darwin.tar.gz";
          sha256 = "sha256-/k+SYo46PPMUu/UvWE9dgFHbOOY/dz5bOoGOzRwpFy0=";
        };
        "aarch64-darwin" = {
          target = "aarch64-apple-darwin";
          file = "prnsd-0.3.8-aarch64-apple-darwin.tar.gz";
          sha256 = "sha256-mh6i8Soy5JKdgY1JT+UXq3XhamnIZmQN0m6xuclDjT0=";
        };
      };

      systems = builtins.attrNames assets;
      forAllSystems = nixpkgs.lib.genAttrs systems;

      pkgsFor = system:
        if system == "x86_64-darwin"
        then nixpkgs-darwin-legacy.legacyPackages.${system}
        else nixpkgs.legacyPackages.${system};

      prnsdFor = system:
        let
          pkgs = pkgsFor system;
          asset = assets.${system};
        in
        pkgs.stdenv.mkDerivation {
          pname = "prnsd";
          inherit version;

          src = pkgs.fetchurl {
            url = "https://github.com/KenAKAFrosty/Prns/releases/download/v${version}/${asset.file}";
            inherit (asset) sha256;
          };

          sourceRoot = "prnsd-${version}-${asset.target}";

          nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.autoPatchelfHook ];
          buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.stdenv.cc.cc.lib ];

          dontConfigure = true;
          dontBuild = true;

          installPhase = ''
            runHook preInstall
            install -Dm755 prnsd "$out/bin/prnsd"
            install -Dm644 LICENSE-APACHE "$out/share/doc/prnsd/LICENSE-APACHE"
            install -Dm644 LICENSE-MIT "$out/share/doc/prnsd/LICENSE-MIT"
            install -Dm644 THIRD_PARTY_NOTICES.md "$out/share/doc/prnsd/THIRD_PARTY_NOTICES.md"
            install -Dm644 build-identity.json "$out/share/doc/prnsd/build-identity.json"
            runHook postInstall
          '';

          meta = with pkgs.lib; {
            description = "Prns daemon: a high-performance Reticulum transport node";
            homepage = "https://github.com/KenAKAFrosty/Prns";
            downloadPage = "https://github.com/KenAKAFrosty/Prns/releases";
            license = with licenses; [ mit asl20 ];
            mainProgram = "prnsd";
            platforms = systems;
            sourceProvenance = [ sourceTypes.binaryNativeCode ];
          };
        };
    in
    {
      # packages.<system>.prnsd, packages.<system>.prebuilt, and packages.<system>.default
      # all install the same prebuilt release artifact.
      packages = forAllSystems (system: rec {
        prnsd = prnsdFor system;
        prebuilt = prnsd;
        default = prnsd;
      });

      apps = forAllSystems (system:
        let
          prnsdPkg = prnsdFor system;
        in
        {
          prnsd = {
            type = "app";
            program = "${prnsdPkg}/bin/prnsd";
          };
          prebuilt = {
            type = "app";
            program = "${prnsdPkg}/bin/prnsd";
          };
          default = {
            type = "app";
            program = "${prnsdPkg}/bin/prnsd";
          };
        });

      checks = forAllSystems (system: {
        prebuilt = prnsdFor system;
      });
    };
}
