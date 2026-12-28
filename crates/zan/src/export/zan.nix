# `zan export nix` wrote this file. It builds the project with Nix:
#
#     nix-build zan.nix
#
# In a flake, a package is:
#
#     import ./zan.nix { pkgs = nixpkgs.legacyPackages.x86_64-linux; }
#
# Run `zan export nix` again after each change of Lean or of a package.
# `zan export nix --check` tells if this file is current.
{
  pkgs ? import <nixpkgs> { },
  src ? ./.@UP@,
  # A package with `bin/zan`. The default is the release in `zanRelease`.
  zan ? null,
}:
let
  inherit (pkgs) lib stdenv;
  inherit (stdenv.hostPlatform) system;

  pins = {
@PINS@  };

  zanRelease = {
@ZAN@  };

  forSystem =
    files: files.${system} or (throw "zan.nix has no files for the system ${system}");

  # The project without the output of builds.
  source = lib.cleanSourceWith {
    inherit src;
    name = "source";
    filter =
      file: type:
      lib.cleanSourceFilter file type
      && !(builtins.elem (baseNameOf file) [
        ".lake"
        ".direnv"
      ]);
  };

  zanPackage =
    if zan != null then
      zan
    else
      stdenv.mkDerivation {
        pname = "zan";
        inherit (zanRelease) version;
        src = pkgs.fetchurl (forSystem zanRelease.files);
        dontConfigure = true;
        dontBuild = true;
        dontFixup = true;
        installPhase = "install -Dm755 zan $out/bin/zan";
      };

  # The directory of toolchains, in the layout of elan.
  toolchain = stdenv.mkDerivation {
    name = pins.toolchain.directory;
    src = pkgs.fetchurl (forSystem pins.toolchain.files);
    nativeBuildInputs = [
      pkgs.zstd
    ]
    ++ lib.optional stdenv.hostPlatform.isLinux pkgs.autoPatchelfHook;
    buildInputs = lib.optional stdenv.hostPlatform.isLinux stdenv.cc.cc.lib;
    dontConfigure = true;
    dontBuild = true;
    dontStrip = true;
    installPhase = ''
      mkdir -p $out/toolchains
      cp -r . $out/toolchains/${pins.toolchain.directory}
    '';
  };

  tools = [
    zanPackage
    pkgs.git
  ];

  environment = ''
    export HOME=$NIX_BUILD_TOP/home ZAN_CACHE_DIR=$NIX_BUILD_TOP/zan
    mkdir -p "$HOME"
    export ELAN_HOME=${toolchain} ELAN_TOOLCHAIN=${pins.toolchain.name}
    # Nix gives the path of a file that does not exist.
    unset SSL_CERT_FILE NIX_SSL_CERT_FILE
    ${lib.optionalString stdenv.hostPlatform.isLinux ''
      # An executable needs the static libraries of Lean. A directory with
      # links keeps the toolchain out of the search path of the program.
      mkdir -p "$NIX_BUILD_TOP/lean-lib"
      ln -s ${toolchain}/toolchains/${pins.toolchain.directory}/lib/*.a "$NIX_BUILD_TOP/lean-lib/"
      export LEAN_CC=${stdenv.cc}/bin/cc
      export NIX_LDFLAGS="$NIX_LDFLAGS -L$NIX_BUILD_TOP/lean-lib"
    ''}
  '';

  # The packages, and the build files of Mathlib. Only this step has a
  # network, and Nix checks what it made.
  deps = stdenv.mkDerivation {
    name = "lean-deps";
    src = source;
    nativeBuildInputs = tools;
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    outputHash = pins.deps;
    impureEnvVars = lib.fetchers.proxyImpureEnvVars;
    dontConfigure = true;
    dontFixup = true;
    buildPhase = ''
      ${environment}
      export SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
      export GIT_SSL_CAINFO=$SSL_CERT_FILE
      zan sync
      zan export nix --deps "$NIX_BUILD_TOP/deps"
    '';
    installPhase = ''cp -r "$NIX_BUILD_TOP/deps" $out'';
  };
in
stdenv.mkDerivation {
  inherit (pins) name;
  src = source;
  nativeBuildInputs = tools;
  dontConfigure = true;
  dontStrip = true;
  buildPhase = ''
    runHook preBuild
    ${environment}
    ${lib.optionalString (pins.deps != null) ''
      mkdir -p .lake
      cp -r ${deps}/packages .lake/nix
      chmod -R u+w .lake/nix
      cp ${deps}/package-overrides.json .lake/
    ''}
    ${lib.optionalString pins.mathlib "export MATHLIB_CACHE_DIR=${deps}/mathlib"}
    zan sync --offline
    zan build --offline
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    mkdir -p $out
    for dir in bin lib; do
      if [ -d .lake/build/$dir ]; then
        cp -r .lake/build/$dir $out/
      fi
    done
    runHook postInstall
  '';
  passthru = {
    inherit deps toolchain;
    zan = zanPackage;
  };
}
