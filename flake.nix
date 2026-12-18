{
  description = "Development shell for text-to-cypher";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      # `nix build` builds the server binary in the Nix sandbox (no network), as NixOS would.
      packages = forAll (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "text-to-cypher";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = with pkgs; [ cmake pkg-config ];
          # nixpkgs' Rust builder links these -sys crates against system libraries instead of
          # building vendored C: zstd-sys (via zip) and aws-lc-sys (rustls' crypto backend).
          buildInputs = with pkgs; [ zstd aws-lc ];
          # The HTTP clients load the platform's CA roots at construction time; the sandbox has none.
          nativeCheckInputs = [ pkgs.cacert ];

          # utoipa-swagger-ui's build.rs downloads Swagger UI; hand it a pinned copy instead.
          # Keep the version in step with SWAGGER_UI_DOWNLOAD_URL_DEFAULT in the crate's build.rs.
          # The build script copies the zip with its permissions and may run more than once, so
          # give it a writable copy rather than the read-only store path.
          swaggerUi = pkgs.fetchurl {
            url = "https://github.com/swagger-api/swagger-ui/archive/refs/tags/v5.17.14.zip";
            sha256 = "1p6cf4zf3jrswqa9b7wwgxhp3ca2v5qrzxzfp8gv35r0h78484j8";
          };
          preConfigure = ''
            install -m 644 "$swaggerUi" "$TMPDIR/swagger-ui.zip"
            export SWAGGER_UI_DOWNLOAD_URL="file://$TMPDIR/swagger-ui.zip"
          '';

          meta = {
            description = "REST API and MCP server translating natural language to Cypher";
            homepage = "https://github.com/FalkorDB/text-to-cypher";
            license = pkgs.lib.licenses.mit;
            mainProgram = "text-to-cypher";
          };
        };
      });

      # `nix flake check` builds (and tests) the package too.
      checks = nixpkgs.lib.genAttrs systems (s: { package = self.packages.${s}.default; });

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
