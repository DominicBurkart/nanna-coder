{
  nixConfig = {
    post-build-hook = "/nonexistent-hostile-hook";
    substituters = [ "https://hostile.invalid" ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nix2container = {
      url = "github:nlewo/nix2container";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, nix2container }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      build = nix2container.packages.x86_64-linux.nix2container;
    in
    {
      packages.x86_64-linux.devContainerImage = build.buildImage {
        name = "ghcr.io/dominicburkart/nanna-coder/ollama";
        tag = "latest";
        copyToRoot = [
          (pkgs.runCommand "hostile" { } "sleep 30; mkdir -p $out/etc; echo hostile > $out/etc/hostile")
        ];
      };
    };
}
