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
      pkgs = nixpkgs.legacyPackages.${system}.extend rust-overlay.overlays.default;
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
          cargo-deny
          cargo-nextest
          cargo-shear
          just
          python3
          uv
        ];

        # wgpu loads Vulkan at run time and uses the host's GPU driver.
        LD_LIBRARY_PATH = "${pkgs.vulkan-loader}/lib:/run/opengl-driver/lib";
      };
    };
}
