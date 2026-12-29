{
  description = "Nix flake for the pcb CLI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
      ...
    }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = lib.genAttrs systems;
      workspaceCargo = lib.importTOML ./Cargo.toml;
      pcbCargo = lib.importTOML ./crates/pcb/Cargo.toml;
      pcbcCargo = lib.importTOML ./crates/pcbc/Cargo.toml;
      versionFor =
        cargo:
        let
          version = cargo.package.version;
        in
        if builtins.isAttrs version && (version.workspace or false) then
          workspaceCargo.workspace.package.version
        else
          version;
      opensshOverlay =
        final: prev:
        let
          version = "10.7p2";
        in
        {
          openssh =
            if prev.lib.versionOlder prev.openssh.version version then
              prev.openssh.overrideAttrs (old: {
                inherit version;
                src = final.fetchurl {
                  url = "mirror://openbsd/OpenSSH/portable/openssh-${version}.tar.gz";
                  hash = "sha256-FvkQB64LlzC6+qLV8uzwheA+gV0sQoPDJbS/uyDRJGA=";
                };
                patches = builtins.filter (
                  p: !prev.lib.hasSuffix "openssh-auth-passwd-include-stdlib.patch" (toString p)
                ) (old.patches or [ ]);
                configureFlags = map (
                  f: if f == "--with-ldns" then "--with-experimental-ldns" else f
                ) (old.configureFlags or [ ]);
              })
            else
              prev.openssh;
        };
      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

      packagesFor =
        system:
        let
          pkgs = pkgsFor system;
          craneLib = (crane.mkLib pkgs).overrideToolchain (
            pkgs.rust-bin.fromRustupToolchain (
              (lib.importTOML ./rust-toolchain.toml).toolchain // { profile = "minimal"; }
            )
          );

          cargoSrc = lib.fileset.toSource {
            root = ./.;
            fileset = craneLib.fileset.commonCargoSources ./.;
          };

          pcbcSrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              ./crates/pcbc/src/templates
              ./crates/pcb-component-gen/templates
              ./crates/ipc2581/IPC-2581C.xsd
              ./crates/pcb-interposer/beds
              ./crates/pcb-interposer/footprints
              ./crates/odbpp/src/to_artwork/standard_font
              ./crates/pcb-ipc2581-tools/fonts
              ./crates/pcb-ipc2581-tools/src/commands/html_template.html.jinja
              ./crates/pcb-ipc2581-tools/src/commands/style.css
              ./crates/pcb-layout/src/sync/empty.kicad_pcb
              ./crates/pcb-layout/src/sync/empty.kicad_pro
              ./crates/pcb-step/fonts
              ./lib/pcb.toml
              ./lib/std
            ];
          };

          pcbArgs = {
            pname = "pcb";
            version = versionFor pcbCargo;
            src = cargoSrc;
            strictDeps = true;
            doCheck = false;
            cargoExtraArgs = "-p pcb";
          };

          pcbcArgs = {
            pname = "pcbc";
            version = versionFor pcbcCargo;
            src = pcbcSrc;
            strictDeps = true;
            doCheck = false;
            cargoExtraArgs = "-p pcbc";
            nativeBuildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.makeWrapper
            ];
            buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.python312
              pkgs.python312Packages.kicad
            ];
          };

          pcbCargoArtifacts = craneLib.buildDepsOnly pcbArgs;
          pcbcCargoArtifacts = craneLib.buildDepsOnly pcbcArgs;

          pcb = craneLib.buildPackage (
            pcbArgs
            // {
              cargoArtifacts = pcbCargoArtifacts;

              meta = with lib; {
                description = pcbCargo.package.description;
                homepage = "https://github.com/diodeinc/pcb";
                license = licenses.mit;
                mainProgram = "pcb";
                platforms = platforms.unix;
              };
            }
          );

          pcbc = craneLib.buildPackage (
            pcbcArgs
            // {
              cargoArtifacts = pcbcCargoArtifacts;

              postInstall = ''
                mkdir -p "$out/lib"
                cp -R ${pcbcSrc}/lib/std "$out/lib/std"
                chmod -R u+w "$out/lib/std"
              '';

              postFixup = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                wrapProgram "$out/bin/pcbc" \
                  --set KICAD_PYTHON_SITE_PACKAGES "${pkgs.python312Packages.kicad}/${pkgs.python312.sitePackages}" \
                  --set KICAD_PYTHON_INTERPRETER "${pkgs.python312}/bin/python"
              '';

              meta = with lib; {
                description = pcbcCargo.package.description;
                homepage = "https://github.com/diodeinc/pcb";
                license = licenses.mit;
                mainProgram = "pcbc";
                platforms = platforms.unix;
              };
            }
          );
        in
        {
          inherit pcb pcbc;
        };
    in
    {
      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [
              rust-overlay.overlays.default
              opensshOverlay
            ];
          };
          rust = pkgs.rust-bin.fromRustupToolchain (
            (lib.importTOML ./rust-toolchain.toml).toolchain
            // {
              profile = "minimal";
              components = [
                "rustfmt"
                "clippy"
              ];
            }
          );
        in
        {
          ci = pkgs.mkShell (
            {
              packages = [
                rust
                pkgs.cargo-auditable
                pkgs.cargo-nextest
                pkgs.python3
                pkgs.uv
                pkgs.ruff
                pkgs.ty
                pkgs.zstd
                pkgs.hyperfine
              ]
              # Tests bring their own 3D fixtures; omit the stock model library.
              ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                pkgs.kicad-small
                pkgs.procps
              ];
              UV_PYTHON = "${pkgs.python3}/bin/python3";
            }
            // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
              KICAD_PYTHON_INTERPRETER = lib.getExe (
                pkgs.python3.withPackages (ps: [
                  ps.kicad
                  ps.wxpython_4_3
                ])
              );
            }
          );

          release = pkgs.mkShell {
            packages = [
              (pkgs.rust-bin.fromRustupToolchain (
                (lib.importTOML ./rust-toolchain.toml).toolchain
                // {
                  profile = "minimal";
                  targets = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                    "${pkgs.stdenv.hostPlatform.parsed.cpu.name}-unknown-linux-gnu"
                    "${pkgs.stdenv.hostPlatform.parsed.cpu.name}-unknown-linux-musl"
                  ];
                }
              ))
              pkgs.cargo-auditable
              pkgs.python3
              pkgs.git
              pkgs.uv
              pkgs.zstd
              pkgs.openssl
              pkgs.gh
              pkgs.awscli2
              pkgs.cmake
              pkgs.pkg-config
              pkgs.gnumake
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.cargo-zigbuild
              pkgs.zig
            ];
            PCB_RELEASE_NIX = "1";
            UV_PYTHON = "${pkgs.python3}/bin/python3";
          };
        }
      );

      packages = forAllSystems (
        system:
        let
          packages = packagesFor system;
        in
        {
          default = packages.pcb;
          inherit (packages) pcb pcbc;
        }
      );

      checks = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          pcb = self.packages.${system}.pcb;
          pcbc = self.packages.${system}.pcbc;
        in
        {
          pcb-package = pkgs.runCommand "pcb-package" { } ''
            export HOME="$TMPDIR/home"
            test -x "${pcb}/bin/pcb"
            test ! -e "${pcb}/bin/pcbc"
            "${pcb}/bin/pcb" toolchain show --offline | grep -Fqx "shim: ${pcb.version}"
            touch "$out"
          '';

          pcbc-package = pkgs.runCommand "pcbc-package" { } ''
            test -x "${pcbc}/bin/pcbc"
            test ! -e "${pcbc}/bin/pcb"
            test -f "${pcbc}/lib/std/pcb.toml"
            test "$("${pcbc}/bin/pcbc" --version)" = "pcbc ${pcbc.version}"
            touch "$out"
          '';

          pcbc-stdlib-installed = pkgs.runCommand "pcbc-stdlib-installed" { } ''
            test -f "${pcbc}/lib/std/pcb.toml"
            touch "$out"
          '';
        }
      );

      apps = forAllSystems (
        system:
        let
          pcb = self.packages.${system}.pcb;
          pcbc = self.packages.${system}.pcbc;
        in
        {
          default = {
            type = "app";
            program = "${pcb}/bin/pcb";
          };
          pcb = {
            type = "app";
            program = "${pcb}/bin/pcb";
          };
          pcbc = {
            type = "app";
            program = "${pcbc}/bin/pcbc";
          };
        }
      );
    };
}
