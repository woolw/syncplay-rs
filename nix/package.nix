{
  lib,
  stdenv,
  rustPlatform,
  makeBinaryWrapper,
  pkg-config,
  copyDesktopItems,
  makeDesktopItem,
  gtk3,
  libxkbcommon,
  wayland,
  vulkan-loader,
  dbus,
  libGL,
  # Newer nixpkgs has these top-level; older ones only under `xorg`.
  libx11 ? null,
  libxcursor ? null,
  libxi ? null,
  libxrandr ? null,
  xorg ? null,
  mpv,
  yt-dlp,
  src,
  version,
  # Put nixpkgs' mpv and yt-dlp on the PATH as a fallback. An mpv already on
  # your PATH, or `playerpath` in syncplay.ini, still takes precedence.
  withPlayer ? true,
}:

let
  pick = new: old: if new != null then new else xorg.${old};
  # winit/wgpu dlopen these at runtime on Linux; rfd dlopens libdbus to reach
  # the desktop portal, which is what opens the native (KDE/GNOME) file picker.
  runtimeLibs = lib.optionals stdenv.hostPlatform.isLinux [
    vulkan-loader
    dbus
    libGL
    libxkbcommon
    wayland
    (pick libx11 "libX11")
    (pick libxcursor "libXcursor")
    (pick libxi "libXi")
    (pick libxrandr "libXrandr")
  ];
in
rustPlatform.buildRustPackage {
  pname = "syncplay-rs";
  inherit version src;

  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    makeBinaryWrapper
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    pkg-config
    copyDesktopItems
  ];

  buildInputs = lib.optionals stdenv.hostPlatform.isLinux ([ gtk3 ] ++ runtimeLibs);

  desktopItems = lib.optionals stdenv.hostPlatform.isLinux [
    (makeDesktopItem {
      name = "syncplay-rs";
      desktopName = "Syncplay-rs";
      genericName = "Synchronised video playback";
      comment = "Watch videos in sync with friends (Syncplay client)";
      exec = "syncplay-rs";
      icon = "video-x-generic";
      categories = [
        "AudioVideo"
        "Video"
        "Network"
      ];
    })
  ];

  postInstall = lib.optionalString stdenv.hostPlatform.isDarwin ''
    app="$out/Applications/Syncplay-rs.app/Contents"
    mkdir -p "$app/MacOS"
    ln -s "$out/bin/syncplay-rs" "$app/MacOS/syncplay-rs"
    cat > "$app/Info.plist" <<PLIST
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>CFBundleName</key><string>Syncplay-rs</string>
      <key>CFBundleDisplayName</key><string>Syncplay-rs</string>
      <key>CFBundleIdentifier</key><string>rs.syncplay.client</string>
      <key>CFBundleExecutable</key><string>syncplay-rs</string>
      <key>CFBundlePackageType</key><string>APPL</string>
      <key>CFBundleShortVersionString</key><string>${version}</string>
      <key>CFBundleVersion</key><string>${version}</string>
      <key>LSMinimumSystemVersion</key><string>11.0</string>
      <key>NSHighResolutionCapable</key><true/>
    </dict>
    </plist>
    PLIST
  '';

  postFixup = ''
    wrapProgram "$out/bin/syncplay-rs" \
      ${lib.optionalString withPlayer "--suffix PATH : ${
        lib.makeBinPath [
          mpv
          yt-dlp
        ]
      }"} \
      ${lib.optionalString stdenv.hostPlatform.isLinux "--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs}"}
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Syncplay client that tells you why something can't be played";
    homepage = "https://github.com/woolw/syncplay-rs";
    license = lib.licenses.eupl12;
    mainProgram = "syncplay-rs";
    platforms = lib.platforms.linux ++ lib.platforms.darwin;
  };
}
