{
  description = "A private Discord music bot with a searchable player";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = {
    self,
    nixpkgs,
  }: let
    system = "x86_64-linux";
    pkgs = nixpkgs.legacyPackages.${system};
  in {
    packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
      pname = "jukebox";
      version = "0.1.0";
      src = self;
      cargoLock.lockFile = ./Cargo.lock;
      nativeBuildInputs = [pkgs.cmake pkgs.pkg-config];
      buildInputs = [pkgs.libopus];
      meta.mainProgram = "jukebox";
    };

    devShells.${system}.default = pkgs.mkShell {
      inputsFrom = [self.packages.${system}.default];
      packages = [pkgs.clippy pkgs.rustfmt];
    };

    nixosModules.default = {
      config,
      lib,
      ...
    }: let
      cfg = config.services.jukebox;
    in {
      options.services.jukebox = {
        enable = lib.mkEnableOption "the Jukebox Discord music bot";
        package = lib.mkOption {
          type = lib.types.package;
          default = self.packages.${system}.default;
          defaultText = lib.literalMD "built from this flake";
        };
        tokenFile = lib.mkOption {
          type = lib.types.path;
          description = "File holding the Discord bot token.";
        };
        url = lib.mkOption {
          type = lib.types.str;
          example = "https://example.com/jukebox";
          description = "Public address that a reverse proxy serves the player from.";
        };
        listenAddress = lib.mkOption {
          type = lib.types.str;
          default = "127.0.0.1:8098";
        };
      };

      config = lib.mkIf cfg.enable {
        users.users.jukebox = {
          isSystemUser = true;
          group = "jukebox";
        };
        users.groups.jukebox = {};

        systemd.services.jukebox = {
          description = "Jukebox Discord music bot";
          wantedBy = ["multi-user.target"];
          wants = ["network-online.target"];
          after = ["network-online.target"];
          environment = {
            JUKEBOX_LISTEN = cfg.listenAddress;
            JUKEBOX_URL = cfg.url;
            JUKEBOX_TOKEN_FILE = "%d/token";
            JUKEBOX_STATE = "%S/jukebox";
          };
          serviceConfig = {
            ExecStart = lib.getExe cfg.package;
            LoadCredential = "token:${cfg.tokenFile}";
            User = "jukebox";
            Group = "jukebox";
            StateDirectory = "jukebox";
            StateDirectoryMode = "0700";
            Restart = "always";
            RestartSec = 10;
            ProtectSystem = "strict";
            ProtectHome = true;
            PrivateTmp = true;
            PrivateDevices = true;
            ProtectProc = "invisible";
            ProtectClock = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            ProtectKernelModules = true;
            ProtectKernelTunables = true;
            ProtectControlGroups = true;
            NoNewPrivileges = true;
            CapabilityBoundingSet = "";
            RestrictAddressFamilies = ["AF_INET" "AF_INET6" "AF_UNIX"];
            RestrictNamespaces = true;
            RestrictRealtime = true;
            RestrictSUIDSGID = true;
            LockPersonality = true;
            MemoryDenyWriteExecute = true;
            SystemCallArchitectures = "native";
            SystemCallFilter = ["@system-service" "~@privileged"];
          };
        };
      };
    };
  };
}
