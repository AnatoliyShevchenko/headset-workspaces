# NixOS module: the server as a systemd user service (for every user; it
# does nothing until that user's Hyprland is up) + firewall ports.
self:
{ config, lib, pkgs, ... }:

let
  cfg = config.services.headset-workspaces;
in
{
  options.services.headset-workspaces = {
    enable = lib.mkEnableOption "headset-workspaces server (Hyprland monitors in a Meta Quest)";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "headset-workspaces.packages.\${system}.default";
      description = "The headset-workspaces package.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "--bitrate" "30000" "--mode" "2560x1440@60" ];
      description = "Extra options for `headset-workspaces-server serve`.";
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Open 47800/udp (connection) and 47801/udp (LAN discovery) on all
        interfaces. For finer control use networking.firewall.interfaces.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedUDPPorts = [ 47800 47801 ];
    };

    systemd.user.services.headset-workspaces = {
      description = "headset-workspaces server: Hyprland monitors in a Meta Quest";
      documentation = [ "https://github.com/AnatoliyShevchenko/headset-workspaces" ];
      wantedBy = [ "default.target" ];
      serviceConfig = {
        # Waits for Hyprland and finds it (and its Wayland socket) by itself.
        ExecStart = lib.escapeShellArgs (
          [ (lib.getExe cfg.package) "serve" ] ++ cfg.extraArgs
        );
        # SIGTERM puts monitors, sound and mic back and exits with 130.
        SuccessExitStatus = 130;
        Restart = "on-failure";
        RestartSec = 3;
        TimeoutStopSec = 10;
      };
    };
  };
}
