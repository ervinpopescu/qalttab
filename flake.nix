{
  description = "Qtile alt-tab switcher overlay for Wayland and macOS";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/23bf3288d87fd6d46b0f2ef6e7050b770839f5d6";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
            }
          )
        );
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      src = nixpkgs.lib.fileset.toSource {
        root = ./.;
        fileset = nixpkgs.lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./build.rs
          ./src
          ./tests
          ./assets
        ];
      };
      cargoLock = {
        lockFile = ./Cargo.lock;
        outputHashes = {
          "qtile-cmd-client-0.1.1" = "sha256-rufR2xsltYd7BteJ3YIfgak6smaa9HdDE9K2LFClAsc=";
        };
      };
      mkCommonArgs =
        pkgs:
        let
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
        in
        {
          version = cargoToml.package.version;
          inherit src cargoLock;
          nativeBuildInputs = pkgs.lib.optionals isLinux [ pkgs.pkg-config ];
          buildInputs = pkgs.lib.optionals isLinux [ pkgs.wayland ];
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
          commonArgs = mkCommonArgs pkgs;

          qalttab = pkgs.rustPlatform.buildRustPackage (
            commonArgs
            // {
              pname = cargoToml.package.name;

              # Tests run in checks.tests so nix flake check does not run them twice.
              doCheck = false;

              nativeBuildInputs = commonArgs.nativeBuildInputs ++ lib.optionals isLinux [ pkgs.makeWrapper ];

              postInstall = lib.optionalString isLinux ''
                wrapProgram $out/bin/qalttab \
                  --suffix PATH : ${
                    lib.makeBinPath [
                      pkgs.libinput
                      pkgs.fontconfig
                    ]
                  }
              '';

              meta = {
                description = "Qtile alt-tab switcher overlay for Wayland and macOS";
                homepage = "https://github.com/ervinpopescu/qalttab";
                mainProgram = "qalttab";
                platforms = systems;
              };
            }
          );
        in
        {
          inherit qalttab;
          default = qalttab;
        }
      );

      devShells = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
        in
        {
          default = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.nixfmt
            ]
            ++ lib.optionals isLinux [ pkgs.pkg-config ];

            buildInputs = lib.optionals isLinux [ pkgs.wayland ];

            packages = lib.optionals isLinux [
              (lib.getBin pkgs.libinput)
              (lib.getBin pkgs.fontconfig)
            ];
          };
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);

      checks = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
          commonArgs = mkCommonArgs pkgs;
        in
        {
          build = self.packages.${pkgs.stdenv.hostPlatform.system}.qalttab;

          tests = pkgs.rustPlatform.buildRustPackage (
            commonArgs
            // {
              pname = "qalttab-tests";
              nativeBuildInputs = commonArgs.nativeBuildInputs ++ lib.optionals isLinux [ pkgs.fontconfig ];
              buildPhase = ''
                runHook preBuild
                runHook postBuild
              '';
              checkPhase = ''
                runHook preCheck
                cargo test --offline --frozen
                runHook postCheck
              '';
              installPhase = ''
                runHook preInstall
                touch $out
                runHook postInstall
              '';
            }
            // lib.optionalAttrs isLinux {
              FONTCONFIG_FILE = pkgs.makeFontsConf {
                fontDirectories = [ pkgs.dejavu_fonts ];
              };
            }
          );

          clippy = pkgs.rustPlatform.buildRustPackage (
            commonArgs
            // {
              pname = "qalttab-clippy";
              nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.clippy ];
              buildPhase = ''
                runHook preBuild
                runHook postBuild
              '';
              checkPhase = ''
                runHook preCheck
                cargo clippy --all-targets --offline --frozen -- -D warnings
                runHook postCheck
              '';
              installPhase = ''
                runHook preInstall
                touch $out
                runHook postInstall
              '';
            }
          );

          fmt =
            pkgs.runCommand "qalttab-fmt"
              {
                nativeBuildInputs = [
                  pkgs.cargo
                  pkgs.rustfmt
                ];
              }
              ''
                cd ${src}
                cargo fmt --check
                touch $out
              '';
        }
      );
    };
}
