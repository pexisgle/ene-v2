{
  description = "ene Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, rust-overlay, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
      desktopLibraries = with pkgs; [
        alsa-lib
        fontconfig
        libxcb
        libxkbcommon
        wayland
        libglvnd
        vulkan-loader
      ];
    in
    {
      devShells.${system} = {
        default =
          pkgs.mkShell {
            packages = [ rustToolchain ] ++ (with pkgs; [
              buf
              cargo-nextest
              clang
              lld
              pkg-config
              python3
              git
              just
            ]);

            buildInputs = desktopLibraries;

            RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";

            # Winit and WGPU load some libraries dynamically; use the host GPU driver.
            shellHook = ''
              export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath desktopLibraries}:/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            '';
          };

        windows-check = let
          cross = pkgs.pkgsCross.mingw-msvcrt-x86_64;
          channel = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
          rust = pkgs.rust-bin.stable.${channel}.minimal.override {
            targets = [ "x86_64-pc-windows-gnu" ];
          };
        in pkgs.mkShell {
          packages = [ rust pkgs.buf pkgs.clang pkgs.lld pkgs.pkg-config ];
          shellHook = ''export PATH="$PATH:${cross.stdenv.cc}/bin"'';
          CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "x86_64-w64-mingw32-gcc";
          CC_x86_64_pc_windows_gnu = "x86_64-w64-mingw32-gcc";
          CXX_x86_64_pc_windows_gnu = "x86_64-w64-mingw32-g++";
          CFLAGS_x86_64_pc_windows_gnu = "-I${cross.windows.pthreads}/include";
          CXXFLAGS_x86_64_pc_windows_gnu = "-I${cross.windows.pthreads}/include";
          AWS_LC_SYS_NO_JITTER_ENTROPY = "1";
        };
      };
    };
}
