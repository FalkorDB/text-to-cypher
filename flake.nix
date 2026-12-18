{
  description = "Development shell for text-to-cypher";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            # Rust toolchain (nixpkgs stable; Cargo.toml needs >= 1.95)
            rustc
            cargo
            clippy
            rustfmt
            rust-analyzer

            # Native build deps: aws-lc-sys (rustls crypto backend) builds C code with cmake
            cmake
            pkg-config

            # Tools used by the justfile and build scripts
            just
            curl          # `just download-skills`; utoipa-swagger-ui's build.rs fetches Swagger UI
            gnutar
            docker-client # run FalkorDB / `just docker-build`
          ];

          # Let rust-analyzer find the standard library sources.
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });
    };
}
