# Server side of headset-workspaces (+ the debug desktop client) for Nix.
# Built from the local checkout (the flake's source), not from GitHub.
{
  lib,
  rustPlatform,
  pkg-config,
  cmake,
  makeWrapper,
  ffmpeg,
  libopus,
  libgbm,
  libdrm,
  libva,
  libxkbcommon,
  pulseaudio,
  libnotify,
  iproute2,
}:

let
  cargoToml = lib.importTOML ../../Cargo.toml;
in
rustPlatform.buildRustPackage {
  pname = "headset-workspaces";
  version = cargoToml.workspace.package.version;

  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../crates
      ../../packaging/systemd
      ../../README.md
      ../../LICENSE-MIT
      ../../LICENSE-APACHE
    ];
  };

  cargoLock.lockFile = ../../Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    cmake # opusic-sys
    rustPlatform.bindgenHook # ffmpeg-sys-next
    makeWrapper
  ];

  buildInputs = [
    ffmpeg
    libopus
    libgbm
    libdrm
    libva
    libxkbcommon
  ];

  # The Quest crate is Android-only; build just the host side.
  cargoBuildFlags = [
    "-p" "headset-workspaces-server"
    "-p" "headset-workspaces-desktop"
  ];
  cargoTestFlags = [
    "-p" "headset-workspaces-protocol"
    "-p" "headset-workspaces-transport"
    "-p" "headset-workspaces-server"
  ];

  postInstall = ''
    # pactl (virtual mic / sound output), notify-send (pairing PIN), ip
    # (addresses for pairing). Suffix: the user's own tools win.
    wrapProgram $out/bin/headset-workspaces-server \
      --suffix PATH : ${lib.makeBinPath [ pulseaudio libnotify iproute2 ]}

    install -Dm644 packaging/systemd/headset-workspaces.service \
      -t $out/lib/systemd/user
    substituteInPlace $out/lib/systemd/user/headset-workspaces.service \
      --replace-fail /usr/bin/ $out/bin/

    install -Dm644 README.md -t $out/share/doc/headset-workspaces
    install -Dm644 LICENSE-MIT LICENSE-APACHE -t $out/share/licenses/headset-workspaces
  '';

  meta = {
    description = "Hyprland monitors in a Meta Quest 3: virtual monitors, sound, microphone and input over the network (server)";
    homepage = "https://github.com/AnatoliyShevchenko/headset-workspaces";
    license = with lib.licenses; [ mit asl20 ];
    platforms = [ "x86_64-linux" "aarch64-linux" ];
    mainProgram = "headset-workspaces-server";
  };
}
