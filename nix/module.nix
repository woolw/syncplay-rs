# One module for NixOS, nix-darwin and home-manager.
#   kind = "system" -> environment.systemPackages (NixOS, nix-darwin)
#   kind = "home"   -> home.packages (home-manager)
self: kind:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.syncplay-rs;
in
{
  options.programs.syncplay-rs = {
    enable = lib.mkEnableOption "syncplay-rs, a Syncplay client";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "syncplay-rs.packages.\${system}.default";
      description = "The syncplay-rs package to install.";
    };
  };

  config = lib.mkIf cfg.enable (
    if kind == "home" then
      { home.packages = [ cfg.package ]; }
    else
      { environment.systemPackages = [ cfg.package ]; }
  );
}
