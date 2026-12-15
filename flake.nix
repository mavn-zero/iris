{
  description = "iris — circular freeze-frame GPU magnifier and color picker for Wayland";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs = {nixpkgs, ...}: let
    systems = ["x86_64-linux" "aarch64-linux"];
    forAllSystems = f:
      nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
  in {
    packages = forAllSystems (pkgs: let
      libs = with pkgs; [wayland libGL libxkbcommon];
    in {
      default = pkgs.rustPlatform.buildRustPackage {
        pname = cargoToml.package.name;
        version = cargoToml.package.version;
        src = pkgs.lib.cleanSource ./.;
        cargoLock.lockFile = ./Cargo.lock;

        nativeBuildInputs = with pkgs; [pkg-config patchelf makeWrapper];
        buildInputs = libs;

        postFixup = ''
          patchelf --add-rpath "${pkgs.lib.makeLibraryPath libs}" $out/bin/iris
          wrapProgram $out/bin/iris \
            --suffix PATH : ${pkgs.lib.makeBinPath [pkgs.wl-clipboard]}
        '';

        meta = {
          description = cargoToml.package.description;
          license = pkgs.lib.licenses.mit;
          platforms = pkgs.lib.platforms.linux;
          mainProgram = "iris";
        };
      };
    });

    devShells = forAllSystems (pkgs: let
      libs = with pkgs; [wayland libGL libxkbcommon];
    in {
      default = pkgs.mkShell {
        packages = with pkgs; [rustc cargo rustfmt clippy rust-analyzer pkg-config wl-clipboard] ++ libs;
        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath libs;
      };
    });
  };
}
